// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Where the app runs, resolved once at startup and never again: on a host these values don't
//! change, and IMDS throttles a caller that asks on every request.

use std::time::Duration;

use anyhow::{Context, bail};

/// The platform names the app's records carry (`Environment`), as the C# app wrote them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Ec2,
    Eks,
    /// A laptop or a test (`APP_PLATFORM=local`): no IMDS, every value `localhost`.
    Local,
}

impl Platform {
    pub fn name(self) -> &'static str {
        match self {
            Platform::Ec2 => "EC2",
            Platform::Eks => "EKS",
            Platform::Local => "LOCAL",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Environment {
    pub platform: Platform,
    pub region: String,
    pub az: String,
    pub az_id: String,
    pub instance_id: String,
    /// The instance id on EC2, the pod's name on EKS.
    pub host_id: String,
}

/// What IMDS answers: the four values the app needs.
#[derive(Debug, Clone, PartialEq)]
pub struct InstanceMetadata {
    pub region: String,
    pub az: String,
    pub az_id: String,
    pub instance_id: String,
}

/// IMDS calls: one attempt each (the retry is [`resolve`]'s, which logs every failure).
pub const IMDS_TIMEOUT: Duration = Duration::from_secs(1);
/// Attempts at IMDS before the app gives up and exits.
pub const IMDS_ATTEMPTS: u32 = 5;

/// The platform from the process's variables.
pub fn platform(get: impl Fn(&str) -> Option<String>) -> anyhow::Result<Platform> {
    let set = |k: &str| get(k).is_some_and(|v| !v.trim().is_empty());
    match get("APP_PLATFORM").as_deref().map(str::to_ascii_lowercase).as_deref() {
        Some("local") => return Ok(Platform::Local),
        Some("ec2") => return Ok(Platform::Ec2),
        Some("eks") => return Ok(Platform::Eks),
        Some(other) => bail!("APP_PLATFORM must be local, ec2 or eks, not {other:?}"),
        None => {}
    }
    Ok(if set("KUBERNETES_SERVICE_HOST") && set("HOSTNAME") { Platform::Eks } else { Platform::Ec2 })
}

/// Resolves the environment: IMDS up to [`IMDS_ATTEMPTS`] times with backoff (1, 2, 4, 8 s),
/// every failure logged; the last one is returned as the error, and the caller exits.
pub async fn resolve<F, Fut>(platform: Platform, get: impl Fn(&str) -> Option<String>, mut fetch: F) -> anyhow::Result<Environment>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<InstanceMetadata>>,
{
    if platform == Platform::Local {
        let local = || "localhost".to_string();
        return Ok(Environment { platform, region: local(), az: local(), az_id: local(), instance_id: local(), host_id: local() });
    }
    let mut backoff = Duration::from_secs(1);
    let mut attempt = 1;
    let metadata = loop {
        match fetch().await {
            Ok(m) => break m,
            Err(error) if attempt < IMDS_ATTEMPTS => {
                tracing::warn!(attempt, attempts = IMDS_ATTEMPTS, error = format!("{error:#}"), "IMDS lookup failed, retrying");
                tokio::time::sleep(backoff).await;
                backoff *= 2;
                attempt += 1;
            }
            Err(error) => {
                tracing::error!(attempt, attempts = IMDS_ATTEMPTS, error = format!("{error:#}"), "IMDS lookup failed, giving up");
                return Err(error.context(format!("IMDS failed {IMDS_ATTEMPTS} times")));
            }
        }
    };
    let host_id = match platform {
        Platform::Eks => get("HOSTNAME").filter(|h| !h.trim().is_empty()).context("HOSTNAME is empty on EKS")?,
        _ => metadata.instance_id.clone(),
    };
    Ok(Environment {
        platform,
        region: metadata.region,
        az: metadata.az,
        az_id: metadata.az_id,
        instance_id: metadata.instance_id,
        host_id,
    })
}

/// The four values from IMDS (IMDSv2: the client gets and refreshes the token), each call one
/// attempt with [`IMDS_TIMEOUT`]. `AWS_EC2_METADATA_SERVICE_ENDPOINT` moves the endpoint (tests).
pub async fn fetch_from_imds(client: &aws_config::imds::Client) -> anyhow::Result<InstanceMetadata> {
    let get = |path: &'static str| async move {
        let value: String = client.get(path).await.with_context(|| format!("GET {path}"))?.into();
        let value = value.trim().to_string();
        if value.is_empty() {
            bail!("GET {path}: empty");
        }
        Ok::<_, anyhow::Error>(value)
    };
    Ok(InstanceMetadata {
        region: get("/latest/meta-data/placement/region").await?,
        az: get("/latest/meta-data/placement/availability-zone").await?,
        az_id: get("/latest/meta-data/placement/availability-zone-id").await?,
        instance_id: get("/latest/meta-data/instance-id").await?,
    })
}

pub fn imds_client() -> aws_config::imds::Client {
    aws_config::imds::Client::builder().connect_timeout(IMDS_TIMEOUT).read_timeout(IMDS_TIMEOUT).max_attempts(1).build()
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        sync::{
            Arc,
            atomic::{AtomicU32, Ordering},
        },
    };

