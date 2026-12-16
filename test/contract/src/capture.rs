// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Builds the app image as the deploy does, runs it in a podman pod next to the fakes and a real
//! Postgres, drives each scenario and writes one golden file per scenario.
//!
//! The pod's loopback also holds 169.254.169.254 (added by a NET_ADMIN container), so the app's
//! IMDS calls reach the fake. The app container gets the environment it gets in AWS: on EC2 the
//! variables `docker-compose.yml` passes, on EKS those the pod spec passes plus what Kubernetes
//! sets (`KUBERNETES_SERVICE_HOST`, `HOSTNAME`). Only the endpoints differ: the EMF agent and
//! Secrets Manager are the fakes on the pod's localhost.

use std::{
    path::{Path, PathBuf},
    process::Command,
    thread::sleep,
    time::{Duration, Instant},
};

use anyhow::{Context, bail};
use serde_json::{Map, Value, json};

use crate::{fakes, normalize};

const POD: &str = "maz-contract";
const APP: &str = "maz-contract-app";
const APP_PORT: u16 = 5055;
const CONTROL_PORT: u16 = 9055;
const ALPINE: &str = "public.ecr.aws/docker/library/alpine:3.25.0";
const POSTGRES: &str = "public.ecr.aws/docker/library/postgres:17-alpine";
const RUST: &str = "public.ecr.aws/docker/library/rust:1-alpine";
const DB_PASSWORD: &str = "contract";
const SECRET_ID: &str = "contract-db-secret";
const EKS_POD_NAME: &str = "multi-az-workshop-app-5f7d8c9b6-x7k2p";
/// Where the test certificates are (written by `tls_files`, mounted read-only into the pod).
const TLS_DIR: &str = "target/contract-tls";
const TRUSTED_CA: &str = "/contract-tls/ca.crt";
const UNTRUSTED_CA: &str = "/contract-tls/other-ca.crt";

/// The headers the canary sends with every request (as the real records show them), plus the
/// load balancer's.
const CANARY_HEADERS: &[(&str, &str)] = &[
    (
        "X-Amzn-Trace-Id",
        "Self=1-6b22b6e8-6717814075f2e0080e1b71bf;Root=1-6b22b6ae-0ddefaf93c05601537a7e8d1;Parent=187baca60817b059;Sampled=1",
    ),
    ("X-Invocation-Id", "1d855246-8eec-48b8-a2f5-977d570dc189"),
    ("X-Lambda-RequestId", "83dc53af-a47d-48f3-8083-6f8cbfa437db"),
    ("X-Forwarded-For", "192.168.2.15"),
];

/// Which implementation of the app to run.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum App {
    /// The C# app (`src/app/*.csproj`), the golden files' source.
    Dotnet,
    /// The Rust app (`src/app/rust`), checked against the golden files.
    Rust,
}

