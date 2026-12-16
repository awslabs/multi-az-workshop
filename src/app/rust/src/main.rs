// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! The Wild Rydes front end: `/health`, `/home`, `/signin`, `/pay` and `/ride` on port 5000, one
//! EMF record per request and per cache refresh, every log line as EMF, a trace per request.
//!
//! Startup, in order: logging (EMF, so a failure below is logged), the environment (IMDS once, or
//! exit), the database's certificate authorities (or exit), the cache worker, tracing, the server. On SIGTERM or Ctrl-C: the server drains, then the
//! traces and the EMF records still queued are sent (within deadlines) and the process exits.

mod cache;
mod database;
mod environment;
mod routes;
mod telemetry;

use std::{net::SocketAddr, process::ExitCode, sync::Arc, time::Duration};

use emf::{Config, Emf, EnvironmentKind};
use tracing_subscriber::prelude::*;

/// The namespace, log group and service the records belong to (the C# app's constants).
pub const NAMESPACE: &str = "multi-az-workshop/frontend";
pub const LOG_GROUP: &str = "/multi-az-workshop/frontend";
pub const SERVICE: &str = "multi-az-workshop";
pub const SERVICE_TYPE: &str = "WebApi";
pub const PORT: u16 = 5000;

/// How long the EMF records and the traces still queued at exit may take.
const EMF_SHUTDOWN: Duration = Duration::from_secs(3);
const TRACE_SHUTDOWN: Duration = Duration::from_secs(3);

fn env_var(key: &str) -> Option<String> {
    std::env::var(key).ok()
}

fn emf(platform: environment::Platform) -> Result<Emf, emf::Error> {
    let mut config = Config::from_env()?;
    config.log_group_name.get_or_insert(LOG_GROUP.into());
    config.service_name.get_or_insert(SERVICE.into());
    config.service_type.get_or_insert(SERVICE_TYPE.into());
    config.namespace.get_or_insert(NAMESPACE.into());
    if platform == environment::Platform::Local {
        config.environment.get_or_insert(EnvironmentKind::Local);
    }
    Emf::new(config, env_var)
}

#[tokio::main]
async fn main() -> ExitCode {
    let platform = match environment::platform(env_var) {
        Ok(p) => p,
        Err(error) => {
            eprintln!("{{\"Level\":\"ERROR\",\"Message\":{:?}}}", error.to_string());
            return ExitCode::FAILURE;
        }
    };
    let emf = match emf(platform) {
        Ok(emf) => emf,
        Err(error) => {
            // Before EMF exists: stderr, still JSON.
            eprintln!("{{\"Level\":\"ERROR\",\"Message\":{:?}}}", format!("EMF configuration: {error}"));
            return ExitCode::FAILURE;
        }
    };
    let logs = emf_tracing::EmfLayer::new(emf.clone()).with_namespace(NAMESPACE).with_property("Environment", platform.name());
    let log_properties = logs.properties();
    // The app's own events from INFO, its dependencies' from WARN.
    let levels = tracing_subscriber::filter::Targets::new()
        .with_default(tracing::Level::WARN)
        .with_target(env!("CARGO_CRATE_NAME"), tracing::Level::INFO);
    tracing_subscriber::registry().with(logs.with_filter(levels)).init();

    let code = run(platform, &emf, &log_properties).await;
    emf.shutdown(EMF_SHUTDOWN);
    code
}

async fn run(platform: environment::Platform, emf: &Emf, log_properties: &emf_tracing::Properties) -> ExitCode {
    let imds = environment::imds_client();
    let env = match environment::resolve(platform, env_var, || environment::fetch_from_imds(&imds)).await {
        Ok(env) => Arc::new(env),
        Err(error) => {
            tracing::error!(error = format!("{error:#}"), "Can't resolve the environment: exiting");
            return ExitCode::FAILURE;
        }
    };
    for (name, value) in [("HostId", &env.host_id), ("InstanceId", &env.instance_id), ("Region", &env.region), ("AZ-ID", &env.az_id)] {
        log_properties.set(name, value.as_str());
    }

    let bundle = env_var("DB_CA_BUNDLE").unwrap_or(database::DEFAULT_CA_BUNDLE.into());
    let tls = match std::fs::read(&bundle).map_err(anyhow::Error::from).and_then(|pem| database::tls_config(&pem)) {
        Ok(tls) => tls,
        Err(error) => {
            tracing::error!(bundle, error = format!("{error:#}"), "Can't load the database's certificate authorities: exiting");
            return ExitCode::FAILURE;
        }
    };

    let mut sdk = aws_config::defaults(aws_config::BehaviorVersion::latest());
    if platform != environment::Platform::Local {
        sdk = sdk.region(aws_config::Region::new(env.region.clone()));
    }
    let sdk = sdk.load().await;

    let cache = cache::Cache::default();
    let secret_id = cache::secret_id(|path| std::fs::read_to_string(path).ok(), env_var);
    let worker =
        tokio::spawn(cache::Worker::new(emf.clone(), env.clone(), cache.clone(), cache::SecretsManager::new(&sdk), secret_id).run());

    let tracer = match telemetry::provider(&env) {
        Ok(p) => p,
        Err(error) => {
            tracing::error!(error = format!("{error:#}"), "Can't set up tracing: exiting");
            return ExitCode::FAILURE;
        }
    };
    let app = routes::router(routes::AppState { env: env.clone(), cache, tls }, emf.clone())
        .layer(telemetry::TraceLayer::new(&tracer, env.clone()));

    let address = SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, PORT));
    let listener = match tokio::net::TcpListener::bind(address).await {
        Ok(l) => l,
        Err(error) => {
            tracing::error!(%address, error = format!("{error:#}"), "Can't listen: exiting");
            return ExitCode::FAILURE;
        }
    };
    tracing::info!(%address, platform = env.platform.name(), "Now listening");
    let served = axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).with_graceful_shutdown(stop_signal()).await;
    worker.abort();

    // The exporter blocks: off the async threads, with a deadline.
    let flushed = tokio::task::spawn_blocking(move || tracer.shutdown_with_timeout(TRACE_SHUTDOWN)).await;
    if let Ok(Err(error)) = flushed {
        tracing::warn!(error = %error, "Traces not all sent at exit");
    }
    match served {
        Ok(()) => {
            tracing::info!("Stopped");
            ExitCode::SUCCESS
        }
        Err(error) => {
            tracing::error!(error = format!("{error:#}"), "The server failed");
            ExitCode::FAILURE
        }
    }
}

async fn stop_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        () = ctrl_c => {},
        () = term => {},
    }
}
