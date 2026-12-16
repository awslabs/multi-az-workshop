// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Replaces what differs between two runs of the same app (clocks, generated ids, measured
//! latencies, addresses) with a placeholder naming its kind, so a golden file records the shape
//! and every fixed value, and a second run produces the same file.

use serde_json::{Map, Value};

/// EMF members whose value is a measured duration: the number's type is kept, the value isn't.
fn is_latency(name: &str) -> bool {
    name.ends_with("Latency")
}

/// A placeholder that keeps the JSON type: `<float>` for a non-integer-valued or float-typed
/// number, `<int>` for an integer.
fn number_placeholder(n: &serde_json::Number) -> Value {
    Value::String(if n.is_f64() { "<float>" } else { "<int>" }.to_string())
}

fn is_uuid(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    parts.len() == 5 && [8, 4, 4, 4, 12].iter().zip(&parts).all(|(len, p)| p.len() == *len && p.chars().all(|c| c.is_ascii_hexdigit()))
}

/// A W3C traceparent (`00-<32 hex>-<16 hex>-<2 hex>`), what ASP.NET reports as `Activity.Id`.
fn is_traceparent(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    parts.len() == 4 && [2, 32, 16, 2].iter().zip(&parts).all(|(len, p)| p.len() == *len && p.chars().all(|c| c.is_ascii_hexdigit()))
}

/// `yyyy-MM-ddTHH:mm:ss.ffffZ` (the cache worker's format), except the zero value .NET writes for
/// "never", which is a fixed value worth keeping.
fn is_timestamp(s: &str) -> bool {
    s.len() == 25 && s.ends_with('Z') && s.as_bytes()[10] == b'T' && !s.starts_with("0001-01-01")
}

/// An EMF record as the app sends it.
pub fn emf_record(record: &Value) -> Value {
    let Value::Object(map) = record else { return record.clone() };
    let mut out = Map::new();
    for (key, value) in map {
        let normalized = match (key.as_str(), value) {
            ("_aws", Value::Object(aws)) => {
                let mut aws = aws.clone();
                if let Some(Value::Number(_)) = aws.get("Timestamp") {
                    aws.insert("Timestamp".into(), Value::String("<epoch-ms>".into()));
                }
                Value::Object(aws)
            }
            (k, Value::Number(n)) if is_latency(k) => number_placeholder(n),
            ("RequestId", Value::String(s)) if is_uuid(s) => Value::String("<uuid>".into()),
            ("SourceIp", Value::String(_)) => Value::String("<ip>".into()),
            ("Exception", Value::Object(_)) => body(value),
            (_, Value::String(s)) => string(s),
            _ => value.clone(),
        };
        out.insert(key.clone(), normalized);
    }
    Value::Object(out)
}

/// Any other string: a generated id or a clock reading becomes its placeholder.
pub fn string(s: &str) -> Value {
    Value::String(if is_traceparent(s) {
        "<traceparent>".into()
    } else if is_uuid(s) {
        "<uuid>".into()
    } else if is_timestamp(s) {
        "<timestamp>".into()
    } else {
        s.to_string()
    })
}

/// A response header's value.
pub fn header(name: &str, value: &str) -> Value {
    match name {
        "date" => Value::String("<http-date>".into()),
        "content-length" => Value::String("<int>".into()),
        "x-server-side-latency" if value.parse::<u64>().is_ok() => Value::String("<int>".into()),
        _ => string(value),
    }
}

/// .NET exception members that change with the runtime and the build (call stacks, the remote
/// stack, the method that threw): the class and message chain is the contract, these aren't.
const EXCEPTION_DETAIL: &[&str] = &["StackTraceString", "RemoteStackTraceString", "ExceptionMethod", "WatsonBuckets", "HResult", "Source"];

