// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

use serde_json::Value;

use crate::{DimensionSet, Emf, Error, MetricsContext, StorageResolution, Unit};

/// Collects one record's metrics, properties and dimensions, and sends it on
/// [`flush`](Self::flush), or when dropped with anything unsent (as .NET's `using` does). After a
/// flush the logger keeps its namespace, properties and dimensions and starts a new record.
pub struct MetricsLogger {
    emf: Emf,
    ctx: MetricsContext,
    unsent: bool,
    /// Keep the dimensions after a flush (the official libraries' default).
    pub flush_preserves_dimensions: bool,
}

impl MetricsLogger {
    pub(crate) fn new(emf: Emf) -> Self {
        let ctx = MetricsContext::new(emf.inner.namespace.clone(), emf.inner.default_dimensions.clone());
        Self { emf, ctx, unsent: false, flush_preserves_dimensions: true }
    }

    pub fn set_namespace(&mut self, namespace: impl Into<String>) -> Result<&mut Self, Error> {
        self.ctx.set_namespace(namespace)?;
        Ok(self)
    }

    pub fn put_metric(&mut self, name: impl Into<String>, value: f64, unit: Unit) -> Result<&mut Self, Error> {
        self.put_metric_with_resolution(name, value, unit, StorageResolution::Standard)
    }

    pub fn put_metric_with_resolution(
        &mut self,
        name: impl Into<String>,
        value: f64,
        unit: Unit,
        resolution: StorageResolution,
    ) -> Result<&mut Self, Error> {
        self.ctx.put_metric(name, value, unit, resolution)?;
        self.unsent = true;
        Ok(self)
    }

    /// A property: any JSON value (strings, numbers, booleans, arrays, objects).
    pub fn put_property(&mut self, name: impl Into<String>, value: impl Into<Value>) -> &mut Self {
        // `_aws` is the only name refused; a caller passing it has a bug the record shows.
        let name = name.into();
        if self.ctx.put_property(name.clone(), value).is_err() {
            let _ = self.ctx.put_property("InvalidPropertyName", name);
        }
        self.unsent = true;
        self
    }

    pub fn property(&self, name: &str) -> Option<&Value> {
        self.ctx.property(name)
    }

    pub fn put_dimensions(&mut self, set: DimensionSet) -> &mut Self {
        self.ctx.put_dimensions(set);
        self
    }

    /// Replaces every dimension set and drops the default dimensions.
    pub fn set_dimensions(&mut self, sets: Vec<DimensionSet>) -> &mut Self {
        self.ctx.set_dimensions(sets);
        self
    }

    pub fn set_dimensions_with_default(&mut self, use_default: bool, sets: Vec<DimensionSet>) -> &mut Self {
        self.ctx.set_dimensions_with_default(use_default, sets);
        self
    }

    pub fn reset_dimensions(&mut self, use_default: bool) -> &mut Self {
        self.ctx.reset_dimensions(use_default);
        self
    }

    pub fn set_timestamp_ms(&mut self, timestamp_ms: u64) -> &mut Self {
        self.ctx.set_timestamp_ms(timestamp_ms);
        self
    }

    pub fn context(&self) -> &MetricsContext {
        &self.ctx
    }

    /// Sends the record now (to the sink's queue: never blocks on the network).
    pub fn flush(&mut self) {
        let mut ctx = self.ctx.after_flush(self.flush_preserves_dimensions);
        std::mem::swap(&mut ctx, &mut self.ctx);
        for (name, value) in &self.emf.inner.properties {
            if ctx.property(name).is_none() {
                let _ = ctx.put_property(name.clone(), value.clone());
            }
        }
        for (name, value) in &self.emf.inner.metadata {
            ctx.put_metadata(name.clone(), value.clone());
        }
        self.emf.inner.sink.accept(&ctx);
        self.unsent = false;
    }
}

impl Drop for MetricsLogger {
    fn drop(&mut self) {
        if self.unsent {
            self.flush();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;

    use crate::{Config, MemorySink};

    use super::*;

    fn emf(sink: &MemorySink) -> Emf {
        let config = Config {
            namespace: Some("ns".into()),
            service_name: Some("svc".into()),
            log_group_name: Some("/lg".into()),
            ..Default::default()
        };
        Emf::with_test_sink(config, Arc::new(sink.clone())).unwrap()
    }

    #[test]
    fn a_dropped_logger_with_unsent_data_is_flushed() {
        let sink = MemorySink::new();
        {
            let mut m = emf(&sink).logger();
            m.put_metric("Success", 1.0, Unit::Count).unwrap();
        }
        let records = sink.records();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["Success"], 1.0);
        assert_eq!(records[0]["_aws"]["LogGroupName"], "/lg");
        assert_eq!(records[0]["_aws"]["CloudWatchMetrics"][0]["Dimensions"], json!([["LogGroup", "ServiceName", "ServiceType"]]));
    }

    #[test]
    fn a_logger_with_nothing_put_sends_nothing() {
        let sink = MemorySink::new();
        drop(emf(&sink).logger());
        assert!(sink.records().is_empty());
    }

    #[test]
    fn flush_starts_a_new_record_that_keeps_properties_and_dimensions() {
        let sink = MemorySink::new();
        let mut m = emf(&sink).logger();
        m.put_property("HostId", "h").set_dimensions(vec![DimensionSet::new().with("Region", "us-east-2").unwrap()]);
        m.put_metric("A", 1.0, Unit::Count).unwrap();
        m.flush();
        m.put_metric("B", 2.0, Unit::Count).unwrap();
        m.flush();
        let records = sink.records();
        assert_eq!(records.len(), 2);
        assert!(records[1].get("A").is_none());
        assert_eq!(records[1]["HostId"], "h");
        assert_eq!(records[1]["_aws"]["CloudWatchMetrics"][0]["Dimensions"], json!([["Region"]]));
    }

    #[test]
    fn the_aws_property_name_is_refused_visibly() {
        let sink = MemorySink::new();
        let mut m = emf(&sink).logger();
        m.put_property("_aws", "x");
        m.flush();
        assert_eq!(sink.records()[0]["InvalidPropertyName"], "_aws");
    }
}
