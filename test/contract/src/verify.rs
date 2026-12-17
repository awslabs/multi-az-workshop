// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Runs the Rust app through the golden files' scenarios and compares what it does with what the
//! C# app did. Every difference is a failure except those [`expected`] makes on the C# side
//! first: the decisions the rewrite took on purpose, each named.
//!
//! Objects compare by members (order isn't part of JSON's meaning, nor of EMF's); arrays compare
//! in order (dimension sets and metrics are declared in order, so their order is checked).

use std::path::Path;

use anyhow::bail;
use serde_json::Value;

use crate::capture;

/// The intended differences, applied to the C# app's golden record before the comparison.
fn expected(golden: &Value) -> Value {
    let mut golden = golden.clone();
    // (`get_mut`, never `[]`: indexing a missing member inserts a null.)
    for exchange in golden.get_mut("exchanges").and_then(Value::as_array_mut).into_iter().flatten() {
        let Some(response) = exchange.get_mut("response") else { continue };
        if let Some(headers) = response.get_mut("headers").and_then(Value::as_object_mut) {
            // Kestrel's own header (framing headers are dropped on both sides: `framing`).
            headers.remove("server");
            framing(headers);
            // axum answers HEAD on every GET route (the C# app answered it 405).
            if headers.get("allow").and_then(Value::as_str) == Some("GET") {
                headers.insert("allow".into(), Value::String("GET,HEAD".into()));
            }
        }
        // A database error's response carries the error's message, never the .NET exception
        // (class chain and call stacks).
        if let Some(body) = response.get_mut("body").and_then(Value::as_object_mut)
            && let Some(Value::String(detail)) = body.get("detail")
            && let Ok(mut parsed) = serde_json::from_str::<Value>(detail)
            && let Some(message) = parsed.get("exception").and_then(|e| e.get("Message")).and_then(Value::as_str)
        {
            parsed["exception"] = Value::String(message.to_string());
            body.insert("detail".into(), Value::String(parsed.to_string()));
        }
        for record in exchange.get_mut("emf").and_then(Value::as_array_mut).into_iter().flatten() {
            emf_record(record);
        }
    }
    if let Some(startup) = golden.get_mut("startup").and_then(Value::as_object_mut) {
        for record in startup.get_mut("cacheRefresh").and_then(Value::as_array_mut).into_iter().flatten() {
            emf_record(record);
        }
        // How IMDS is read differs (the C# app read each value several times); never while serving.
        startup.remove("imdsCalls");
    }
    if let Some(map) = golden.as_object_mut() {
        map.remove("image");
        // The C# app sent X-Ray segments to the daemon, not OTLP.
        map.remove("otlpExports");
    }
    golden
}

/// How each server frames a body (chunked, or a length) isn't part of the contract.
fn framing(headers: &mut serde_json::Map<String, Value>) {
    headers.remove("transfer-encoding");
    headers.remove("content-length");
}

fn emf_record(record: &mut Value) {
    let Some(map) = record.as_object_mut() else { return };
    // The operation for /health is named after the route, not the C# action (HealthCheck).
    if map.get("Operation").and_then(Value::as_str) == Some("HealthCheck") {
        map.insert("Operation".into(), Value::String("Health".into()));
    }
    // One-box mode is gone (never on in the deployment).
    map.remove("OneBox");
    // The sink's metadata stays in `_aws` (the specification); .NET also copied it to the root.
    map.remove("LogGroupName");
    map.remove("LogStreamName");
    // The database error's message (the Rust record holds its whole chain as text: checked below).
    if let Some(Value::Object(exception)) = map.get("Exception")
        && let Some(message) = exception.get("Message").and_then(Value::as_str)
    {
        map.insert("Exception".into(), Value::String(format!("<starts with>{message}")));
    }
}

