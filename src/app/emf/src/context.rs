// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value};

use crate::{Error, StorageResolution, Unit, limits::MAX_DIMENSION_SET_SIZE, validate};

/// An ordered set of dimension names and values (the order is the order CloudWatch is told).
/// Adding a name already in the set replaces its value in place.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DimensionSet(Vec<(String, String)>);

impl DimensionSet {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds `name` = `value`, validated.
    pub fn add(&mut self, name: impl Into<String>, value: impl Into<String>) -> Result<(), Error> {
        let (name, value) = (name.into(), value.into());
        validate::dimension(&name, &value)?;
        match self.0.iter_mut().find(|(n, _)| *n == name) {
            Some(entry) => entry.1 = value,
            None => {
                if self.0.len() == MAX_DIMENSION_SET_SIZE {
                    return Err(Error::DimensionSetTooLarge { max: MAX_DIMENSION_SET_SIZE, got: self.0.len() + 1 });
                }
                self.0.push((name, value));
            }
        }
        Ok(())
    }

    /// [`add`](Self::add), chained.
    pub fn with(mut self, name: impl Into<String>, value: impl Into<String>) -> Result<Self, Error> {
        self.add(name, value)?;
        Ok(self)
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(|(n, _)| n.as_str())
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0.iter().map(|(n, v)| (n.as_str(), v.as_str()))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// The default set's dimensions first, then this set's (a name in both keeps this set's value).
    fn merged_after(&self, defaults: &DimensionSet) -> Result<DimensionSet, Error> {
        let mut merged = defaults.clone();
        for (name, value) in self.iter() {
            merged.add(name, value)?;
        }
        Ok(merged)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Metric {
    pub unit: Unit,
    pub resolution: StorageResolution,
    pub values: Vec<f64>,
}

/// Everything one EMF record (or the records it splits into) carries.
#[derive(Debug, Clone)]
pub struct MetricsContext {
    pub(crate) namespace: String,
    pub(crate) properties: Map<String, Value>,
    pub(crate) dimensions: Vec<DimensionSet>,
    pub(crate) default_dimensions: DimensionSet,
    pub(crate) use_default_dimensions: bool,
    pub(crate) metrics: Vec<(String, Metric)>,
    pub(crate) meta: Map<String, Value>,
    pub(crate) timestamp_ms: u64,
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or_default()
}

impl MetricsContext {
    pub fn new(namespace: impl Into<String>, default_dimensions: DimensionSet) -> Self {
        Self {
            namespace: namespace.into(),
            properties: Map::new(),
            dimensions: Vec::new(),
            default_dimensions,
            use_default_dimensions: true,
            metrics: Vec::new(),
            meta: Map::new(),
            timestamp_ms: now_ms(),
        }
    }

    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    pub fn set_namespace(&mut self, namespace: impl Into<String>) -> Result<(), Error> {
        let namespace = namespace.into();
        validate::namespace(&namespace)?;
        self.namespace = namespace;
        Ok(())
    }

    pub fn put_metric(&mut self, name: impl Into<String>, value: f64, unit: Unit, resolution: StorageResolution) -> Result<(), Error> {
        let name = name.into();
        validate::metric(&name, value)?;
        match self.metrics.iter_mut().find(|(n, _)| *n == name) {
            Some((_, metric)) => {
                if metric.resolution != resolution {
                    return Err(Error::Metric(name, "already has another storage resolution in this record"));
                }
                metric.values.push(value);
            }
            None => self.metrics.push((name, Metric { unit, resolution, values: vec![value] })),
        }
        Ok(())
    }

    pub fn put_property(&mut self, name: impl Into<String>, value: impl Into<Value>) -> Result<(), Error> {
        let name = name.into();
        validate::property(&name)?;
        self.properties.insert(name, value.into());
        Ok(())
    }

    pub fn property(&self, name: &str) -> Option<&Value> {
        self.properties.get(name)
    }

    /// Adds a dimension set to those already there.
    pub fn put_dimensions(&mut self, set: DimensionSet) {
        if !self.dimensions.contains(&set) {
            self.dimensions.push(set);
        }
    }

    /// Replaces every dimension set, and stops using the default dimensions (as the official
    /// libraries' `SetDimensions` does).
    pub fn set_dimensions(&mut self, sets: Vec<DimensionSet>) {
        self.set_dimensions_with_default(false, sets);
    }

    pub fn set_dimensions_with_default(&mut self, use_default: bool, sets: Vec<DimensionSet>) {
        self.use_default_dimensions = use_default;
        self.dimensions.clear();
        for set in sets {
            self.put_dimensions(set);
        }
    }

    pub fn reset_dimensions(&mut self, use_default: bool) {
        self.set_dimensions_with_default(use_default, Vec::new());
    }

    pub fn set_default_dimensions(&mut self, defaults: DimensionSet) {
        self.default_dimensions = defaults;
    }

    pub fn put_metadata(&mut self, name: impl Into<String>, value: impl Into<Value>) {
        self.meta.insert(name.into(), value.into());
    }

    pub fn set_timestamp_ms(&mut self, timestamp_ms: u64) {
        self.timestamp_ms = timestamp_ms;
    }

    pub fn timestamp_ms(&self) -> u64 {
        self.timestamp_ms
    }

    pub fn has_metrics(&self) -> bool {
        !self.metrics.is_empty()
    }

    /// The dimension sets the record declares: each custom set after the defaults (when used),
    /// or the defaults alone when there is no custom set.
    pub fn dimension_sets(&self) -> Result<Vec<DimensionSet>, Error> {
        if !self.use_default_dimensions || self.default_dimensions.is_empty() {
            return Ok(self.dimensions.clone());
        }
        if self.dimensions.is_empty() {
            return Ok(vec![self.default_dimensions.clone()]);
        }
        self.dimensions.iter().map(|set| set.merged_after(&self.default_dimensions)).collect()
    }

    /// The context the next record starts from after a flush: the same namespace, properties and
    /// defaults, the dimensions kept or not, no metrics, a new timestamp.
    pub(crate) fn after_flush(&self, keep_dimensions: bool) -> MetricsContext {
        MetricsContext {
            namespace: self.namespace.clone(),
            properties: self.properties.clone(),
            dimensions: if keep_dimensions { self.dimensions.clone() } else { Vec::new() },
            default_dimensions: self.default_dimensions.clone(),
            use_default_dimensions: self.use_default_dimensions,
            metrics: Vec::new(),
            meta: Map::new(),
            timestamp_ms: now_ms(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(pairs: &[(&str, &str)]) -> DimensionSet {
        pairs.iter().try_fold(DimensionSet::new(), |s, (k, v)| s.with(*k, *v)).unwrap()
    }

    #[test]
    fn defaults_are_merged_before_each_custom_set() {
        let mut ctx = MetricsContext::new("ns", set(&[("ServiceName", "svc")]));
        ctx.put_dimensions(set(&[("Operation", "Ride")]));
        assert_eq!(ctx.dimension_sets().unwrap(), vec![set(&[("ServiceName", "svc"), ("Operation", "Ride")])]);
    }

    #[test]
    fn set_dimensions_drops_the_defaults() {
        let mut ctx = MetricsContext::new("ns", set(&[("ServiceName", "svc")]));
        ctx.set_dimensions(vec![set(&[("Region", "us-east-2")])]);
        assert_eq!(ctx.dimension_sets().unwrap(), vec![set(&[("Region", "us-east-2")])]);
    }

    #[test]
    fn defaults_alone_when_no_custom_set() {
        let ctx = MetricsContext::new("ns", set(&[("ServiceName", "svc")]));
        assert_eq!(ctx.dimension_sets().unwrap(), vec![set(&[("ServiceName", "svc")])]);
    }

    #[test]
    fn a_metric_put_twice_collects_both_values() {
        let mut ctx = MetricsContext::new("ns", DimensionSet::new());
        ctx.put_metric("Latency", 1.0, Unit::Milliseconds, StorageResolution::Standard).unwrap();
        ctx.put_metric("Latency", 2.0, Unit::Milliseconds, StorageResolution::Standard).unwrap();
        assert_eq!(ctx.metrics[0].1.values, vec![1.0, 2.0]);
        assert!(ctx.put_metric("Latency", 3.0, Unit::Milliseconds, StorageResolution::High).is_err());
    }

    #[test]
    fn a_dimension_set_holds_thirty() {
        let mut s = DimensionSet::new();
        for i in 0..30 {
            s.add(format!("d{i}"), "v").unwrap();
        }
        assert_eq!(s.add("d30", "v"), Err(Error::DimensionSetTooLarge { max: 30, got: 31 }));
        s.add("d0", "replaced").unwrap();
        assert_eq!(s.len(), 30);
    }
}