impl App {
    fn tag(self, image: &str) -> String {
        match self {
            App::Dotnet => format!("localhost/{APP}:{image}"),
            App::Rust => format!("localhost/{APP}:rust-{image}"),
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Platform {
    Ec2,
    Eks,
}

impl Platform {
    pub fn name(self) -> &'static str {
        match self {
            Platform::Ec2 => "ec2",
            Platform::Eks => "eks",
        }
    }

    /// The environment the platform gives the app container, with the fakes' endpoints.
    fn env(self, secret_id: Option<&str>) -> Vec<(String, String)> {
        let mut env: Vec<(String, String)> = vec![
            ("AWS_ACCESS_KEY_ID".into(), "contract".into()),
            ("AWS_SECRET_ACCESS_KEY".into(), "contract".into()),
            ("AWS_ENDPOINT_URL_SECRETS_MANAGER".into(), "http://127.0.0.1:4566".into()),
        ];
        if let Some(id) = secret_id {
            env.push(("DB_SECRET".into(), id.into()));
        }
        match self {
            // docker-compose.yml: the agent's endpoint and the stream named for the instance.
            Platform::Ec2 => {
                env.push(("AWS_EMF_AGENT_ENDPOINT".into(), "tcp://127.0.0.1:25888".into()));
                env.push(("AWS_EMF_LOG_STREAM_NAME".into(), fakes::INSTANCE_ID.into()));
            }
            // eks-application.ts passes only DB_SECRET; Kubernetes adds these.
            Platform::Eks => {
                env.push(("KUBERNETES_SERVICE_HOST".into(), "10.100.0.1".into()));
                env.push(("HOSTNAME".into(), EKS_POD_NAME.into()));
            }
        }
        env
    }
}

/// What the fake Secrets Manager returns for the database secret.
enum Secret {
    /// The real secret's shape (RDS's generated secret), pointing at the pod's Postgres.
    Database { port: u16 },
    /// GetSecretValue answers ResourceNotFoundException.
    NotFound,
}

impl Secret {
    fn body(&self) -> String {
        match self {
            Secret::Database { port } => json!({
                "dbClusterIdentifier": "contract",
                "engine": "postgres",
                "host": "127.0.0.1",
                "port": port,
                "username": "postgres",
                "password": DB_PASSWORD,
                "dbname": "postgres",
            })
            .to_string(),
            Secret::NotFound => String::new(),
        }
    }
}

struct Request {
    method: &'static str,
    path: &'static str,
    canary_headers: bool,
}

const fn get(path: &'static str) -> Request {
    Request { method: "GET", path, canary_headers: true }
}

struct Scenario {
    name: &'static str,
    image: &'static str,
    /// The certificate authority the app is told to trust for the database (`DB_CA_BUNDLE`).
    ca: &'static str,
    /// Only for the Rust app (the C# app trusted any certificate): no golden file.
    rust_only: bool,
    secret: Secret,
    secret_id: Option<&'static str>,
    requests: Vec<Request>,
}

fn scenarios(platform: Platform) -> Vec<Scenario> {
    let mut list = vec![
        Scenario {
            name: "healthy",
            image: "normal",
            ca: TRUSTED_CA,
            rust_only: false,
            secret: Secret::Database { port: 5432 },
            secret_id: Some(SECRET_ID),
            requests: vec![
                get("/health"),
                get("/home"),
                get("/signin"),
                get("/pay"),
                get("/ride"),
                Request { method: "GET", path: "/health", canary_headers: false },
                get("/no-such-route"),
                Request { method: "POST", path: "/health", canary_headers: true },
            ],
        },
        Scenario {
            name: "database-unreachable",
            image: "normal",
            ca: TRUSTED_CA,
            rust_only: false,
            secret: Secret::Database { port: 5439 },
            secret_id: Some(SECRET_ID),
            requests: vec![get("/ride")],
        },
        Scenario {
            name: "database-id-unset",
            image: "normal",
            ca: TRUSTED_CA,
            rust_only: false,
            secret: Secret::Database { port: 5432 },
            secret_id: None,
            requests: vec![get("/ride")],
        },
        Scenario {
            name: "database-id-unknown",
            image: "normal",
            ca: TRUSTED_CA,
            rust_only: false,
            secret: Secret::NotFound,
            secret_id: Some(SECRET_ID),
            requests: vec![get("/ride")],
        },
    ];
    // The database's certificate from an authority the app doesn't trust: refused.
    list.push(Scenario {
        name: "database-certificate-untrusted",
        image: "normal",
        ca: UNTRUSTED_CA,
        rust_only: true,
        secret: Secret::Database { port: 5432 },
        secret_id: Some(SECRET_ID),
        requests: vec![get("/ride")],
    });
    // Lab 7's failing deployment runs on the fleet only.
    if platform == Platform::Ec2 {
        list.push(Scenario {
            name: "failing-build",
            image: "fail",
            ca: TRUSTED_CA,
            rust_only: false,
            secret: Secret::Database { port: 5432 },
            secret_id: Some(SECRET_ID),
            requests: vec![get("/pay"), get("/home")],
        });
    }
    list
}

/// Every scenario's result, by platform and scenario name.
pub fn run(app: App) -> anyhow::Result<Vec<(Platform, &'static str, Value)>> {
    let fakes_binary = build_fakes()?;
    match app {
        App::Dotnet => build_app_images()?,
        App::Rust => build_rust_images()?,
    }
    let result = start_pod(&fakes_binary).and_then(|_| {
        let mut results = Vec::new();
        for platform in [Platform::Ec2, Platform::Eks] {
            for scenario in scenarios(platform).into_iter().filter(|s| app == App::Rust || !s.rust_only) {
                results.push((platform, scenario.name, run_scenario(app, platform, &scenario)?));
            }
        }
        Ok(results)
    });
    let _ = podman(&["pod", "rm", "--force", POD]);
    result
}

/// Records the C# app's golden files under `out`.
pub fn capture(out: &Path) -> anyhow::Result<()> {
    for (platform, name, golden) in run(App::Dotnet)? {
        let file = out.join(platform.name()).join(format!("{name}.json"));
        std::fs::create_dir_all(file.parent().unwrap())?;
        std::fs::write(&file, serde_json::to_string_pretty(&golden)? + "\n")?;
        eprintln!("capture: wrote {}", file.display());
    }
    Ok(())
}

/// The fakes, built for the pod's Linux (musl, static) in a Rust container.
fn build_fakes() -> anyhow::Result<PathBuf> {
    let root = std::env::current_dir()?;
    podman(&[
        "run",
        "--rm",
        "-v",
        &format!("{}:/src", root.display()),
        "-v",
        "maz-contract-cargo:/usr/local/cargo/registry",
        "-w",
        "/src",
        RUST,
        "sh",
        "-c",
        "apk add --no-cache musl-dev >/dev/null && cargo build --release -p contract --target-dir /src/target/linux",
    ])?;
    Ok(root.join("target/linux/release/contract"))
}

/// The app's image, normal and failing, built as `src/cdk/build-assets.ts` builds it.
fn build_app_images() -> anyhow::Result<()> {
    let versions: Value = serde_json::from_str(&std::fs::read_to_string("build/versions.json")?)?;
    let alpine = &versions["ALPINE"];
    let base = format!("{}:{}", alpine["image"].as_str().context("ALPINE.image")?, alpine["version"].as_str().context("ALPINE.version")?);
    podman(&["pull", "--platform", "linux/arm64", &base])?;
    for (tag, fail) in [("normal", false), ("fail", true)] {
        let publish = PathBuf::from("target/contract-publish").join(tag);
        let _ = std::fs::remove_dir_all(&publish);
        let output = publish.join("src");
        let mut args = vec![
            "publish",
            "src/app/multi-az-workshop-application.csproj",
            "--configuration",
            "Release",
            "--runtime",
            "linux-musl-arm64",
            "--self-contained",
            "--output",
            output.to_str().unwrap(),
            "-p:PublishReadyToRun=true",
        ];
        if fail {
            args.push("-p:DefineConstants=FAIL");
        }
        run_command(Command::new("dotnet").args(&args))?;
        podman(&[
            "build",
            "--platform",
            "linux/arm64",
            "--tag",
            &format!("localhost/{APP}:{tag}"),
            "--build-arg",
            &format!("BASE={base}"),
            "--build-arg",
            "SRC=src",
            "--file",
            "build/dockerfile",
            publish.to_str().unwrap(),
        ])?;
    }
    Ok(())
}

/// The Rust app's image, normal and failing, from `src/app/rust/Dockerfile` (as the deploy builds it).
fn build_rust_images() -> anyhow::Result<()> {
    let versions: Value = serde_json::from_str(&std::fs::read_to_string("build/versions.json")?)?;
    let image = |name: &str| -> anyhow::Result<String> {
        let e = &versions[name];
        Ok(format!("{}:{}", e["image"].as_str().context("image")?, e["version"].as_str().context("version")?))
    };
    let (builder, base) = (image("RUST_BUILDER")?, image("ALPINE")?);
    for (tag, features) in [("normal", ""), ("fail", "fail")] {
        podman(&[
            "build",
            "--platform",
            "linux/arm64",
            "--tag",
            &App::Rust.tag(tag),
            "--build-arg",
            &format!("BUILDER={builder}"),
            "--build-arg",
            &format!("BASE={base}"),
            "--build-arg",
            &format!("FEATURES={features}"),
            "--file",
            "src/app/rust/Dockerfile",
            ".",
        ])?;
    }
    Ok(())
}

/// A certificate authority and the database's certificate (for 127.0.0.1, the secret's host)
/// signed by it, and a second authority that signed nothing.
fn tls_files() -> anyhow::Result<PathBuf> {
    use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair, SanType};
    let dir = PathBuf::from(TLS_DIR);
    std::fs::create_dir_all(&dir)?;
    let authority = |name: &str| -> anyhow::Result<(CertificateParams, KeyPair, String)> {
        let mut params = CertificateParams::new(Vec::<String>::new())?;
        params.distinguished_name.push(rcgen::DnType::CommonName, name);
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let key = KeyPair::generate()?;
        let pem = params.self_signed(&key)?.pem();
        Ok((params, key, pem))
    };
    let (ca_params, ca_key, ca_pem) = authority("contract database CA")?;
    let (_, _, other_pem) = authority("contract untrusted CA")?;
    let mut server = CertificateParams::new(Vec::<String>::new())?;
    server.subject_alt_names = vec![SanType::IpAddress("127.0.0.1".parse()?)];
    let server_key = KeyPair::generate()?;
    let server_cert = server.signed_by(&server_key, &Issuer::new(ca_params, ca_key))?;
    std::fs::write(dir.join("ca.crt"), ca_pem)?;
    std::fs::write(dir.join("other-ca.crt"), other_pem)?;
    std::fs::write(dir.join("server.crt"), server_cert.pem())?;
    std::fs::write(dir.join("server.key"), server_key.serialize_pem())?;
    Ok(dir.canonicalize()?)
}

fn start_pod(fakes_binary: &Path) -> anyhow::Result<()> {
    let tls = tls_files()?;
    let _ = podman(&["pod", "rm", "--force", POD]);
    podman(&[
        "pod",
        "create",
        "--name",
        POD,
        "-p",
        &format!("127.0.0.1:{APP_PORT}:5000"),
        "-p",
        &format!("127.0.0.1:{CONTROL_PORT}:9000"),
    ])?;
    podman(&["run", "--rm", "--pod", POD, "--cap-add", "NET_ADMIN", ALPINE, "ip", "addr", "add", "169.254.169.254/32", "dev", "lo"])?;
    // Postgres with TLS (as Aurora offers it): its key must belong to the postgres user.
    podman(&[
        "run",
        "-d",
        "--pod",
        POD,
        "--name",
        "maz-contract-db",
        "-e",
        &format!("POSTGRES_PASSWORD={DB_PASSWORD}"),
        "-v",
        &format!("{}:/contract-tls:ro", tls.display()),
        "--entrypoint",
        "sh",
        POSTGRES,
        "-c",
        "install -o postgres -g postgres -m 600 /contract-tls/server.key /var/lib/postgresql/server.key \
         && install -o postgres -g postgres -m 644 /contract-tls/server.crt /var/lib/postgresql/server.crt \
         && exec docker-entrypoint.sh postgres -c ssl=on -c ssl_cert_file=/var/lib/postgresql/server.crt -c ssl_key_file=/var/lib/postgresql/server.key",
    ])?;
    let binary = fakes_binary.canonicalize()?;
    podman(&[
        "run",
        "-d",
        "--pod",
        POD,
        "--name",
        "maz-contract-fakes",
        "-v",
        &format!("{}:/contract:ro", binary.display()),
        ALPINE,
        "/contract",
        "fakes",
    ])?;
    wait_for("Postgres", Duration::from_secs(60), || {
        Ok(podman(&["exec", "maz-contract-db", "pg_isready", "-U", "postgres", "-h", "127.0.0.1"]).is_ok())
    })?;
    wait_for("the fakes", Duration::from_secs(30), || Ok(control("GET", "/emf", None).is_ok()))
}

fn run_scenario(app: App, platform: Platform, scenario: &Scenario) -> anyhow::Result<Value> {
    eprintln!("capture: {} / {}", platform.name(), scenario.name);
    control("PUT", "/secret", Some(scenario.secret.body()))?;
    control("POST", "/reset", None)?;

    let mut args: Vec<String> = ["run", "-d", "--pod", POD, "--name", APP].map(String::from).to_vec();
    for (key, value) in platform.env(scenario.secret_id) {
        args.push("-e".into());
        args.push(format!("{key}={value}"));
    }
    args.extend(["-e".into(), format!("DB_CA_BUNDLE={}", scenario.ca)]);
    args.extend(["-v".into(), format!("{}:/contract-tls:ro", PathBuf::from(TLS_DIR).canonicalize()?.display())]);
    args.push(app.tag(scenario.image));
    let _ = podman(&["rm", "--force", APP]);
    podman(&args.iter().map(String::as_str).collect::<Vec<_>>())?;

    let started = Instant::now();
    let result = (|| {
        // Ready: Kestrel is listening and the cache worker has made its first refresh.
        // The C# app logs to the console, the Rust app as EMF.
        wait_for("the app", Duration::from_secs(90), || {
            Ok(podman_output(&["logs", APP])?.contains("Now listening on")
                || emf_records()?.iter().any(|r| r["Message"] == "Now listening"))
        })?;
        wait_for("the first cache refresh", Duration::from_secs(30), || Ok(!cache_refreshes()?.is_empty()))?;
        let startup_seconds = started.elapsed().as_secs_f64();
        let startup_imds = control("GET", "/imds", None)?;
        let startup = cache_refreshes()?;
        control("POST", "/reset", None)?;

        let mut exchanges = Vec::new();
        for request in &scenario.requests {
            exchanges.push(exchange(request)?);
        }
        // The EMF sink sends from a background task: give it a moment.
        sleep(Duration::from_secs(2));
        let emf: Vec<Value> = serde_json::from_value(control("GET", "/emf", None)?)?;
        let request_imds = control("GET", "/imds", None)?;

        let exchanges = exchanges
            .into_iter()
            .map(|(request, response, request_id)| {
                let records: Vec<Value> = emf
                    .iter()
                    .filter(|r| request_id.is_some() && r["RequestId"].as_str() == request_id.as_deref())
                    .map(normalize::emf_record)
                    .collect();
                json!({"request": request, "response": response, "emf": records})
            })
            .collect::<Vec<_>>();
        let unmatched: Vec<Value> =
            emf.iter().filter(|r| r["RequestId"].is_null() && r["Operation"] != "CacheRefresh").map(normalize::emf_record).collect();

        // Stop it as the platform does (SIGTERM, then a grace period): the shutdown sends the
        // records and spans still queued.
        podman(&["stop", "--time", "15", APP])?;
        let after_stop: Vec<Value> = emf_records()?;
        let records_after_requests = after_stop.len();
        let otlp_exports = control("GET", "/otlp", None)?.as_array().map(Vec::len).unwrap_or(0);
        eprintln!(
            "capture:   ready after {startup_seconds:.1} s; {otlp_exports} OTLP exports, {records_after_requests} EMF records by exit"
        );
        Ok(json!({
            "platform": platform.name(),
            "scenario": scenario.name,
            "image": scenario.image,
            "startup": {
                "cacheRefresh": startup.iter().map(normalize::emf_record).collect::<Vec<_>>(),
                "imdsCalls": startup_imds,
            },
            "exchanges": exchanges,
            "imdsCallsDuringRequests": request_imds,
            "otlpExports": otlp_exports,
            "otherEmfRecords": unmatched,
        }))
    })();
    let _ = podman(&["rm", "--force", APP]);
    result
}

fn emf_records() -> anyhow::Result<Vec<Value>> {
    Ok(serde_json::from_value(control("GET", "/emf", None)?)?)
}

fn cache_refreshes() -> anyhow::Result<Vec<Value>> {
    Ok(emf_records()?.into_iter().filter(|r| r["Operation"] == "CacheRefresh").collect())
}

/// One request: its description, its normalized response and the response's `X-RequestId`
/// (which names the request's EMF record).
fn exchange(request: &Request) -> anyhow::Result<(Value, Value, Option<String>)> {
    let agent: ureq::Agent =
        ureq::Agent::config_builder().http_status_as_error(false).timeout_global(Some(Duration::from_secs(15))).build().into();
    let url = format!("http://127.0.0.1:{APP_PORT}{}", request.path);
    let headers: &[(&str, &str)] = if request.canary_headers { CANARY_HEADERS } else { &[] };
    let mut response = match request.method {
        "GET" => {
            let mut r = agent.get(&url);
            for (k, v) in headers {
                r = r.header(*k, *v);
            }
            r.call()?
        }
        "POST" => {
            let mut r = agent.post(&url);
            for (k, v) in headers {
                r = r.header(*k, *v);
            }
            r.send_empty()?
        }
        other => bail!("unsupported method {other}"),
    };
    let status = response.status().as_u16();
    let mut response_headers = Map::new();
    let mut names: Vec<String> = response.headers().keys().map(|k| k.as_str().to_string()).collect();
    names.sort();
    names.dedup();
    let mut request_id = None;
    for name in names {
        let values: Vec<&str> = response.headers().get_all(&name).iter().filter_map(|v| v.to_str().ok()).collect();
        if name == "x-requestid" {
            request_id = values.first().map(|v| v.to_string());
        }
        let normalized: Vec<Value> = values.iter().map(|v| normalize::header(&name, v)).collect();
        response_headers.insert(name, if normalized.len() == 1 { normalized[0].clone() } else { Value::Array(normalized) });
    }
    let text = response.body_mut().read_to_string()?;
    let body = match serde_json::from_str::<Value>(&text) {
        Ok(json) => normalize::body(&json),
        Err(_) => Value::String(text),
    };
    Ok((
        json!({
            "method": request.method,
            "path": request.path,
            "headers": headers.iter().map(|(k, v)| ((*k).to_string(), Value::String((*v).to_string()))).collect::<Map<_, _>>(),
        }),
        json!({"status": status, "headers": response_headers, "body": body}),
        request_id,
    ))
}

fn control(method: &str, path: &str, body: Option<String>) -> anyhow::Result<Value> {
    let agent: ureq::Agent = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(5))).build().into();
    let url = format!("http://127.0.0.1:{CONTROL_PORT}{path}");
    let mut response = match method {
        "GET" => agent.get(&url).call()?,
        "POST" => agent.post(&url).send_empty()?,
        "PUT" => agent.put(&url).send(body.unwrap_or_default())?,
        other => bail!("unsupported method {other}"),
    };
    let text = response.body_mut().read_to_string()?;
    Ok(if text.is_empty() { Value::Null } else { serde_json::from_str(&text)? })
}

