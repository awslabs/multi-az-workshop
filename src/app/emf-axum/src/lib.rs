// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! One CloudWatch EMF record per HTTP request, for axum (any tower service), shaped like the .NET
//! library's `Amazon.CloudWatch.EMF.Web` (`AddEmf()`, `UseEmfMiddleware(action)`).
//!
//! [`EmfLayer`] makes a logger for each request and passes it to a hook before the handler, to
//! the handler as the [`Metrics`] extractor, and to a hook after it (with the response's head, so
//! the hook can add headers, and the time the handler took); then it sends the record. Wrap the
//! whole router with it, so requests no route matches (404, 405) are recorded too. A route names
//! its operation with [`operation`] (a route layer): handlers and the after hook read it from
//! [`Metrics::operation`].
//!
//! ```no_run
//! use axum::{Router, routing::get};
//! use emf_axum::{EmfLayer, Metrics, operation};
//!
//! async fn ride(metrics: Metrics) -> &'static str {
//!     metrics.with(|m| { m.put_metric("QueryLatency", 3.0, emf::Unit::Milliseconds).ok(); });
//!     "ok"
//! }
//!
//! # fn main() -> Result<(), emf::Error> {
//! let emf = emf::Emf::from_env()?;
//! let app: Router = Router::new()
//!     .route("/ride", get(ride).route_layer(operation("Ride")))
//!     .layer(EmfLayer::with_defaults(emf));
//! # Ok(()) }
//! ```

use std::{
    future::Future,
    net::SocketAddr,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::{Duration, Instant},
};

use axum::{
    extract::{ConnectInfo, FromRequestParts, Request},
    response::Response,
};
use emf::{DimensionSet, Emf, MetricsLogger, Unit};
use http::{HeaderMap, Method, StatusCode, Uri, request::Parts as RequestParts, response::Parts};
use tower::{Layer, Service};

/// The request's logger, shared by the hooks and the handler.
#[derive(Clone)]
pub struct Metrics {
    logger: Arc<Mutex<MetricsLogger>>,
    operation: Arc<Mutex<Option<String>>>,
}

impl Metrics {
    fn new(logger: MetricsLogger) -> Self {
        Self { logger: Arc::new(Mutex::new(logger)), operation: Arc::default() }
    }

    /// Works with the logger (its lock is held for the closure: don't await inside).
    pub fn with<T>(&self, f: impl FnOnce(&mut MetricsLogger) -> T) -> T {
        f(&mut self.logger.lock().unwrap())
    }

    /// The route's operation, once [`operation`] named it (none for a request no route matched).
    pub fn operation(&self) -> Option<String> {
        self.operation.lock().unwrap().clone()
    }

    pub fn set_operation(&self, name: impl Into<String>) {
        *self.operation.lock().unwrap() = Some(name.into());
    }

    fn flush(&self) {
        self.logger.lock().unwrap().flush();
    }
}

impl<S: Send + Sync> FromRequestParts<S> for Metrics {
    type Rejection = (StatusCode, &'static str);

    async fn from_request_parts(parts: &mut RequestParts, _state: &S) -> Result<Self, Self::Rejection> {
        parts.extensions.get::<Metrics>().cloned().ok_or((StatusCode::INTERNAL_SERVER_ERROR, "EmfLayer isn't installed"))
    }
}

/// What the hooks see of the request (the request itself has gone to the handler).
#[derive(Debug, Clone)]
pub struct RequestInfo {
    pub method: Method,
    pub uri: Uri,
    pub headers: HeaderMap,
    /// The peer, when the server was started with `into_make_service_with_connect_info`.
    pub remote_addr: Option<SocketAddr>,
    /// What layers outside this one put in the request (a trace context, say).
    pub extensions: http::Extensions,
}

impl RequestInfo {
    /// A header's first value, when it is text and not empty.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok()).filter(|v| !v.is_empty())
    }
}

type Before = dyn Fn(&RequestInfo, &Metrics) + Send + Sync;
type After = dyn Fn(&RequestInfo, &mut Parts, &Metrics, Duration) + Send + Sync;

