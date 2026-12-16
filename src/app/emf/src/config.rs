// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

use crate::Error;

/// Which environment records are sent from (`AWS_EMF_ENVIRONMENT`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvironmentKind {
    /// stdout; Lambda's log capture turns each line into a log event.
    Lambda,
    /// The CloudWatch agent's EMF listener (`AWS_EMF_AGENT_ENDPOINT`).
    Agent,
    /// stdout, for running on a laptop.
    Local,
}

/// The official libraries' configuration, from the same `AWS_EMF_*` variables.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Config {
    /// `AWS_EMF_SERVICE_NAME`: the `ServiceName` default dimension.
    pub service_name: Option<String>,
    /// `AWS_EMF_SERVICE_TYPE`: the `ServiceType` default dimension.
    pub service_type: Option<String>,
    /// `AWS_EMF_LOG_GROUP_NAME`: the agent writes records there.
    pub log_group_name: Option<String>,
    /// `AWS_EMF_LOG_STREAM_NAME`: the agent's log stream (else the agent's own default).
    pub log_stream_name: Option<String>,
    /// `AWS_EMF_AGENT_ENDPOINT`: `tcp://host:port` or `udp://host:port` (default tcp://127.0.0.1:25888).
    pub agent_endpoint: Option<String>,
    /// `AWS_EMF_NAMESPACE`: the namespace records start with (default `aws-embedded-metrics`).
    pub namespace: Option<String>,
    /// `AWS_EMF_ENVIRONMENT`: `Lambda`, `Agent` or `Local` (else detected: Lambda when
    /// `AWS_LAMBDA_FUNCTION_NAME` is set, else Agent).
    pub environment: Option<EnvironmentKind>,
    /// `AWS_EMF_DISABLE_METRIC_EXTRACTION=true`: plain structured logs, no `_aws`.
    pub disable_metric_extraction: bool,
    /// `AWS_EMF_AGENT_BUFFER_SIZE`: records the agent sink queues before it drops new ones
    /// (default 10000).
    pub agent_buffer_size: Option<usize>,
}

pub const DEFAULT_NAMESPACE: &str = "aws-embedded-metrics";
pub const DEFAULT_AGENT_BUFFER_SIZE: usize = 10_000;

impl Config {
    pub fn from_env() -> Result<Self, Error> {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    /// The configuration from any variable source (`from_env` reads the process environment).
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Self, Error> {
        let var = |name: &str| get(&format!("AWS_EMF_{name}")).filter(|v| !v.trim().is_empty());
        let environment = match var("ENVIRONMENT") {
            None => None,
            Some(v) => Some(match v.to_ascii_lowercase().as_str() {
                "lambda" => EnvironmentKind::Lambda,
                // The official libraries' EC2 and ECS environments are agent environments.
                "agent" | "ec2" | "ecs" => EnvironmentKind::Agent,
                "local" => EnvironmentKind::Local,
                _ => return Err(Error::Config("AWS_EMF_ENVIRONMENT", v)),
            }),
        };
        let agent_buffer_size = match var("AGENT_BUFFER_SIZE") {
            None => None,
            Some(v) => Some(v.parse().map_err(|_| Error::Config("AWS_EMF_AGENT_BUFFER_SIZE", v.clone()))?),
        };
        Ok(Config {
            service_name: var("SERVICE_NAME"),
            service_type: var("SERVICE_TYPE"),
            log_group_name: var("LOG_GROUP_NAME"),
            log_stream_name: var("LOG_STREAM_NAME"),
            agent_endpoint: var("AGENT_ENDPOINT"),
            namespace: var("NAMESPACE"),
            environment,
            disable_metric_extraction: var("DISABLE_METRIC_EXTRACTION").is_some_and(|v| v.eq_ignore_ascii_case("true")),
            agent_buffer_size,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn config(vars: &[(&str, &str)]) -> Result<Config, Error> {
        let map: HashMap<String, String> = vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        Config::from_lookup(|k| map.get(k).cloned())
    }

    #[test]
    fn reads_the_official_variables() {
        let c = config(&[
            ("AWS_EMF_SERVICE_NAME", "svc"),
            ("AWS_EMF_LOG_GROUP_NAME", "/lg"),
            ("AWS_EMF_LOG_STREAM_NAME", "i-1"),
            ("AWS_EMF_AGENT_ENDPOINT", "tcp://cwagent:25888"),
            ("AWS_EMF_ENVIRONMENT", "Agent"),
            ("AWS_EMF_DISABLE_METRIC_EXTRACTION", "TRUE"),
        ])
        .unwrap();
        assert_eq!(c.service_name.as_deref(), Some("svc"));
        assert_eq!(c.log_stream_name.as_deref(), Some("i-1"));
        assert_eq!(c.environment, Some(EnvironmentKind::Agent));
        assert!(c.disable_metric_extraction);
    }

    #[test]
    fn empty_variables_count_as_unset() {
        assert_eq!(config(&[("AWS_EMF_LOG_STREAM_NAME", "")]).unwrap().log_stream_name, None);
    }

    #[test]
    fn refuses_an_unknown_environment() {
        assert!(config(&[("AWS_EMF_ENVIRONMENT", "mars")]).is_err());
        assert!(config(&[("AWS_EMF_AGENT_BUFFER_SIZE", "lots")]).is_err());
    }
}
