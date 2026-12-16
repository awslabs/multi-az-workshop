// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Traces: one server span per request, sent over OTLP/HTTP to the CloudWatch agent's receiver
//! (`OTEL_EXPORTER_OTLP_ENDPOINT`), which forwards them to X-Ray's OTLP endpoint (Transaction
//! Search). The parent comes from the request's `traceparent` or `X-Amzn-Trace-Id`; ids are
//! X-Ray-compatible. The span's W3C id is what the EMF record (`TraceId`) and a problem's
//! `traceId` carry, so a log line leads to its trace.

use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context as TaskContext, Poll},
    time::Duration,
};

use axum::{extract::Request, response::Response};
use opentelemetry::{
    Context, KeyValue,
    propagation::{Extractor, TextMapCompositePropagator, TextMapPropagator},
    trace::{Span, SpanKind, Status, TraceContextExt, Tracer, TracerProvider as _},
};
use opentelemetry_aws::trace::{XrayIdGenerator, XrayPropagator};
use opentelemetry_otlp::WithExportConfig;
use opentelemetry_sdk::{
    Resource,
    propagation::TraceContextPropagator,
    trace::{SdkTracer, SdkTracerProvider},
};
use tower::{Layer, Service};

use crate::environment::Environment;

/// The service's name in traces (the C# app's X-Ray segment name).
pub const SERVICE_NAME: &str = "multi-az-workshop-front-end";

/// The request's trace, for the handler and the EMF record.
#[derive(Clone, Debug)]
pub struct RequestTrace {
    /// `00-<trace id>-<span id>-<flags>`: the server span, as W3C writes it.
    pub traceparent: String,
    /// The route's operation, once the EMF record named it: the span takes it as its name.
    pub operation: Arc<Mutex<Option<String>>>,
}

impl RequestTrace {
    pub fn new(traceparent: impl Into<String>) -> Self {
        Self { traceparent: traceparent.into(), operation: Arc::default() }
    }
}

/// The tracer provider, exporting in batches over OTLP/HTTP. Shut it down before exiting.
pub fn provider(env: &Environment) -> anyhow::Result<SdkTracerProvider> {
    let exporter = opentelemetry_otlp::SpanExporter::builder().with_http().with_timeout(Duration::from_secs(2)).build()?;
    let resource = Resource::builder()
        .with_service_name(SERVICE_NAME)
        .with_attributes([
            KeyValue::new("cloud.provider", "aws"),
            KeyValue::new("cloud.region", env.region.clone()),
            KeyValue::new("cloud.availability_zone", env.az.clone()),
            KeyValue::new("host.id", env.host_id.clone()),
        ])
        .build();
    Ok(SdkTracerProvider::builder()
        .with_batch_exporter(exporter)
        .with_id_generator(XrayIdGenerator::default())
        .with_resource(resource)
        .build())
}

fn propagator() -> TextMapCompositePropagator {
    TextMapCompositePropagator::new(vec![Box::new(TraceContextPropagator::new()), Box::new(XrayPropagator::new())])
}

struct Headers<'a>(&'a http::HeaderMap);

impl Extractor for Headers<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(|v| v.to_str().ok())
    }

    fn keys(&self) -> Vec<&str> {
        self.0.keys().map(|k| k.as_str()).collect()
    }
}

/// The span every request runs in (outside the EMF layer, so the record sees the trace).
#[derive(Clone)]
pub struct TraceLayer {
    tracer: Arc<SdkTracer>,
    env: Arc<Environment>,
}

impl TraceLayer {
    pub fn new(provider: &SdkTracerProvider, env: Arc<Environment>) -> Self {
        Self { tracer: Arc::new(provider.tracer(SERVICE_NAME)), env }
    }
}

impl<S> Layer<S> for TraceLayer {
    type Service = TraceService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        TraceService { inner, layer: self.clone() }
    }
}

#[derive(Clone)]
pub struct TraceService<S> {
    inner: S,
    layer: TraceLayer,
}

impl<S> Service<Request> for TraceService<S>
where
    S: Service<Request, Response = Response> + Clone + Send + 'static,
    S::Future: Send + 'static,
{
    type Response = Response;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Response, S::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut TaskContext<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut request: Request) -> Self::Future {
        let parent = propagator().extract(&Headers(request.headers()));
        let env = &self.layer.env;
        let span = self
            .layer
            .tracer
            .span_builder(request.method().to_string())
            .with_kind(SpanKind::Server)
            .with_attributes([
                KeyValue::new("http.request.method", request.method().to_string()),
                KeyValue::new("url.path", request.uri().path().to_string()),
                // What the C# app's X-Ray segments carried (annotations and metadata).
                KeyValue::new("AZ-ID", env.az_id.clone()),
                KeyValue::new("Source", "server"),
                KeyValue::new("InstanceId", env.instance_id.clone()),
                KeyValue::new("HostId", env.host_id.clone()),
                KeyValue::new("Region", env.region.clone()),
                KeyValue::new("AZ", env.az.clone()),
                KeyValue::new("Environment", env.platform.name()),
            ])
            .start_with_context(self.layer.tracer.as_ref(), &parent);
        let sc = span.span_context().clone();
        let trace = RequestTrace::new(format!("00-{}-{}-{:02x}", sc.trace_id(), sc.span_id(), sc.trace_flags().to_u8()));
        request.extensions_mut().insert(trace.clone());
        let cx = Context::current_with_span(span);

        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);
        Box::pin(async move {
            let result = inner.call(request).await;
            let span = cx.span();
            if let Some(op) = trace.operation.lock().unwrap().clone() {
                span.update_name(op.clone());
                span.set_attribute(KeyValue::new("Operation", op));
            }
            if let Ok(response) = &result {
                let status = response.status();
                span.set_attribute(KeyValue::new("http.response.status_code", i64::from(status.as_u16())));
                if status.is_server_error() {
                    span.set_status(Status::error(status.to_string()));
                }
            }
            span.end();
            result
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_an_x_ray_parent() {
        let mut headers = http::HeaderMap::new();
        headers.insert("x-amzn-trace-id", "Root=1-6b22b6ae-0ddefaf93c05601537a7e8d1;Parent=187baca60817b059;Sampled=1".parse().unwrap());
        let cx = propagator().extract(&Headers(&headers));
        let sc = cx.span().span_context().clone();
        assert_eq!(sc.trace_id().to_string(), "6b22b6ae0ddefaf93c05601537a7e8d1");
        assert_eq!(sc.span_id().to_string(), "187baca60817b059");
        assert!(sc.is_sampled());
    }

    #[test]
    fn extracts_a_w3c_parent() {
        let mut headers = http::HeaderMap::new();
        headers.insert("traceparent", "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01".parse().unwrap());
        let cx = propagator().extract(&Headers(&headers));
        assert_eq!(cx.span().span_context().trace_id().to_string(), "0af7651916cd43dd8448eb211c80319c");
    }
}