fn wait_for(what: &str, limit: Duration, mut ready: impl FnMut() -> anyhow::Result<bool>) -> anyhow::Result<()> {
    let started = Instant::now();
    while started.elapsed() < limit {
        if ready().unwrap_or(false) {
            return Ok(());
        }
        sleep(Duration::from_millis(500));
    }
    if let Ok(logs) = podman_output(&["logs", APP]) {
        eprintln!("capture: the app's log:\n{logs}");
    }
    if let Ok(records) = emf_records() {
        for r in records.iter().filter(|r| !r["Level"].is_null()).rev().take(20).collect::<Vec<_>>().into_iter().rev() {
            let mut r = r.clone();
            r.as_object_mut().map(|m| m.remove("_aws"));
            eprintln!("capture: the app logged: {r}");
        }
    }
    bail!("{what} wasn't ready after {} s", limit.as_secs())
}

fn podman(args: &[&str]) -> anyhow::Result<()> {
    run_command(Command::new("podman").args(args))
}

/// stdout and stderr together (the app logs to both).
fn podman_output(args: &[&str]) -> anyhow::Result<String> {
    let output = Command::new("podman").args(args).output()?;
    Ok(String::from_utf8_lossy(&output.stdout).into_owned() + &String::from_utf8_lossy(&output.stderr))
}

fn run_command(command: &mut Command) -> anyhow::Result<()> {
    let output = command.output().with_context(|| format!("running {command:?}"))?;
    if !output.status.success() {
        bail!("{command:?} failed ({}): {}", output.status, String::from_utf8_lossy(&output.stderr));
    }
    Ok(())
}
