// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! The cache worker: every minute, the database secret from Secrets Manager into the cache `/ride`
//! reads, and one `CacheRefresh` EMF record about it (golden `*/healthy.json`'s `startup`).

use std::{
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};

use anyhow::{Context, bail};
use chrono::{DateTime, Utc};
use emf::{DimensionSet, Emf, MetricsLogger, Unit};

use crate::{NAMESPACE, database::Database, environment::Environment};

/// How often the secret is read again.
pub const REFRESH_INTERVAL: Duration = Duration::from_secs(60);

/// The database `/ride` connects to: `None` until a refresh succeeds, and again after one fails.
pub type Cache = Arc<RwLock<Option<Database>>>;

/// Where the secret's id comes from: the file the fleet's instances write, else `DB_SECRET`.
pub const SECRET_ID_FILE: &str = "/etc/secret";

pub fn secret_id(read_file: impl Fn(&str) -> Option<String>, get: impl Fn(&str) -> Option<String>) -> Option<String> {
    read_file(SECRET_ID_FILE).or_else(|| get("DB_SECRET")).map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// Reads the secret: the source the worker refreshes from.
pub trait SecretSource: Send + Sync + 'static {
    fn get(&self, id: &str) -> impl std::future::Future<Output = anyhow::Result<String>> + Send;
}

/// Secrets Manager: explicit timeouts and one retry, so a slow call fails inside the worker's
/// minute instead of hanging it.
pub struct SecretsManager(pub aws_sdk_secretsmanager::Client);

impl SecretsManager {
    pub fn new(sdk: &aws_config::SdkConfig) -> Self {
        let config = aws_sdk_secretsmanager::config::Builder::from(sdk)
            .timeout_config(
                aws_config::timeout::TimeoutConfig::builder()
                    .connect_timeout(Duration::from_secs(1))
                    .operation_attempt_timeout(Duration::from_secs(2))
                    .operation_timeout(Duration::from_secs(5))
                    .build(),
            )
            .retry_config(aws_config::retry::RetryConfig::standard().with_max_attempts(2))
            .build();
        Self(aws_sdk_secretsmanager::Client::from_conf(config))
    }
}

impl SecretSource for SecretsManager {
    async fn get(&self, id: &str) -> anyhow::Result<String> {
        let response = self.0.get_secret_value().secret_id(id).version_stage("AWSCURRENT").send().await.map_err(|e| {
            // The service's own message ("Secrets Manager can't find the specified secret."), as
            // the C# app reported it; the whole chain otherwise.
            let message = e.as_service_error().and_then(|s| s.meta().message().map(str::to_string));
            match message {
                Some(m) => anyhow::anyhow!(m),
                None => anyhow::Error::new(e).context("GetSecretValue failed"),
            }
        })?;
        response.secret_string().map(str::to_string).context("the secret has no SecretString")
    }
}

/// .NET's `DateTime.MinValue` in the worker's format: the last refresh before the first.
const NEVER: &str = "0001-01-01T00:00:00.0000Z";

/// `yyyy-MM-ddTHH:mm:ss.ffffZ`, the C# worker's format (four fractional digits).
pub fn format_time(t: DateTime<Utc>) -> String {
    format!("{}.{:04}Z", t.format("%Y-%m-%dT%H:%M:%S"), t.timestamp_subsec_nanos() / 100_000)
}

pub struct Worker<S> {
    pub emf: Emf,
    pub env: Arc<Environment>,
    pub cache: Cache,
    pub source: S,
    pub secret_id: Option<String>,
    last_refresh: Option<DateTime<Utc>>,
}

/// What a refresh did, which picks its latency metric.
#[derive(Debug, PartialEq)]
enum Outcome {
    Refreshed,
    Failed,
    /// Not yet due: nothing read.
    Skipped,
}

impl<S: SecretSource> Worker<S> {
    pub fn new(emf: Emf, env: Arc<Environment>, cache: Cache, source: S, secret_id: Option<String>) -> Self {
        Self { emf, env, cache, source, secret_id, last_refresh: None }
    }

    /// Refreshes now, then every [`REFRESH_INTERVAL`], until the task is dropped.
    pub async fn run(mut self) {
        loop {
            self.tick(Utc::now()).await;
            tokio::time::sleep(REFRESH_INTERVAL).await;
        }
    }

