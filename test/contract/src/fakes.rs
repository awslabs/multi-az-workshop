// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! The services the app talks to, faked inside the pod (they share its network namespace, so the
//! app reaches them on the addresses it uses in AWS):
//!
//! - IMDS on 169.254.169.254:80 (IMDSv2: a PUT for the token, then GETs), every request logged;
//! - the CloudWatch agent's EMF endpoint, TCP 127.0.0.1:25888, one record per line, and its
//!   OTLP/HTTP receiver on 127.0.0.1:4318 (export requests counted);
//! - Secrets Manager's GetSecretValue on 127.0.0.1:4566 (the app's SDK is pointed there by
//!   `AWS_ENDPOINT_URL_SECRETS_MANAGER`);
//! - the control API on 0.0.0.0:9000, published to the laptop: `GET /emf`, `GET /imds`,
//!   `GET /otlp`, `POST /reset`, `PUT /secret` (the SecretString to return; an empty body: ResourceNotFound).

use std::sync::{Arc, Mutex};

use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::{any, get, post, put},
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};

/// The values the fake IMDS answers with: one instance in us-east-2b.
pub const INSTANCE_ID: &str = "i-0c0a7ac7c0a7ac7c0";
pub const REGION: &str = "us-east-2";
pub const AZ: &str = "us-east-2b";
pub const AZ_ID: &str = "use2-az2";
const TOKEN: &str = "contract-imds-token";

#[derive(Default)]
struct Recorded {
    emf: Vec<Value>,
    /// OTLP/HTTP export requests (`POST /v1/traces`) and their body sizes.
    otlp: Vec<usize>,
    imds: Vec<String>,
    secret: Option<String>,
}

type Shared = Arc<Mutex<Recorded>>;

pub fn run() -> anyhow::Result<()> {
    let runtime = tokio::runtime::Runtime::new()?;
    runtime.block_on(serve())
}

async fn serve() -> anyhow::Result<()> {
    let state: Shared = Arc::default();

    let imds = Router::new().fallback(any(imds)).with_state(state.clone());
    let secrets = Router::new().fallback(any(secrets_manager)).with_state(state.clone());
    let control = Router::new()
        .route("/emf", get(|State(s): State<Shared>| async move { Json(s.lock().unwrap().emf.clone()) }))
        .route("/imds", get(|State(s): State<Shared>| async move { Json(s.lock().unwrap().imds.clone()) }))
        .route("/otlp", get(|State(s): State<Shared>| async move { Json(s.lock().unwrap().otlp.clone()) }))
        .route(
            "/reset",
            post(|State(s): State<Shared>| async move {
                let mut r = s.lock().unwrap();
                r.emf.clear();
                r.imds.clear();
                r.otlp.clear();
                StatusCode::NO_CONTENT
            }),
        )
        .route(
            "/secret",
            put(|State(s): State<Shared>, body: String| async move {
                s.lock().unwrap().secret = if body.is_empty() { None } else { Some(body) };
                StatusCode::NO_CONTENT
            }),
        )
        .with_state(state.clone());

    let imds_listener = tokio::net::TcpListener::bind("169.254.169.254:80").await?;
    let secrets_listener = tokio::net::TcpListener::bind("127.0.0.1:4566").await?;
    let control_listener = tokio::net::TcpListener::bind("0.0.0.0:9000").await?;
    let emf_listener = tokio::net::TcpListener::bind("127.0.0.1:25888").await?;
    // The CloudWatch agent's OTLP/HTTP receiver.
    let otlp_state = state.clone();
    let otlp = Router::new().route(
        "/v1/traces",
        post(|body: Bytes| async move {
            otlp_state.lock().unwrap().otlp.push(body.len());
            StatusCode::OK
        }),
    );
    let otlp_listener = tokio::net::TcpListener::bind("127.0.0.1:4318").await?;
    eprintln!("fakes: listening");

    tokio::try_join!(
        async { axum::serve(imds_listener, imds).await.map_err(anyhow::Error::from) },
        async { axum::serve(secrets_listener, secrets).await.map_err(anyhow::Error::from) },
        async { axum::serve(control_listener, control).await.map_err(anyhow::Error::from) },
        async { axum::serve(otlp_listener, otlp).await.map_err(anyhow::Error::from) },
        emf_agent(emf_listener, state),
    )?;
    Ok(())
}

/// The agent's EMF endpoint: newline-delimited JSON over TCP, any number of connections.
async fn emf_agent(listener: tokio::net::TcpListener, state: Shared) -> anyhow::Result<()> {
    loop {
        let (socket, _) = listener.accept().await?;
        let state = state.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(socket).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let record = serde_json::from_str(&line).unwrap_or(Value::String(line));
                state.lock().unwrap().emf.push(record);
            }
        });
    }
}

async fn imds(State(state): State<Shared>, method: Method, uri: Uri, headers: HeaderMap) -> Response {
    let path = uri.path().to_string();
    state.lock().unwrap().imds.push(format!("{method} {path}"));
    if method == Method::PUT && path == "/latest/api/token" {
        // Real IMDS echoes the TTL it granted (the Rust SDK refuses a token without it).
        let ttl = headers.get("x-aws-ec2-metadata-token-ttl-seconds").and_then(|v| v.to_str().ok()).unwrap_or("21600").to_string();
        return ([("x-aws-ec2-metadata-token-ttl-seconds", ttl)], TOKEN).into_response();
    }
    if headers.get("x-aws-ec2-metadata-token").and_then(|v| v.to_str().ok()) != Some(TOKEN) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match path.as_str() {
        "/latest/meta-data/instance-id" => INSTANCE_ID.into_response(),
        "/latest/meta-data/placement/region" => REGION.into_response(),
        "/latest/meta-data/placement/availability-zone" => AZ.into_response(),
        "/latest/meta-data/placement/availability-zone-id" => AZ_ID.into_response(),
        "/latest/dynamic/instance-identity/document" => Json(json!({
            "accountId": "123456789012",
            "architecture": "arm64",
            "availabilityZone": AZ,
            "imageId": "ami-0c0a7ac7c0a7ac7c0",
            "instanceId": INSTANCE_ID,
            "instanceType": "t4g.medium",
            "privateIp": "192.168.1.10",
            "region": REGION,
            "version": "2017-09-30",
        }))
        .into_response(),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn secrets_manager(State(state): State<Shared>, headers: HeaderMap, body: Bytes) -> Response {
    let target = headers.get("x-amz-target").and_then(|v| v.to_str().ok()).unwrap_or_default();
    if target != "secretsmanager.GetSecretValue" {
        return (StatusCode::BAD_REQUEST, format!("unexpected target {target}")).into_response();
    }
    let request: Value = serde_json::from_slice(&body).unwrap_or_default();
    let id = request["SecretId"].as_str().unwrap_or_default().to_string();
    let secret = state.lock().unwrap().secret.clone();
    let json_type = [("content-type", "application/x-amz-json-1.1")];
    match secret {
        Some(secret) => (
            json_type,
            Json(json!({
                "ARN": format!("arn:aws:secretsmanager:{REGION}:123456789012:secret:{id}-AbCdEf"),
                "Name": id,
                "SecretString": secret,
                "VersionId": "00000000-0000-0000-0000-000000000001",
                "VersionStages": ["AWSCURRENT"],
                "CreatedDate": 1.7e9,
            })),
        )
            .into_response(),
        None => (
            StatusCode::BAD_REQUEST,
            json_type,
            Json(json!({
                "__type": "ResourceNotFoundException",
                "message": "Secrets Manager can't find the specified secret.",
            })),
        )
            .into_response(),
    }
}
