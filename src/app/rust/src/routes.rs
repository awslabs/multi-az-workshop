// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! The routes, their responses, and each request's EMF record (golden `*/healthy.json`,
//! `*/database-unreachable.json`, `*/database-id-unset.json`, `ec2/failing-build.json`).

use std::{sync::Arc, time::Duration};

use axum::{
    Extension, Router,
    extract::State,
    response::{IntoResponse, Response},
    routing::get,
};
use emf::{DimensionSet, Emf, Unit};
use emf_axum::{EmfLayer, Metrics, RequestInfo, operation};
use http::{HeaderValue, StatusCode, header::CONTENT_TYPE, response::Parts};
use rand::RngExt;
use serde_json::{Value, json};

use crate::{NAMESPACE, cache::Cache, environment::Environment, telemetry::RequestTrace};

#[derive(Clone)]
pub struct AppState {
    pub env: Arc<Environment>,
    pub cache: Cache,
    /// The database's TLS client (the RDS certificate authorities).
    pub tls: Arc<rustls::ClientConfig>,
}

/// The routes, wrapped in the EMF layer (so unmatched requests get a record too).
pub fn router(state: AppState, emf: Emf) -> Router {
    let env = state.env.clone();
    Router::new()
        .route("/health", get(work).route_layer(operation("Health")))
        .route("/home", get(work).route_layer(operation("Home")))
        .route("/signin", get(work).route_layer(operation("Signin")))
        .route("/pay", get(pay).route_layer(operation("Pay")))
        .route("/ride", get(ride).route_layer(operation("Ride")))
        .with_state(state)
        .layer(EmfLayer::new(emf, |_, _| {}, move |request, response, metrics, elapsed| record(&env, request, response, metrics, elapsed)))
}

const JSON: &str = "application/json; charset=utf-8";

fn json_response(status: StatusCode, body: Value) -> Response {
    let mut response = (status, body.to_string()).into_response();
    response.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static(JSON));
    response
}

/// ASP.NET's problem details for `status`, `detail` holding the app's JSON as a string (golden).
fn problem(status: StatusCode, detail: Value, trace: Option<&RequestTrace>) -> Response {
    let (kind, title) = match status {
        StatusCode::NOT_FOUND => ("https://tools.ietf.org/html/rfc9110#section-15.5.5", "Not Found"),
        _ => ("https://tools.ietf.org/html/rfc9110#section-15.6.1", "An error occurred while processing your request."),
    };
    let mut body = json!({"type": kind, "title": title, "status": status.as_u16(), "detail": detail.to_string()});
    if let Some(trace) = trace {
        body["traceId"] = Value::String(trace.traceparent.clone());
    }
    json_response(status, body)
}

/// Where the answer came from, in every response.
fn location(env: &Environment, status: u16) -> Value {
    json!({"statusCode": status, "region": env.region, "azId": env.az_id, "instanceId": env.instance_id, "hostId": env.host_id})
}