    /// One iteration: the record, the refresh when it is due, its latencies.
    pub async fn tick(&mut self, now: DateTime<Utc>) {
        let started = Instant::now();
        let mut m = self.emf.logger();
        let _ = m.set_namespace(NAMESPACE);
        m.put_property("HostId", self.env.host_id.as_str());
        m.put_property("Operation", "CacheRefresh");
        let dimensions = [
            vec![("Region", &self.env.region), ("AZ-ID", &self.env.az_id), ("InstanceId", &self.env.instance_id)],
            vec![("Region", &self.env.region), ("AZ-ID", &self.env.az_id)],
            vec![("Region", &self.env.region)],
        ];
        m.set_dimensions(
            dimensions.iter().filter_map(|set| set.iter().try_fold(DimensionSet::new(), |s, (k, v)| s.with(*k, v.as_str())).ok()).collect(),
        );

        let refresh_started = Instant::now();
        let outcome = self.refresh(&mut m, now).await;
        let refresh_ms = refresh_started.elapsed().as_secs_f64() * 1000.0;
        match outcome {
            Outcome::Refreshed => put(&mut m, "SuccessLatency", refresh_ms, Unit::Milliseconds),
            Outcome::Failed => put(&mut m, "FaultLatency", refresh_ms, Unit::Milliseconds),
            Outcome::Skipped => {}
        }
        put(&mut m, "TotalLatency", started.elapsed().as_secs_f64() * 1000.0, Unit::Milliseconds);
        m.flush();
    }

    async fn refresh(&mut self, m: &mut MetricsLogger, now: DateTime<Utc>) -> Outcome {
        m.put_property("Now", format_time(now));
        let next = self.last_refresh.map(|last| last + REFRESH_INTERVAL).unwrap_or(now);
        m.put_property("LastCacheRefresh", self.last_refresh.map(format_time).unwrap_or(NEVER.into()));
        m.put_property("NextCacheUpdateTime", format_time(next));
        if next > now {
            m.put_property("CacheRefresh", false);
            counts(m, 0.0, 1.0);
            return Outcome::Skipped;
        }
        self.last_refresh = Some(now);
        m.put_property("CacheRefresh", true);
        match self.read().await {
            Ok(database) => {
                *self.cache.write().unwrap() = Some(database);
                counts(m, 0.0, 1.0);
                Outcome::Refreshed
            }
            Err(error) => {
                *self.cache.write().unwrap() = None;
                counts(m, 1.0, 0.0);
                tracing::error!(error = format!("{error:#}"), "Failed to retrieve connection string.");
                m.put_property("ErrorMessage", error.to_string());
                Outcome::Failed
            }
        }
    }

    async fn read(&self) -> anyhow::Result<Database> {
        let Some(id) = &self.secret_id else {
            bail!("Was unable to read DB secret id from file or environment variable.");
        };
        Database::from_secret(&self.source.get(id).await?)
    }
}

fn put(m: &mut MetricsLogger, name: &str, value: f64, unit: Unit) {
    let _ = m.put_metric(name, value, unit);
}

/// Fault, Success and Error, in the C# worker's order.
fn counts(m: &mut MetricsLogger, fault: f64, success: f64) {
    put(m, "Fault", fault, Unit::Count);
    put(m, "Success", success, Unit::Count);
    put(m, "Error", 0.0, Unit::Count);
}

#[cfg(test)]
mod tests {
    use emf::{Config, MemorySink};
    use serde_json::json;

    use super::*;
    use crate::environment::Platform;

    struct Fixed(Result<String, String>);
    impl SecretSource for Fixed {
        async fn get(&self, _: &str) -> anyhow::Result<String> {
            self.0.clone().map_err(|e| anyhow::anyhow!(e))
        }
    }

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

    fn worker(sink: &MemorySink, source: Fixed, secret_id: Option<&str>) -> Worker<Fixed> {
        let emf = Emf::with_test_sink(
            Config { log_group_name: Some("/multi-az-workshop/frontend".into()), ..Default::default() },
            Arc::new(sink.clone()),
        )
        .unwrap();
        Worker::new(emf, env(), Cache::default(), source, secret_id.map(str::to_string))
    }

