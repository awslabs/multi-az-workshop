// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

use std::{sync::Arc, time::Duration};

use serde_json::Value;

use crate::{
    AgentSink, Config, DimensionSet, Endpoint, EnvironmentKind, Error, MetricsLogger, Sink, StdoutSink,
    config::{DEFAULT_AGENT_BUFFER_SIZE, DEFAULT_NAMESPACE},
    validate,
};

pub(crate) struct Inner {
    pub kind: EnvironmentKind,
    pub namespace: String,
    pub default_dimensions: DimensionSet,
    /// Added to every record's properties (Lambda's function details).
    pub properties: Vec<(String, Value)>,
    /// Added to every record's `_aws` (the agent's log group and stream).
    pub metadata: Vec<(String, Value)>,
    pub sink: Arc<dyn Sink>,
}

/// The resolved environment: where records go and what each one carries. Resolve it once at
/// startup ([`Emf::from_env`]) and share it (it is cheap to clone); [`logger`](Emf::logger) makes
/// a logger for each unit of work.
#[derive(Clone)]
pub struct Emf {
    pub(crate) inner: Arc<Inner>,
}

impl Emf {
    pub fn from_env() -> Result<Self, Error> {
        Self::new(Config::from_env()?, |k| std::env::var(k).ok())
    }

    /// The environment for `config`; `get` reads the process variables the detection and the
    /// Lambda details use.
    pub fn new(config: Config, get: impl Fn(&str) -> Option<String>) -> Result<Self, Error> {
        let function = get("AWS_LAMBDA_FUNCTION_NAME").filter(|v| !v.is_empty());
        let kind = config.environment.unwrap_or(if function.is_some() { EnvironmentKind::Lambda } else { EnvironmentKind::Agent });
        let extraction = !config.disable_metric_extraction;
        let unknown = || "Unknown".to_string();

        let (name, service_type, log_group, sink): (String, String, String, Arc<dyn Sink>) = match kind {
            EnvironmentKind::Lambda => {
                let name = config.service_name.clone().or(function.clone()).unwrap_or_else(unknown);
                let log_group = config.log_group_name.clone().unwrap_or_else(|| name.clone());
                (
                    name,
                    config.service_type.clone().unwrap_or("AWS::Lambda::Function".into()),
                    log_group,
                    Arc::new(StdoutSink::new(extraction)),
                )
            }
            EnvironmentKind::Agent => {
                let endpoint = match &config.agent_endpoint {
                    Some(e) => Endpoint::parse(e)?,
                    None => Endpoint::default_tcp(),
                };
                let name = config.service_name.clone().unwrap_or_else(unknown);
                let log_group = config.log_group_name.clone().unwrap_or_else(|| format!("{name}-metrics"));
                let buffer = config.agent_buffer_size.unwrap_or(DEFAULT_AGENT_BUFFER_SIZE);
                (
                    name,
                    config.service_type.clone().unwrap_or_else(unknown),
                    log_group,
                    Arc::new(AgentSink::new(endpoint, buffer, extraction)),
                )
            }
            EnvironmentKind::Local => {
                let name = config.service_name.clone().unwrap_or_else(unknown);
                let log_group = config.log_group_name.clone().unwrap_or_else(|| format!("{name}-metrics"));
                (name, config.service_type.clone().unwrap_or_else(unknown), log_group, Arc::new(StdoutSink::new(extraction)))
            }
        };
        Self::with_sink(config, kind, name, service_type, log_group, sink, get)
    }

    /// An environment with the sink given (a [`MemorySink`](crate::MemorySink) in tests).
    pub fn with_test_sink(config: Config, sink: Arc<dyn Sink>) -> Result<Self, Error> {
        let name = config.service_name.clone().unwrap_or("Unknown".into());
        let service_type = config.service_type.clone().unwrap_or("Unknown".into());
        let log_group = config.log_group_name.clone().unwrap_or_else(|| format!("{name}-metrics"));
        Self::with_sink(config, EnvironmentKind::Agent, name, service_type, log_group, sink, |_| None)
    }