/// See the crate docs.
#[derive(Clone)]
pub struct EmfLayer {
    emf: Emf,
    before: Arc<Before>,
    after: Arc<After>,
}

impl EmfLayer {
    /// Hooks of your own: `before` runs before the handler, `after` once it has answered.
    pub fn new(
        emf: Emf,
        before: impl Fn(&RequestInfo, &Metrics) + Send + Sync + 'static,
        after: impl Fn(&RequestInfo, &mut Parts, &Metrics, Duration) + Send + Sync + 'static,
    ) -> Self {
        Self { emf, before: Arc::new(before), after: Arc::new(after) }
    }

    /// The .NET library's default record: dimension sets {Operation} and {Operation, StatusCode}
    /// (only {StatusCode} when no route matched), the properties `Path`, `TraceId` (the request's
    /// `traceparent`) and `XRayTraceId` (its `X-Amzn-Trace-Id`), and the metric `Time`.
    pub fn with_defaults(emf: Emf) -> Self {
        Self::new(
            emf,
            |_, _| {},
            |request, response, metrics, elapsed| {
                let operation = metrics.operation();
                let status = response.status.as_u16().to_string();
                metrics.with(|m| {
                    let mut sets = Vec::new();
                    if let Some(op) = &operation {
                        sets.extend(DimensionSet::new().with("Operation", op));
                        sets.extend(DimensionSet::new().with("Operation", op).and_then(|s| s.with("StatusCode", &status)));
                    } else {
                        sets.extend(DimensionSet::new().with("StatusCode", &status));
                    }
                    m.set_dimensions_with_default(true, sets);
                    if let Some(trace) = request.header("x-amzn-trace-id") {
                        m.put_property("XRayTraceId", trace);
                    }
                    if let Some(traceparent) = request.header("traceparent") {
                        m.put_property("TraceId", traceparent);
                    }
                    m.put_property("Path", request.uri.path());
                    let _ = m.put_metric("Time", elapsed.as_secs_f64() * 1000.0, Unit::Milliseconds);
                });
            },
        )
    }
}

impl<S> Layer<S> for EmfLayer {
    type Service = EmfService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        EmfService { inner, layer: self.clone() }
    }
}

#[derive(Clone)]
pub struct EmfService<S> {
    inner: S,
    layer: EmfLayer,
}

impl<S, B> Service<Request<B>> for EmfService<S>
where
    S: Service<Request<B>, Response = Response> + Clone + Send + 'static,
    S::Future: Send + 'static,
    B: Send + 'static,
{
    type Response = Response;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Response, S::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut request: Request<B>) -> Self::Future {
        let started = Instant::now();
        let metrics = Metrics::new(self.layer.emf.logger());
        let info = RequestInfo {
            method: request.method().clone(),
            uri: request.uri().clone(),
            headers: request.headers().clone(),
            remote_addr: request.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0),
            extensions: request.extensions().clone(),
        };
        (self.layer.before)(&info, &metrics);
        request.extensions_mut().insert(metrics.clone());

        // The service that was polled ready handles this request; a clone takes its place.
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);
        let after = self.layer.after.clone();
        Box::pin(async move {
            let response = inner.call(request).await?;
            let (mut parts, body) = response.into_parts();
            after(&info, &mut parts, &metrics, started.elapsed());
            metrics.flush();
            Ok(Response::from_parts(parts, body))
        })
    }
}

/// A route layer that names the route's operation: `.route("/ride", get(ride).route_layer(operation("Ride")))`.
pub fn operation(name: &'static str) -> OperationLayer {
    OperationLayer(name)
}

#[derive(Clone, Copy)]
pub struct OperationLayer(&'static str);

impl<S> Layer<S> for OperationLayer {
    type Service = OperationService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        OperationService { inner, name: self.0 }
    }
}

#[derive(Clone)]
pub struct OperationService<S> {
    inner: S,
    name: &'static str,
}