    const SECRET: &str = r#"{"host":"db","port":5432,"username":"u","password":"p","dbname":"d"}"#;

    #[test]
    fn times_have_four_fractional_digits() {
        let t = DateTime::parse_from_rfc3339("2026-12-16T16:05:50.214612Z").unwrap().with_timezone(&Utc);
        assert_eq!(format_time(t), "2026-12-16T16:05:50.2146Z");
    }

    #[tokio::test]
    async fn the_first_refresh_reads_the_secret_into_the_cache() {
        let sink = MemorySink::new();
        let mut w = worker(&sink, Fixed(Ok(SECRET.into())), Some("db-secret"));
        let now = Utc::now();
        w.tick(now).await;
        assert_eq!(w.cache.read().unwrap().as_ref().unwrap().host, "db");
        let r = &sink.records()[0];
        let names: Vec<&str> =
            r["_aws"]["CloudWatchMetrics"][0]["Metrics"].as_array().unwrap().iter().map(|m| m["Name"].as_str().unwrap()).collect();
        assert_eq!(names, ["Fault", "Success", "Error", "SuccessLatency", "TotalLatency"]);
        assert_eq!(
            r["_aws"]["CloudWatchMetrics"][0]["Dimensions"],
            json!([["Region", "AZ-ID", "InstanceId"], ["Region", "AZ-ID"], ["Region"]])
        );
        assert_eq!(r["_aws"]["CloudWatchMetrics"][0]["Namespace"], "multi-az-workshop/frontend");
        assert_eq!(r["Operation"], "CacheRefresh");
        assert_eq!(r["LastCacheRefresh"], NEVER);
        assert_eq!(r["NextCacheUpdateTime"], format_time(now));
        assert_eq!(r["CacheRefresh"], true);
        assert_eq!(r["Success"], 1.0);
    }

    #[tokio::test]
    async fn no_secret_id_is_a_fault_with_the_c_sharp_message() {
        let sink = MemorySink::new();
        let mut w = worker(&sink, Fixed(Ok(SECRET.into())), None);
        w.tick(Utc::now()).await;
        let r = &sink.records()[0];
        assert_eq!(r["Fault"], 1.0);
        assert_eq!(r["ErrorMessage"], "Was unable to read DB secret id from file or environment variable.");
        assert!(r.get("FaultLatency").is_some());
        assert!(w.cache.read().unwrap().is_none());
    }

    #[tokio::test]
    async fn a_failed_read_empties_the_cache() {
        let sink = MemorySink::new();
        let mut w = worker(&sink, Fixed(Ok(SECRET.into())), Some("db-secret"));
        let first = Utc::now();
        w.tick(first).await;
        w.source = Fixed(Err("Secrets Manager can't find the specified secret.".into()));
        w.tick(first + REFRESH_INTERVAL).await;
        assert!(w.cache.read().unwrap().is_none());
        assert_eq!(sink.records()[1]["ErrorMessage"], "Secrets Manager can't find the specified secret.");
        assert_eq!(sink.records()[1]["LastCacheRefresh"], format_time(first));
    }

    #[tokio::test]
    async fn an_early_tick_skips_the_refresh() {
        let sink = MemorySink::new();
        let mut w = worker(&sink, Fixed(Ok(SECRET.into())), Some("db-secret"));
        let first = Utc::now();
        w.tick(first).await;
        w.tick(first + Duration::from_secs(1)).await;
        let r = &sink.records()[1];
        assert_eq!(r["CacheRefresh"], false);
        assert!(r.get("SuccessLatency").is_none() && r.get("FaultLatency").is_none());
        assert!(r.get("TotalLatency").is_some());
    }

    #[test]
    fn the_secret_id_file_wins_over_the_variable() {
        let file = |_: &str| Some(" from-file \n".to_string());
        let var = |_: &str| Some("from-var".to_string());
        assert_eq!(secret_id(file, var).as_deref(), Some("from-file"));
        assert_eq!(secret_id(|_| None, var).as_deref(), Some("from-var"));
        assert_eq!(secret_id(|_| None, |_| Some(" ".into())), None);
    }
}