    use super::*;

    fn vars(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
        let map: HashMap<String, String> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        move |k| map.get(k).cloned()
    }

    fn metadata() -> InstanceMetadata {
        InstanceMetadata { region: "us-east-2".into(), az: "us-east-2b".into(), az_id: "use2-az2".into(), instance_id: "i-1".into() }
    }

    #[test]
    fn platforms() {
        assert_eq!(platform(vars(&[])).unwrap(), Platform::Ec2);
        assert_eq!(platform(vars(&[("KUBERNETES_SERVICE_HOST", "10.100.0.1"), ("HOSTNAME", "pod-1")])).unwrap(), Platform::Eks);
        assert_eq!(platform(vars(&[("KUBERNETES_SERVICE_HOST", "10.100.0.1")])).unwrap(), Platform::Ec2);
        assert_eq!(platform(vars(&[("APP_PLATFORM", "Local")])).unwrap(), Platform::Local);
        assert!(platform(vars(&[("APP_PLATFORM", "mars")])).is_err());
    }

    #[tokio::test]
    async fn ec2_takes_its_host_id_from_the_instance_id() {
        let env = resolve(Platform::Ec2, vars(&[]), || async { Ok(metadata()) }).await.unwrap();
        assert_eq!(env.host_id, "i-1");
        assert_eq!(env.az_id, "use2-az2");
    }

    #[tokio::test]
    async fn eks_takes_its_host_id_from_the_pod_name() {
        let env = resolve(Platform::Eks, vars(&[("HOSTNAME", "pod-1")]), || async { Ok(metadata()) }).await.unwrap();
        assert_eq!(env.host_id, "pod-1");
        assert_eq!(env.instance_id, "i-1");
    }

    #[tokio::test]
    async fn local_needs_no_imds() {
        let env = resolve(Platform::Local, vars(&[]), || async { panic!("no IMDS call") }).await.unwrap();
        assert_eq!(env.region, "localhost");
    }

    #[tokio::test(start_paused = true)]
    async fn retries_with_backoff_then_gives_up() {
        let calls = Arc::new(AtomicU32::new(0));
        let counted = calls.clone();
        let started = tokio::time::Instant::now();
        let result = resolve(Platform::Ec2, vars(&[]), move || {
            counted.fetch_add(1, Ordering::SeqCst);
            async { Err(anyhow::anyhow!("connection refused")) }
        })
        .await;
        assert!(result.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), IMDS_ATTEMPTS);
        assert_eq!(started.elapsed(), Duration::from_secs(1 + 2 + 4 + 8));
    }

    #[tokio::test(start_paused = true)]
    async fn a_later_attempt_can_succeed() {
        let calls = Arc::new(AtomicU32::new(0));
        let counted = calls.clone();
        let env = resolve(Platform::Ec2, vars(&[]), move || {
            let n = counted.fetch_add(1, Ordering::SeqCst);
            async move { if n < 2 { Err(anyhow::anyhow!("timed out")) } else { Ok(metadata()) } }
        })
        .await
        .unwrap();
        assert_eq!(env.instance_id, "i-1");
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }
}