impl<S, B> Service<Request<B>> for OperationService<S>
where
    S: Service<Request<B>>,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = S::Future;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: Request<B>) -> Self::Future {
        if let Some(metrics) = request.extensions().get::<Metrics>() {
            metrics.set_operation(self.name);
        }
        self.inner.call(request)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::{Router, body::Body, routing::get};
    use emf::{Config, MemorySink};
    use serde_json::json;
    use tower::ServiceExt;

    use super::*;

    fn emf(sink: &MemorySink) -> Emf {
        let config = Config {
            namespace: Some("app".into()),
            service_name: Some("svc".into()),
            log_group_name: Some("/lg".into()),
            ..Default::default()
        };
        Emf::with_test_sink(config, Arc::new(sink.clone())).unwrap()
    }

    async fn ride(metrics: Metrics) -> &'static str {
        assert_eq!(metrics.operation().as_deref(), Some("Ride"));
        metrics.with(|m| {
            m.put_metric("QueryLatency", 3.0, Unit::Milliseconds).unwrap();
        });
        "ok"
    }

    fn app(layer: EmfLayer) -> Router {
        Router::new().route("/ride", get(ride).route_layer(operation("Ride"))).layer(layer)
    }

    async fn send(app: Router, method: &str, path: &str) -> Response {
        let request = Request::builder().method(method).uri(path).header("x-amzn-trace-id", "Root=1-abc").body(Body::empty()).unwrap();
        app.oneshot(request).await.unwrap()
    }

    #[tokio::test]
    async fn one_record_per_request_with_the_defaults() {
        let sink = MemorySink::new();
        let response = send(app(EmfLayer::with_defaults(emf(&sink))), "GET", "/ride").await;
        assert_eq!(response.status(), 200);
        let records = sink.records();
        assert_eq!(records.len(), 1);
        let r = &records[0];
        assert_eq!(
            r["_aws"]["CloudWatchMetrics"][0]["Dimensions"],
            json!([
                ["LogGroup", "ServiceName", "ServiceType", "Operation"],
                ["LogGroup", "ServiceName", "ServiceType", "Operation", "StatusCode"]
            ])
        );
        assert_eq!(r["Operation"], "Ride");
        assert_eq!(r["StatusCode"], "200");
        assert_eq!(r["QueryLatency"], 3.0);
        assert!(r["Time"].is_f64());
        assert_eq!(r["XRayTraceId"], "Root=1-abc");
        assert_eq!(r["Path"], "/ride");
    }

    #[tokio::test]
    async fn requests_no_route_matches_are_recorded_without_an_operation() {
        let sink = MemorySink::new();
        let layer = EmfLayer::with_defaults(emf(&sink));
        assert_eq!(send(app(layer.clone()), "GET", "/nope").await.status(), 404);
        assert_eq!(send(app(layer), "POST", "/ride").await.status(), 405);
        let records = sink.records();
        assert_eq!(records.len(), 2);
        for (r, status) in records.iter().zip(["404", "405"]) {
            assert!(r.get("Operation").is_none());
            assert_eq!(r["StatusCode"], status);
            assert_eq!(r["_aws"]["CloudWatchMetrics"][0]["Dimensions"], json!([["LogGroup", "ServiceName", "ServiceType", "StatusCode"]]));
        }
    }

    #[tokio::test]
    async fn custom_hooks_see_the_request_and_can_add_response_headers() {
        let sink = MemorySink::new();
        let layer = EmfLayer::new(
            emf(&sink),
            |request, metrics| {
                metrics.with(|m| {
                    m.put_property("Method", request.method.as_str());
                })
            },
            |_, response, metrics, elapsed| {
                response.headers.insert("x-server-side-latency", elapsed.as_millis().to_string().parse().unwrap());
                metrics.with(|m| {
                    m.put_property("HttpStatusCode", response.status.as_u16());
                });
            },
        );
        let response = send(app(layer), "GET", "/ride").await;
        assert!(response.headers().contains_key("x-server-side-latency"));
        let r = &sink.records()[0];
        assert_eq!(r["Method"], "GET");
        assert_eq!(r["HttpStatusCode"], 200);
    }

    #[tokio::test]
    async fn the_extractor_without_the_layer_is_a_500() {
        let response =
            Router::new().route("/ride", get(ride)).oneshot(Request::builder().uri("/ride").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(response.status(), 500);
    }
}