/// Differences between `want` (the C# app, after [`expected`]) and `got` (the Rust app), as JSON
/// paths.
fn compare(path: &str, want: &Value, got: &Value, diffs: &mut Vec<String>) {
    match (want, got) {
        (Value::Object(w), Value::Object(g)) => {
            for (k, wv) in w {
                match g.get(k) {
                    Some(gv) => compare(&format!("{path}.{k}"), wv, gv, diffs),
                    None => diffs.push(format!("{path}.{k}: missing (want {wv})")),
                }
            }
            for k in g.keys().filter(|k| !w.contains_key(*k)) {
                diffs.push(format!("{path}.{k}: unexpected ({})", g[k]));
            }
        }
        (Value::Array(w), Value::Array(g)) => {
            if w.len() != g.len() {
                diffs.push(format!("{path}: {} items, want {} (got {got}, want {want})", g.len(), w.len()));
                return;
            }
            for (i, (wv, gv)) in w.iter().zip(g).enumerate() {
                compare(&format!("{path}[{i}]"), wv, gv, diffs);
            }
        }
        (Value::String(w), Value::String(g)) if w.starts_with("<starts with>") => {
            let prefix = &w["<starts with>".len()..];
            if !g.starts_with(prefix) {
                diffs.push(format!("{path}: {g:?} doesn't start with {prefix:?}"));
            }
        }
        // A string holding JSON (a problem's `detail`): compare what it holds.
        (Value::String(w), Value::String(g)) if w != g => match (serde_json::from_str::<Value>(w), serde_json::from_str::<Value>(g)) {
            (Ok(wj @ (Value::Object(_) | Value::Array(_))), Ok(gj)) => compare(&format!("{path}(json)"), &wj, &gj, diffs),
            _ => diffs.push(format!("{path}: {g:?}, want {w:?}")),
        },
        _ if want != got => diffs.push(format!("{path}: {got}, want {want}")),
        _ => {}
    }
}

fn report(platform: capture::Platform, name: &str, diffs: &[String], failures: &mut usize) {
    if diffs.is_empty() {
        eprintln!("verify: {}/{name}: as expected", platform.name());
    } else {
        *failures += 1;
        eprintln!("verify: {}/{name}: {} differences", platform.name(), diffs.len());
        for d in diffs {
            eprintln!("  {d}");
        }
    }
}

/// The Rust app verifies the database's certificate (the C# app didn't): one it doesn't trust
/// fails `/ride` with a 500 that says why, in the response and the record. The differences name
/// what failed, never the error text (it is the database connection's: the scenario's captured
/// file under target/ holds it for debugging).
fn untrusted_certificate(got: &Value) -> Vec<String> {
    let mut diffs = Vec::new();
    let exchange = &got["exchanges"][0];
    if exchange["response"]["status"] != 500 {
        diffs.push("/ride: the status isn't 500".to_string());
    }
    let detail: Value = exchange["response"]["body"]["detail"].as_str().and_then(|d| serde_json::from_str(d).ok()).unwrap_or_default();
    let exception = exchange["emf"][0]["Exception"].as_str().unwrap_or_default();
    if !detail["exception"].as_str().is_some_and(|e| e.starts_with("Failed to connect")) {
        diffs.push("/ride: the response's detail.exception isn't the connection failure".to_string());
    }
    if !exception.contains("certificate") {
        diffs.push("/ride: the record's Exception doesn't name the certificate".to_string());
    }
    diffs
}

/// A refused password fails `/ride` with a 500 whose response and record keep the host but not
/// the user the server named.
fn credentials_refused(got: &Value) -> Vec<String> {
    let mut diffs = Vec::new();
    let exchange = &got["exchanges"][0];
    if exchange["response"]["status"] != 500 {
        diffs.push("/ride: the status isn't 500".to_string());
    }
    let detail = exchange["response"]["body"]["detail"].as_str().unwrap_or_default();
    let exception = exchange["emf"][0]["Exception"].as_str().unwrap_or_default();
    for (what, text) in [("response", detail), ("record", exception)] {
        if text.contains("user \"postgres\"") || text.contains("user \\\"postgres\\\"") {
            diffs.push(format!("/ride: the {what} names the database user"));
        }
        if !text.contains("127.0.0.1:5432") {
            diffs.push(format!("/ride: the {what} doesn't name the database's address"));
        }
    }
    if !exception.contains("<redacted>") {
        diffs.push("/ride: the record's Exception doesn't show the redaction".to_string());
    }
    diffs
}