    fn with_sink(
        config: Config,
        kind: EnvironmentKind,
        name: String,
        service_type: String,
        log_group: String,
        sink: Arc<dyn Sink>,
        get: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, Error> {
        let namespace = config.namespace.clone().unwrap_or(DEFAULT_NAMESPACE.into());
        validate::namespace(&namespace)?;
        // The Python library's default dimensions.
        let default_dimensions =
            DimensionSet::new().with("LogGroup", &log_group)?.with("ServiceName", &name)?.with("ServiceType", &service_type)?;

        let mut properties = Vec::new();
        let mut metadata = Vec::new();
        match kind {
            EnvironmentKind::Lambda => {
                for (property, variable) in [
                    ("executionEnvironment", "AWS_EXECUTION_ENV"),
                    ("memorySize", "AWS_LAMBDA_FUNCTION_MEMORY_SIZE"),
                    ("functionVersion", "AWS_LAMBDA_FUNCTION_VERSION"),
                    ("logStreamId", "AWS_LAMBDA_LOG_STREAM_NAME"),
                ] {
                    if let Some(v) = get(variable) {
                        properties.push((property.to_string(), Value::String(v)));
                    }
                }
            }
            EnvironmentKind::Agent => {
                metadata.push(("LogGroupName".to_string(), Value::String(log_group)));
                if let Some(stream) = &config.log_stream_name {
                    metadata.push(("LogStreamName".to_string(), Value::String(stream.clone())));
                }
            }
            EnvironmentKind::Local => {}
        }
        Ok(Emf { inner: Arc::new(Inner { kind, namespace, default_dimensions, properties, metadata, sink }) })
    }

    pub fn kind(&self) -> EnvironmentKind {
        self.inner.kind
    }

    /// A logger for one unit of work (a request, a job run): its record is sent when it is
    /// flushed or dropped.
    pub fn logger(&self) -> MetricsLogger {
        MetricsLogger::new(self.clone())
    }

    /// Delivers what is still queued, waiting at most `deadline`; what can't be delivered goes to
    /// stderr. Call it before the process exits.
    pub fn shutdown(&self, deadline: Duration) {
        self.inner.sink.shutdown(deadline);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MemorySink;

    #[test]
    fn lambda_when_the_function_variable_is_set() {
        let emf = Emf::new(Config::default(), |k| (k == "AWS_LAMBDA_FUNCTION_NAME").then(|| "fn".to_string())).unwrap();
        assert_eq!(emf.kind(), EnvironmentKind::Lambda);
        assert_eq!(
            emf.inner.default_dimensions.iter().collect::<Vec<_>>(),
            vec![("LogGroup", "fn"), ("ServiceName", "fn"), ("ServiceType", "AWS::Lambda::Function")]
        );
    }

    #[test]
    fn the_agent_by_default_with_its_log_group_and_stream_in_the_metadata() {
        let config = Config { log_group_name: Some("/lg".into()), log_stream_name: Some("i-1".into()), ..Default::default() };
        let emf = Emf::new(config, |_| None).unwrap();
        assert_eq!(emf.kind(), EnvironmentKind::Agent);
        assert_eq!(emf.inner.metadata, vec![("LogGroupName".into(), Value::from("/lg")), ("LogStreamName".into(), Value::from("i-1"))]);
        emf.shutdown(Duration::from_millis(10));
    }

    #[test]
    fn refuses_a_bad_endpoint_or_namespace() {
        assert!(Emf::new(Config { agent_endpoint: Some("http://x:1".into()), ..Default::default() }, |_| None).is_err());
        assert!(
            Emf::with_test_sink(Config { namespace: Some("bad namespace".into()), ..Default::default() }, Arc::new(MemorySink::new()))
                .is_err()
        );
    }
}
