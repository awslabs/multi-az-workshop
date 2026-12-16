// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! A [`tracing`] layer that writes every event as an EMF record with no metrics, so an
//! application's logs go where its metrics go (the CloudWatch agent, or stdout), in the same
//! format: `Level`, `Target`, `Message`, the event's fields, the fields of the spans it happened
//! in (inner spans win), and the properties the layer was given (a host id, a region).
//!
//! ```no_run
//! use tracing_subscriber::prelude::*;
//!
//! let emf = emf::Emf::from_env()?;
//! tracing_subscriber::registry()
//!     .with(emf_tracing::EmfLayer::new(emf.clone()).with_property("HostId", "i-0123"))
//!     .init();
//! tracing::error!(attempt = 3, error = "timed out", "IMDS unreachable");
//! emf.shutdown(std::time::Duration::from_secs(2));
//! # Ok::<(), emf::Error>(())
//! ```

use std::{
    fmt,
    sync::{Arc, RwLock},
};

use emf::Emf;
use serde_json::{Map, Value};
use tracing::{
    Event, Subscriber,
    field::{Field, Visit},
    span::{Attributes, Id, Record},
};
use tracing_subscriber::{Layer, layer::Context, registry::LookupSpan};

/// Writes each event as an EMF record (see the crate docs).
pub struct EmfLayer {
    emf: Emf,
    namespace: Option<String>,
    properties: Properties,
}

/// The properties every record carries, settable after the layer is installed (a host id known
/// only once the app has looked it up).
#[derive(Clone, Default)]
pub struct Properties(Arc<RwLock<Vec<(String, Value)>>>);

impl Properties {
    /// Sets `name` (replacing its value when it is already set).
    pub fn set(&self, name: impl Into<String>, value: impl Into<Value>) {
        let (name, value) = (name.into(), value.into());
        let mut props = self.0.write().unwrap();
        match props.iter_mut().find(|(n, _)| *n == name) {
            Some(entry) => entry.1 = value,
            None => props.push((name, value)),
        }
    }
}

impl EmfLayer {
    pub fn new(emf: Emf) -> Self {
        Self { emf, namespace: None, properties: Properties::default() }
    }

    /// The layer's properties, to set more once it is installed.
    pub fn properties(&self) -> Properties {
        self.properties.clone()
    }

    /// The namespace the records declare (they carry no metrics, so nothing is published there).
    pub fn with_namespace(mut self, namespace: impl Into<String>) -> Self {
        self.namespace = Some(namespace.into());
        self
    }

    /// A property every record carries.
    pub fn with_property(self, name: impl Into<String>, value: impl Into<Value>) -> Self {
        self.properties.set(name, value);
        self
    }
}

/// A span's fields, kept in its extensions.
struct SpanFields(Map<String, Value>);

struct JsonVisitor<'a>(&'a mut Map<String, Value>);

impl Visit for JsonVisitor<'_> {
    fn record_f64(&mut self, field: &Field, value: f64) {
        self.0.insert(field.name().into(), Value::from(value));
    }
    fn record_i64(&mut self, field: &Field, value: i64) {
        self.0.insert(field.name().into(), Value::from(value));
    }
    fn record_u64(&mut self, field: &Field, value: u64) {
        self.0.insert(field.name().into(), Value::from(value));
    }
    fn record_bool(&mut self, field: &Field, value: bool) {
        self.0.insert(field.name().into(), Value::from(value));
    }
    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.insert(field.name().into(), Value::from(value));
    }
    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        // The whole chain, outermost first: "connect failed: connection refused".
        let mut chain = value.to_string();
        let mut source = value.source();
        while let Some(s) = source {
            chain.push_str(": ");
            chain.push_str(&s.to_string());
            source = s.source();
        }
        self.0.insert(field.name().into(), Value::from(chain));
    }
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.0.insert(field.name().into(), Value::from(format!("{value:?}")));
    }
}

/// tracing's field names, as EMF properties: `message` is the record's `Message`.
fn property_name(field: &str) -> String {
    if field == "message" { "Message".into() } else { field.into() }
}

impl<S> Layer<S> for EmfLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else { return };
        let mut fields = Map::new();
        attrs.record(&mut JsonVisitor(&mut fields));
        span.extensions_mut().insert(SpanFields(fields));
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else { return };
        let mut extensions = span.extensions_mut();
        if let Some(SpanFields(fields)) = extensions.get_mut::<SpanFields>() {
            values.record(&mut JsonVisitor(fields));
        }
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let mut logger = self.emf.logger();
        // A log record publishes no metric: no default dimensions either.
        logger.set_dimensions(Vec::new());
        if let Some(namespace) = &self.namespace {
            let _ = logger.set_namespace(namespace.clone());
        }
        for (name, value) in self.properties.0.read().unwrap().iter() {
            logger.put_property(name.clone(), value.clone());
        }
        let metadata = event.metadata();
        logger.put_property("Level", metadata.level().as_str());
        logger.put_property("Target", metadata.target());
        if let Some(scope) = ctx.event_scope(event) {
            for span in scope.from_root() {
                if let Some(SpanFields(fields)) = span.extensions().get::<SpanFields>() {
                    for (name, value) in fields {
                        logger.put_property(property_name(name), value.clone());
                    }
                }
            }
        }
        let mut fields = Map::new();
        event.record(&mut JsonVisitor(&mut fields));
        for (name, value) in fields {
            logger.put_property(property_name(&name), value);
        }
        logger.flush();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use emf::{Config, MemorySink};
    use serde_json::json;
    use tracing_subscriber::prelude::*;

    use super::*;

    #[derive(Debug)]
    struct Outer(std::io::Error);
    impl fmt::Display for Outer {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "IMDS request failed")
        }
    }
    impl std::error::Error for Outer {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(&self.0)
        }
    }

    #[test]
    fn an_event_is_a_metric_less_emf_record_with_its_spans_fields() {
        let sink = MemorySink::new();
        let emf = Emf::with_test_sink(Config { namespace: Some("app".into()), ..Default::default() }, Arc::new(sink.clone())).unwrap();
        let layer = EmfLayer::new(emf).with_property("HostId", "unknown");
        let properties = layer.properties();
        let subscriber = tracing_subscriber::registry().with(layer);
        tracing::subscriber::with_default(subscriber, || {
            properties.set("HostId", "i-1");
            let span = tracing::info_span!("startup", phase = "environment");
            let _entered = span.enter();
            let error = Outer(std::io::Error::new(std::io::ErrorKind::TimedOut, "timed out"));
            tracing::error!(attempt = 3u64, error = &error as &dyn std::error::Error, "IMDS unreachable");
        });
        let record = &sink.records()[0];
        let directive = &record["_aws"]["CloudWatchMetrics"][0];
        assert_eq!(directive["Metrics"], json!([]));
        assert_eq!(directive["Dimensions"], json!([[]]));
        assert_eq!(directive["Namespace"], "app");
        assert_eq!(record["Level"], "ERROR");
        assert_eq!(record["Message"], "IMDS unreachable");
        assert_eq!(record["phase"], "environment");
        assert_eq!(record["attempt"], 3);
        assert_eq!(record["error"], "IMDS request failed: timed out");
        assert_eq!(record["HostId"], "i-1");
    }
}