/// A JSON response body or EMF property: every string normalized, recursively (a problem's
/// `traceId`, `detail` holding the app's own serialized JSON, a serialized exception).
pub fn body(value: &Value) -> Value {
    match value {
        // `/ride`'s table list is the database's catalogue, which differs by engine version.
        Value::Object(map) if map.contains_key("tables") => {
            let mut map = map.clone();
            if let Some(Value::Array(tables)) = map.get("tables") {
                let all_strings = tables.iter().all(Value::is_string);
                map.insert("tables".into(), Value::String(if all_strings { "<array of strings>" } else { "<array>" }.into()));
            }
            Value::Object(map.iter().map(|(k, v)| (k.clone(), if k == "tables" { v.clone() } else { body(v) })).collect())
        }
        Value::Object(map) if map.contains_key("ClassName") && map.contains_key("Message") => Value::Object(
            map.iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        if EXCEPTION_DETAIL.contains(&k.as_str()) && !v.is_null() { Value::String(format!("<{k}>")) } else { body(v) },
                    )
                })
                .collect(),
        ),
        Value::String(s) => match serde_json::from_str::<Value>(s) {
            Ok(inner @ (Value::Object(_) | Value::Array(_))) => Value::String(body(&inner).to_string()),
            _ => string(s),
        },
        Value::Array(items) => Value::Array(items.iter().map(body).collect()),
        Value::Object(map) => Value::Object(map.iter().map(|(k, v)| (k.clone(), body(v))).collect()),
        _ => value.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn emf_record_keeps_fixed_values_and_replaces_volatile_ones() {
        let record = json!({
            "_aws": {"Timestamp": 1797437160873u64, "LogGroupName": "/multi-az-workshop/frontend"},
            "Operation": "Ride",
            "RequestId": "4f583fc6-2987-4ed2-aaaa-5234a10ef349",
            "TraceId": "00-9f558915d5e004e06698fca4af626a60-9c2d01cf712967a9-00",
            "SourceIp": "::ffff:192.168.1.139",
            "Now": "2026-12-16T16:05:50.2146Z",
            "LastCacheRefresh": "0001-01-01T00:00:00.0000Z",
            "Success": 1.0,
            "SuccessLatency": 229.0,
            "HttpStatusCode": 200,
        });
        assert_eq!(
            emf_record(&record),
            json!({
                "_aws": {"Timestamp": "<epoch-ms>", "LogGroupName": "/multi-az-workshop/frontend"},
                "Operation": "Ride",
                "RequestId": "<uuid>",
                "TraceId": "<traceparent>",
                "SourceIp": "<ip>",
                "Now": "<timestamp>",
                "LastCacheRefresh": "0001-01-01T00:00:00.0000Z",
                "Success": 1.0,
                "SuccessLatency": "<float>",
                "HttpStatusCode": 200,
            })
        );
    }

    #[test]
    fn body_normalizes_json_inside_a_string() {
        let problem = json!({"traceId": "00-9f558915d5e004e06698fca4af626a60-9c2d01cf712967a9-00", "detail": "{\"statusCode\":500,\"id\":\"4f583fc6-2987-4ed2-aaaa-5234a10ef349\"}"});
        assert_eq!(body(&problem), json!({"traceId": "<traceparent>", "detail": "{\"statusCode\":500,\"id\":\"<uuid>\"}"}));
    }

    #[test]
    fn body_keeps_an_exceptions_class_and_message_chain_only() {
        let exception = json!({"ClassName": "Npgsql.NpgsqlException", "Message": "Failed to connect", "StackTraceString": "   at X", "InnerException": {"ClassName": "System.Net.Sockets.SocketException", "Message": "Connection refused", "StackTraceString": null}});
        assert_eq!(
            body(&exception),
            json!({"ClassName": "Npgsql.NpgsqlException", "Message": "Failed to connect", "StackTraceString": "<StackTraceString>", "InnerException": {"ClassName": "System.Net.Sockets.SocketException", "Message": "Connection refused", "StackTraceString": null}})
        );
    }

    #[test]
    fn body_replaces_the_table_list() {
        assert_eq!(
            body(&json!({"statusCode": 200, "tables": ["pg_type", "pg_class"]})),
            json!({"statusCode": 200, "tables": "<array of strings>"})
        );
    }

    #[test]
    fn header_placeholders() {
        assert_eq!(header("date", "Wed, 16 Dec 2026 16:05:50 GMT"), json!("<http-date>"));
        assert_eq!(header("x-server-side-latency", "12"), json!("<int>"));
        assert_eq!(header("server", "Kestrel"), json!("Kestrel"));
    }
}