/// 1 to 19 ms of "work", as the C# app's `Thread.Sleep(rand.Next(1, 20))`.
async fn simulated_work() {
    let ms = rand::rng().random_range(1..20);
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

async fn work(State(state): State<AppState>) -> Response {
    simulated_work().await;
    json_response(StatusCode::OK, location(&state.env, 200))
}

/// Lab 7's failing deployment is this route built with `--features fail`.
async fn pay(State(state): State<AppState>, trace: Option<Extension<RequestTrace>>) -> Response {
    simulated_work().await;
    if cfg!(feature = "fail") {
        return problem(StatusCode::INTERNAL_SERVER_ERROR, location(&state.env, 500), trace.as_deref());
    }
    json_response(StatusCode::OK, location(&state.env, 200))
}

async fn ride(State(state): State<AppState>, metrics: Metrics, trace: Option<Extension<RequestTrace>>) -> Response {
    let database = state.cache.read().unwrap().clone();
    let Some(database) = database else {
        metrics.with(|m| {
            m.put_property("Exception", "No connection string.");
        });
        let mut detail = location(&state.env, 404);
        detail.as_object_mut().unwrap().shift_insert(
            1,
            "problem".into(),
            "Connection string was empty, check secrets manager configuration.".into(),
        );
        return problem(StatusCode::NOT_FOUND, detail, trace.as_deref());
    };
    // As the C# app measured it: the connection and the query.
    let started = std::time::Instant::now();
    match database.table_names(&state.tls).await {
        Ok(tables) => {
            let ms = started.elapsed().as_secs_f64() * 1000.0;
            metrics.with(|m| {
                let _ = m.put_metric("QueryLatency", ms, Unit::Milliseconds);
            });
            let mut body = location(&state.env, 200);
            body.as_object_mut().unwrap().shift_insert(1, "tables".into(), json!(tables));
            json_response(StatusCode::OK, body)
        }
        Err(error) => {
            // Never the username or password (a server error can name the user).
            metrics.with(|m| {
                m.put_property("Exception", database.redact(&format!("{error:#}")));
            });
            // The message only: never a call stack (the C# app sent the whole .NET exception).
            let mut detail = location(&state.env, 500);
            detail.as_object_mut().unwrap().shift_insert(1, "exception".into(), database.redact(&error.to_string()).into());
            problem(StatusCode::INTERNAL_SERVER_ERROR, detail, trace.as_deref())
        }
    }
}

fn dimensions(sets: &[&[(&str, &str)]]) -> Vec<DimensionSet> {
    sets.iter().filter_map(|set| set.iter().try_fold(DimensionSet::new(), |s, (k, v)| s.with(*k, *v)).ok()).collect()
}

/// The request's record and response headers, once the handler has answered: the C# app's
/// `SetupMetricsLogger` and `SetupEmfMiddleware`.
fn record(env: &Environment, request: &RequestInfo, response: &mut Parts, metrics: &Metrics, elapsed: Duration) {
    let operation = metrics.operation();
    let trace = request.extensions.get::<RequestTrace>();
    if let (Some(trace), Some(op)) = (trace, &operation) {
        *trace.operation.lock().unwrap() = Some(op.clone());
    }
    let status = response.status.as_u16();
    let ms = elapsed.as_secs_f64() * 1000.0;
    let request_id = uuid::Uuid::new_v4().to_string();
    let echoed = ["x-amzn-trace-id", "x-invocation-id", "x-lambda-requestid"];

    metrics.with(|m| {
        let _ = m.set_namespace(NAMESPACE);
        m.put_property("AZ", env.az.as_str());
        m.put_property("Path", request.uri.path());
        m.put_property("Environment", env.platform.name());
        if let Some(host) = request.header("host") {
            m.put_property("Host", host);
        }
        if let Some(addr) = request.remote_addr {
            m.put_property("SourceIp", addr.ip().to_string());
        }
        let forwarded: Vec<Value> =
            request.headers.get_all("x-forwarded-for").iter().filter_map(|v| v.to_str().ok()).map(Value::from).collect();
        if !forwarded.is_empty() {
            m.put_property("X-Forwarded-For", forwarded);
        }
        if let Some(xray) = request.header("x-amzn-trace-id") {
            m.put_property("X-Amzn-Trace-Id", xray);
        }
        if let Some(trace) = trace {
            m.put_property("TraceId", trace.traceparent.as_str());
        }
        if let Some(state) = request.header("tracestate") {
            m.put_property("TraceState", state);
        }
        if let Some(id) = request.header("x-invocation-id") {
            m.put_property("InvocationId", id);
        }
        if let Some(id) = request.header("x-lambda-requestid") {
            m.put_property("LambdaRequestId", id);
        }
        m.put_property("HttpStatusCode", status);
        m.put_property("RequestId", request_id.as_str());

        let (region, az_id, instance, host) = (env.region.as_str(), env.az_id.as_str(), env.instance_id.as_str(), env.host_id.as_str());
        let mut sets = Vec::new();
        if let Some(op) = operation.as_deref() {
            sets.extend(dimensions(&[
                &[("Operation", op), ("Region", region), ("AZ-ID", az_id)],
                &[("Operation", op), ("Region", region)],
            ]));
        } else {
            sets.extend(dimensions(&[&[("Region", region), ("AZ-ID", az_id)], &[("Region", region)]]));
        }
        sets.extend(dimensions(&[&[("Region", region), ("InstanceId", instance)], &[("Region", region), ("HostId", host)]]));
        if let Some(op) = operation.as_deref() {
            sets.extend(dimensions(&[
                &[("Operation", op), ("Region", region), ("InstanceId", instance)],
                &[("Operation", op), ("Region", region), ("HostId", host)],
            ]));
        }
        m.set_dimensions(sets);

        let (success, fault, error, failure, latency) = match status {
            200..=399 => (1.0, 0.0, 0.0, 0.0, "SuccessLatency"),
            400..=499 => (0.0, 0.0, 1.0, 0.0, "ErrorLatency"),
            500..=599 => (0.0, 1.0, 0.0, 0.0, "FaultLatency"),
            _ => (0.0, 0.0, 0.0, 1.0, "UnknownResponseLatency"),
        };
        for (name, value, unit) in [
            ("Success", success, Unit::Count),
            ("Fault", fault, Unit::Count),
            ("Error", error, Unit::Count),
            ("Failure", failure, Unit::Count),
            (latency, ms, Unit::Milliseconds),
        ] {
            let _ = m.put_metric(name, value, unit);
        }
    });

    let headers = &mut response.headers;
    headers.insert("x-server-side-latency", HeaderValue::from(elapsed.as_millis() as u64));
    for name in echoed {
        if let Some(value) = request.headers.get(name) {
            headers.insert(name, value.clone());
        }
    }
    if let Ok(value) = HeaderValue::from_str(&request_id) {
        headers.insert("x-requestid", value);
    }
}

#[cfg(test)]
mod tests {
    use axum::body::{Body, to_bytes};
    use emf::{Config, MemorySink};
    use http::Request;
    use tower::ServiceExt;

    use super::*;
    use crate::{database::Database, environment::Platform};

    fn env() -> Arc<Environment> {
        Arc::new(Environment {
            platform: Platform::Ec2,
            region: "us-east-2".into(),
            az: "us-east-2b".into(),
            az_id: "use2-az2".into(),
            instance_id: "i-1".into(),
            host_id: "i-1".into(),
        })
    }

    fn app(sink: &MemorySink, database: Option<Database>) -> Router {
        let config = Config { log_group_name: Some(crate::LOG_GROUP.into()), log_stream_name: Some("i-1".into()), ..Default::default() };
        let emf = Emf::with_test_sink(config, Arc::new(sink.clone())).unwrap();
        let cache = Cache::default();
        *cache.write().unwrap() = database;
        router(AppState { env: env(), cache, tls: crate::database::tests::test_tls() }, emf)
    }

    async fn send(app: Router, method: &str, path: &str) -> (http::response::Parts, Value) {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("host", "alb.internal")
            .header("x-invocation-id", "inv-1")
            .header("x-forwarded-for", "192.168.2.15");
        request = request.header("x-amzn-trace-id", "Root=1-6b22b6ae-0ddefaf93c05601537a7e8d1");
        let mut request = request.body(Body::empty()).unwrap();
        request.extensions_mut().insert(RequestTrace::new("00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01"));
        let (parts, body) = app.oneshot(request).await.unwrap().into_parts();
        let bytes = to_bytes(body, 1 << 20).await.unwrap();
        (parts, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    fn dims(record: &Value) -> Value {
        record["_aws"]["CloudWatchMetrics"][0]["Dimensions"].clone()
    }

    fn metric_names(record: &Value) -> Vec<String> {
        record["_aws"]["CloudWatchMetrics"][0]["Metrics"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["Name"].as_str().unwrap().to_string())
            .collect()
    }

    #[tokio::test]
    async fn health_answers_with_where_it_ran_and_records_the_request() {
        let sink = MemorySink::new();
        let (parts, body) = send(app(&sink, None), "GET", "/health").await;
        assert_eq!(parts.status, 200);
        assert_eq!(parts.headers["content-type"], JSON);
        assert_eq!(body, json!({"statusCode": 200, "region": "us-east-2", "azId": "use2-az2", "instanceId": "i-1", "hostId": "i-1"}));
        assert_eq!(parts.headers["x-invocation-id"], "inv-1");
        assert_eq!(parts.headers["x-amzn-trace-id"], "Root=1-6b22b6ae-0ddefaf93c05601537a7e8d1");
        assert!(parts.headers["x-server-side-latency"].to_str().unwrap().parse::<u64>().is_ok());

        let r = &sink.records()[0];
        assert_eq!(r["RequestId"], parts.headers["x-requestid"].to_str().unwrap());
        assert_eq!(r["Operation"], "Health");
        assert_eq!(r["_aws"]["CloudWatchMetrics"][0]["Namespace"], NAMESPACE);
        assert_eq!(r["_aws"]["LogStreamName"], "i-1");
        assert_eq!(
            dims(r),
            json!([
                ["Operation", "Region", "AZ-ID"],
                ["Operation", "Region"],
                ["Region", "InstanceId"],
                ["Region", "HostId"],
                ["Operation", "Region", "InstanceId"],
                ["Operation", "Region", "HostId"]
            ])
        );
        assert_eq!(metric_names(r), ["Success", "Fault", "Error", "Failure", "SuccessLatency"]);
        assert_eq!(r["Environment"], "EC2");
        assert_eq!(r["Host"], "alb.internal");
        assert_eq!(r["X-Forwarded-For"], json!(["192.168.2.15"]));
        assert_eq!(r["TraceId"], "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01");
        assert_eq!(r["InvocationId"], "inv-1");
        assert_eq!(r["HttpStatusCode"], 200);
        assert!(r.get("OneBox").is_none());
    }

    #[tokio::test]
    async fn every_route_names_its_operation() {
        for (path, op) in [("/health", "Health"), ("/home", "Home"), ("/signin", "Signin"), ("/pay", "Pay")] {
            let sink = MemorySink::new();
            send(app(&sink, None), "GET", path).await;
            assert_eq!(sink.records()[0]["Operation"], op, "{path}");
        }
    }

    #[tokio::test]
    async fn an_unmatched_request_is_recorded_without_an_operation() {
        let sink = MemorySink::new();
        let (parts, _) = send(app(&sink, None), "GET", "/no-such-route").await;
        assert_eq!(parts.status, 404);
        let (parts, _) = send(app(&sink, None), "POST", "/health").await;
        assert_eq!(parts.status, 405);
        for r in sink.records() {
            assert!(r.get("Operation").is_none());
            assert_eq!(dims(&r), json!([["Region", "AZ-ID"], ["Region"], ["Region", "InstanceId"], ["Region", "HostId"]]));
            assert_eq!(metric_names(&r), ["Success", "Fault", "Error", "Failure", "ErrorLatency"]);
        }
    }

    #[tokio::test]
    async fn ride_without_a_connection_string_is_the_c_sharp_404_problem() {
        let sink = MemorySink::new();
        let (parts, body) = send(app(&sink, None), "GET", "/ride").await;
        assert_eq!(parts.status, 404);
        assert_eq!(body["type"], "https://tools.ietf.org/html/rfc9110#section-15.5.5");
        assert_eq!(body["title"], "Not Found");
        assert_eq!(body["traceId"], "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01");
        let detail: Value = serde_json::from_str(body["detail"].as_str().unwrap()).unwrap();
        assert_eq!(
            detail.as_object().unwrap().keys().collect::<Vec<_>>(),
            ["statusCode", "problem", "region", "azId", "instanceId", "hostId"]
        );
        assert_eq!(detail["problem"], "Connection string was empty, check secrets manager configuration.");
        assert_eq!(sink.records()[0]["Exception"], "No connection string.");
    }

    #[tokio::test]
    async fn ride_with_an_unreachable_database_is_a_500_with_the_message_only() {
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let database = Database { host: "127.0.0.1".into(), port, username: "u".into(), password: "p".into(), dbname: "d".into() };
        let sink = MemorySink::new();
        let (parts, body) = send(app(&sink, Some(database)), "GET", "/ride").await;
        assert_eq!(parts.status, 500);
        assert_eq!(body["title"], "An error occurred while processing your request.");
        let detail: Value = serde_json::from_str(body["detail"].as_str().unwrap()).unwrap();
        assert_eq!(detail["exception"], format!("Failed to connect to 127.0.0.1:{port}"));
        assert!(!body.to_string().contains("   at "), "no call stack");
        let r = &sink.records()[0];
        assert!(
            r["Exception"].as_str().unwrap().starts_with(&format!("Failed to connect to 127.0.0.1:{port}: ")),
            "the whole chain: {}",
            r["Exception"]
        );
        assert_eq!(r["Fault"], 1.0);
        assert!(r.get("QueryLatency").is_none());
    }

    #[cfg(feature = "fail")]
    #[tokio::test]
    async fn the_failing_build_answers_pay_with_a_500_problem() {
        let sink = MemorySink::new();
        let (parts, body) = send(app(&sink, None), "GET", "/pay").await;
        assert_eq!(parts.status, 500);
        let detail: Value = serde_json::from_str(body["detail"].as_str().unwrap()).unwrap();
        assert_eq!(detail["statusCode"], 500);
        assert_eq!(sink.records()[0]["Fault"], 1.0);
    }

    #[cfg(not(feature = "fail"))]
    #[tokio::test]
    async fn pay_answers_200_in_the_normal_build() {
        let sink = MemorySink::new();
        assert_eq!(send(app(&sink, None), "GET", "/pay").await.0.status, 200);
    }
}
