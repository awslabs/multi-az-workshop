// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! A context as EMF records: `_aws` first (`Timestamp`, one `CloudWatchMetrics` directive with
//! `Namespace`, `Metrics`, `Dimensions` in the .NET library's order, then the sink's metadata),
//! then the properties, the dimension values, the metric values. Past 100 metrics, or 100 values
//! of one metric, the context becomes several records, each with the properties and dimensions.

use serde_json::{Map, Value, json};

use crate::{
    Error, MetricsContext, StorageResolution,
    limits::{MAX_METRICS_PER_EVENT, MAX_VALUES_PER_METRIC},
};

/// The records for `ctx`, one JSON document each. With `metric_extraction` off, the records are
/// plain structured logs (no `_aws`).
pub fn serialize(ctx: &MetricsContext, metric_extraction: bool) -> Result<Vec<String>, Error> {
    let sets = ctx.dimension_sets()?;
    // The specification's schema wants at least one dimension set, and allows an empty one.
    let mut dimension_names: Vec<Vec<&str>> = sets.iter().map(|s| s.names().collect()).collect();
    if dimension_names.is_empty() {
        dimension_names.push(Vec::new());
    }

    let body = |metric_definitions: Vec<Value>| -> Map<String, Value> {
        let mut root = Map::new();
        if metric_extraction {
            let mut aws = Map::new();
            aws.insert("Timestamp".into(), json!(ctx.timestamp_ms));
            aws.insert(
                "CloudWatchMetrics".into(),
                json!([{ "Namespace": ctx.namespace, "Metrics": metric_definitions, "Dimensions": dimension_names }]),
            );
            for (k, v) in &ctx.meta {
                aws.insert(k.clone(), v.clone());
            }
            root.insert("_aws".into(), Value::Object(aws));
        }
        for (k, v) in &ctx.properties {
            root.insert(k.clone(), v.clone());
        }
        for set in &sets {
            for (name, value) in set.iter() {
                root.entry(name.to_string()).or_insert_with(|| Value::String(value.to_string()));
            }
        }
        root
    };

    let mut records = Vec::new();
    if ctx.metrics.is_empty() {
        records.push(Value::Object(body(Vec::new())).to_string());
        return Ok(records);
    }

    // Batch `b` carries each metric's values [b*100, (b+1)*100); a batch holds at most 100 metrics.
    let batches = ctx.metrics.iter().map(|(_, m)| m.values.len().div_ceil(MAX_VALUES_PER_METRIC)).max().unwrap_or(1);
    for batch in 0..batches {
        let in_batch: Vec<_> = ctx
            .metrics
            .iter()
            .filter_map(|(name, m)| {
                let start = batch * MAX_VALUES_PER_METRIC;
                (start < m.values.len()).then(|| (name, m, &m.values[start..(start + MAX_VALUES_PER_METRIC).min(m.values.len())]))
            })
            .collect();
        for chunk in in_batch.chunks(MAX_METRICS_PER_EVENT) {
            let definitions = chunk
                .iter()
                .map(|(name, m, _)| {
                    let mut def = json!({"Name": name, "Unit": m.unit.as_str()});
                    if m.resolution == StorageResolution::High {
                        def["StorageResolution"] = json!(m.resolution.seconds());
                    }
                    def
                })
                .collect();
            let mut root = body(definitions);
            for (name, _, values) in chunk {
                root.insert((*name).clone(), if values.len() == 1 { json!(values[0]) } else { json!(values) });
            }
            records.push(Value::Object(root).to_string());
        }
    }
    Ok(records)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DimensionSet, Unit};

    fn parse(records: &[String]) -> Vec<Value> {
        records.iter().map(|r| serde_json::from_str(r).unwrap()).collect()
    }

    #[test]
    fn a_record_in_the_dotnet_librarys_shape() {
        let mut ctx = MetricsContext::new("multi-az-workshop/frontend", DimensionSet::new());
        ctx.set_timestamp_ms(1797437160873);
        ctx.put_property("Path", "/ride").unwrap();
        ctx.set_dimensions(vec![
            DimensionSet::new().with("Operation", "Ride").unwrap().with("Region", "us-east-2").unwrap(),
            DimensionSet::new().with("Region", "us-east-2").unwrap(),
        ]);
        ctx.put_metadata("LogGroupName", "/multi-az-workshop/frontend");
        ctx.put_metric("Success", 1.0, Unit::Count, StorageResolution::Standard).unwrap();
        let record = &parse(&serialize(&ctx, true).unwrap())[0];
        assert_eq!(
            record.to_string(),
            json!({
                "_aws": {
                    "Timestamp": 1797437160873u64,
                    "CloudWatchMetrics": [{
                        "Namespace": "multi-az-workshop/frontend",
                        "Metrics": [{"Name": "Success", "Unit": "Count"}],
                        "Dimensions": [["Operation", "Region"], ["Region"]],
                    }],
                    "LogGroupName": "/multi-az-workshop/frontend",
                },
                "Path": "/ride",
                "Operation": "Ride",
                "Region": "us-east-2",
                "Success": 1.0,
            })
            .to_string()
        );
    }

    #[test]
    fn a_record_without_metrics_is_still_emf() {
        let mut ctx = MetricsContext::new("ns", DimensionSet::new());
        ctx.put_property("Message", "hello").unwrap();
        let record = &parse(&serialize(&ctx, true).unwrap())[0];
        assert_eq!(record["_aws"]["CloudWatchMetrics"][0]["Metrics"], json!([]));
        assert_eq!(record["Message"], "hello");
        assert_eq!(record["_aws"]["CloudWatchMetrics"][0]["Dimensions"], json!([[]]));
    }

    #[test]
    fn without_metric_extraction_there_is_no_aws_member() {
        let mut ctx = MetricsContext::new("ns", DimensionSet::new());
        ctx.put_metric("M", 1.0, Unit::Count, StorageResolution::Standard).unwrap();
        let record = &parse(&serialize(&ctx, false).unwrap())[0];
        assert!(record.get("_aws").is_none());
        assert_eq!(record["M"], 1.0);
    }

    #[test]
    fn splits_past_100_metrics() {
        let mut ctx = MetricsContext::new("ns", DimensionSet::new());
        for i in 0..150 {
            ctx.put_metric(format!("m{i}"), i as f64, Unit::Count, StorageResolution::Standard).unwrap();
        }
        let records = parse(&serialize(&ctx, true).unwrap());
        assert_eq!(records.len(), 2);
        assert_eq!(records[0]["_aws"]["CloudWatchMetrics"][0]["Metrics"].as_array().unwrap().len(), 100);
        assert_eq!(records[1]["_aws"]["CloudWatchMetrics"][0]["Metrics"].as_array().unwrap().len(), 50);
        assert_eq!(records[1]["m149"], 149.0);
    }

    #[test]
    fn splits_past_100_values_of_one_metric() {
        let mut ctx = MetricsContext::new("ns", DimensionSet::new());
        for i in 0..250 {
            ctx.put_metric("Latency", i as f64, Unit::Milliseconds, StorageResolution::Standard).unwrap();
        }
        ctx.put_metric("Count", 1.0, Unit::Count, StorageResolution::Standard).unwrap();
        let records = parse(&serialize(&ctx, true).unwrap());
        assert_eq!(records.len(), 3);
        assert_eq!(records[0]["Latency"].as_array().unwrap().len(), 100);
        assert_eq!(records[2]["Latency"].as_array().unwrap().len(), 50);
        assert_eq!(records[0]["Count"], 1.0);
        assert!(records[1].get("Count").is_none());
    }

    #[test]
    fn high_resolution_is_declared() {
        let mut ctx = MetricsContext::new("ns", DimensionSet::new());
        ctx.put_metric("M", 1.0, Unit::Count, StorageResolution::High).unwrap();
        let record = &parse(&serialize(&ctx, true).unwrap())[0];
        assert_eq!(record["_aws"]["CloudWatchMetrics"][0]["Metrics"][0]["StorageResolution"], 1);
    }
}