pub fn run(golden_dir: &Path) -> anyhow::Result<()> {
    let mut failures = 0;
    for (platform, name, got) in capture::run()? {
        // No scenario lets a database password reach a response or a record.
        let leaks = got.get("passwordLeaks").and_then(Value::as_u64).unwrap_or(1);
        if leaks > 0 {
            report(platform, name, &["a database password appears in a response or a record".to_string()], &mut failures);
            continue;
        }
        let mut got = got;
        if let Some(map) = got.as_object_mut() {
            map.remove("passwordLeaks");
        }
        if name == "database-credentials-refused" {
            let diffs = credentials_refused(&got);
            report(platform, name, &diffs, &mut failures);
            continue;
        }
        if name == "database-certificate-untrusted" {
            let diffs = untrusted_certificate(&got);
            if !diffs.is_empty() {
                let file = std::path::PathBuf::from("target/contract-verify").join(format!("{}-{name}.json", platform.name()));
                std::fs::create_dir_all(file.parent().unwrap())?;
                std::fs::write(&file, serde_json::to_string_pretty(&got)?)?;
                eprintln!("verify: {}/{name}: what the app did is in {}", platform.name(), file.display());
            }
            report(platform, name, &diffs, &mut failures);
            continue;
        }
        let file = golden_dir.join(platform.name()).join(format!("{name}.json"));
        let golden: Value = serde_json::from_str(&std::fs::read_to_string(&file)?)?;
        let mut diffs = Vec::new();
        // The Rust app never calls IMDS while serving, and its startup calls aren't the C# app's.
        if got["imdsCallsDuringRequests"] != Value::Array(Vec::new()) {
            diffs.push(format!("imdsCallsDuringRequests: {} (want none)", got["imdsCallsDuringRequests"]));
        }
        if let Some(startup) = got.get_mut("startup").and_then(Value::as_object_mut) {
            startup.remove("imdsCalls");
        }
        // Traces replace X-Ray: the Rust app exports spans to the agent's OTLP receiver.
        match got.as_object_mut().and_then(|m| m.remove("otlpExports")).and_then(|v| v.as_u64()) {
            Some(n) if n > 0 => {}
            other => diffs.push(format!("otlpExports: {other:?} (want at least one export of the requests' spans)")),
        }
        // The image names differ by implementation.
        if let Some(map) = got.as_object_mut() {
            map.remove("image");
        }
        for exchange in got.get_mut("exchanges").and_then(Value::as_array_mut).into_iter().flatten() {
            if let Some(headers) = exchange.get_mut("response").and_then(|r| r.get_mut("headers")).and_then(Value::as_object_mut) {
                framing(headers);
            }
        }
        compare("", &expected(&golden), &got, &mut diffs);
        report(platform, name, &diffs, &mut failures);
    }
    if failures > 0 {
        bail!("{failures} scenarios differ from the golden files");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn health_check_becomes_health_and_one_box_and_root_metadata_go() {
        let golden = json!({"exchanges": [{"response": {"headers": {"server": "Kestrel"}, "body": ""}, "emf": [{"Operation": "HealthCheck", "OneBox": false, "LogGroupName": "/lg", "Success": 1.0}]}], "startup": {"imdsCalls": [], "cacheRefresh": []}});
        assert_eq!(
            expected(&golden),
            json!({"exchanges": [{"response": {"headers": {}, "body": ""}, "emf": [{"Operation": "Health", "Success": 1.0}]}], "startup": {"cacheRefresh": []}})
        );
    }

    #[test]
    fn a_dotnet_exception_becomes_its_message() {
        let detail = json!({"statusCode": 500, "exception": {"ClassName": "Npgsql.NpgsqlException", "Message": "Failed to connect to 127.0.0.1:5439"}}).to_string();
        let golden = json!({"exchanges": [{"response": {"body": {"detail": detail}}, "emf": [{"Exception": {"ClassName": "X", "Message": "Failed to connect to 127.0.0.1:5439"}}]}]});
        let want = expected(&golden);
        let mut diffs = Vec::new();
        let got = json!({"exchanges": [{"response": {"body": {"detail": json!({"statusCode": 500, "exception": "Failed to connect to 127.0.0.1:5439"}).to_string()}}, "emf": [{"Exception": "Failed to connect to 127.0.0.1:5439: Connection refused (os error 111)"}]}]});
        compare("", &want, &got, &mut diffs);
        assert!(diffs.is_empty(), "{diffs:?}");
    }

    #[test]
    fn order_of_members_doesnt_matter_but_order_of_arrays_does() {
        let mut diffs = Vec::new();
        compare("", &json!({"a": 1, "b": [1, 2]}), &json!({"b": [1, 2], "a": 1}), &mut diffs);
        assert!(diffs.is_empty());
        compare("", &json!({"b": [1, 2]}), &json!({"b": [2, 1]}), &mut diffs);
        assert_eq!(diffs.len(), 2);
    }

    #[test]
    fn missing_and_unexpected_members_are_differences() {
        let mut diffs = Vec::new();
        compare("", &json!({"a": 1}), &json!({"b": 1}), &mut diffs);
        assert_eq!(diffs, [".a: missing (want 1)", ".b: unexpected (1)"]);
    }
}
