// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! The golden files come from the app running against fakes. This checks them against what the
//! deployed app really sent (`observed/deployed-records.json`: the structure of real records from
//! the test deploy), so a fake that differs from AWS in a way the app's output shows fails here:
//! the same members in the same order, the same metadata, dimension sets, metrics and JSON types.

use std::path::Path;

use serde_json::Value;

fn read(path: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))).unwrap()
}

/// The JSON type, with the golden files' placeholders counted as the type they stand for.
fn type_name(value: &Value) -> &'static str {
    match value {
        Value::String(s) if s == "<float>" => "float",
        Value::String(s) if s == "<int>" || s == "<epoch-ms>" => "int",
        Value::String(_) => "str",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float",
        Value::Number(_) => "int",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
        Value::Null => "NoneType",
    }
}

fn signature(record: &Value) -> Value {
    let map = record.as_object().unwrap();
    let directive = &record["_aws"]["CloudWatchMetrics"][0];
    serde_json::json!({
        "keys": map.keys().collect::<Vec<_>>(),
        "awsKeys": record["_aws"].as_object().unwrap().keys().collect::<Vec<_>>(),
        "namespace": directive["Namespace"],
        "dimensions": directive["Dimensions"],
        "metrics": directive["Metrics"],
        "types": map.iter().filter(|(k, _)| *k != "_aws").map(|(k, v)| (k.clone(), Value::String(type_name(v).into()))).collect::<serde_json::Map<_, _>>(),
    })
}

#[test]
fn golden_records_have_the_structure_of_the_deployed_apps_records() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let observed = read(&root.join("observed/deployed-records.json"));
    let mut checked = 0;
    for (key, expected) in observed["records"].as_object().unwrap() {
        let (platform, operation) = key.split_once('/').unwrap();
        let golden = read(&root.join("golden").join(platform).join("healthy.json"));
        let record = if operation == "CacheRefresh" {
            golden["startup"]["cacheRefresh"][0].clone()
        } else {
            // The canary's requests carry its headers; the load balancer's health checks don't.
            let with_canary_headers = expected["keys"].as_array().unwrap().iter().any(|k| k == "InvocationId");
            golden["exchanges"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|e| e["request"]["headers"].as_object().unwrap().is_empty() != with_canary_headers)
                .flat_map(|e| e["emf"].as_array().unwrap().clone())
                .find(|r| r["Operation"] == operation)
                .unwrap_or_else(|| panic!("{key}: no golden record"))
        };
        assert_eq!(signature(&record), *expected, "{key}");
        checked += 1;
    }
    assert!(checked >= 10, "only {checked} observed records");
}
