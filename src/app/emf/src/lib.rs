// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! CloudWatch embedded metric format (EMF) for Rust, shaped like AWS's official libraries
//! ([aws-embedded-metrics-python], [aws-embedded-metrics-dotnet]): configuration from the
//! `AWS_EMF_*` variables, an environment resolved once (Lambda, the CloudWatch agent, or local),
//! a [`MetricsLogger`] with the same verbs (`put_metric`, `put_property`, `put_dimensions`,
//! `set_dimensions`, `set_namespace`, `flush`), validation against the EMF specification, and
//! serialization that splits a record past 100 metrics or 100 values per metric.
//!
//! ```no_run
//! use emf::{DimensionSet, Unit};
//!
//! let emf = emf::Emf::from_env()?;
//! let mut metrics = emf.logger();
//! metrics.set_namespace("my-service")?;
//! metrics.set_dimensions(vec![DimensionSet::new().with("Operation", "Ride")?]);
//! metrics.put_metric("Latency", 12.5, Unit::Milliseconds)?;
//! metrics.put_property("RequestId", "4f583fc6-...");
//! metrics.flush();
//! emf.shutdown(std::time::Duration::from_secs(2));
//! # Ok::<(), emf::Error>(())
//! ```
//!
//! Where it differs from the official libraries:
//! - a record with no metrics still carries `_aws` (`"Metrics": []`, as the Python library writes
//!   it), so a log line is EMF too;
//! - the sink's `LogGroupName` / `LogStreamName` go only in `_aws` (the specification; .NET also
//!   copies them to the root);
//! - the environment makes no network calls (no EC2 or ECS metadata lookups): it is chosen by
//!   `AWS_EMF_ENVIRONMENT`, else Lambda when `AWS_LAMBDA_FUNCTION_NAME` is set, else the agent;
//! - the agent sink sends from a background thread over a bounded queue, reconnects with backoff,
//!   and at [`Emf::shutdown`] writes what it couldn't send to stderr, still as EMF.
//!
//! [aws-embedded-metrics-python]: https://github.com/awslabs/aws-embedded-metrics-python
//! [aws-embedded-metrics-dotnet]: https://github.com/awslabs/aws-embedded-metrics-dotnet

mod config;
mod context;
mod environment;
mod logger;
mod serialize;
mod sink;
mod unit;
mod validate;

pub use config::{Config, EnvironmentKind};
pub use context::{DimensionSet, MetricsContext};
pub use environment::Emf;
pub use logger::MetricsLogger;
pub use serialize::serialize;
pub use sink::{AgentSink, Endpoint, MemorySink, Sink, StdoutSink};
pub use unit::{StorageResolution, Unit};

/// What the specification refuses. Each names the value that broke it.
#[derive(Debug, thiserror::Error, PartialEq)]
pub enum Error {
    #[error("invalid namespace {0:?}: {1}")]
    Namespace(String, &'static str),
    #[error("invalid dimension {0:?}: {1}")]
    Dimension(String, &'static str),
    #[error("a dimension set holds at most {max} dimensions, {got} given")]
    DimensionSetTooLarge { max: usize, got: usize },
    #[error("invalid metric {0:?}: {1}")]
    Metric(String, &'static str),
    #[error("invalid property {0:?}: {1}")]
    Property(String, &'static str),
    #[error("invalid agent endpoint {0:?}: {1}")]
    Endpoint(String, &'static str),
    #[error("invalid {0}: {1:?}")]
    Config(&'static str, String),
}

/// The limits of the EMF specification and CloudWatch, as both official libraries state them.
pub mod limits {
    pub const MAX_METRICS_PER_EVENT: usize = 100;
    pub const MAX_VALUES_PER_METRIC: usize = 100;
    pub const MAX_DIMENSION_SET_SIZE: usize = 30;
    pub const MAX_DIMENSION_NAME_LENGTH: usize = 250;
    pub const MAX_DIMENSION_VALUE_LENGTH: usize = 1024;
    pub const MAX_METRIC_NAME_LENGTH: usize = 1024;
    pub const MAX_NAMESPACE_LENGTH: usize = 256;
    /// A record's timestamp: no more than 14 days in the past or 2 hours in the future.
    pub const MAX_TIMESTAMP_PAST_MS: u64 = 14 * 24 * 60 * 60 * 1000;
    pub const MAX_TIMESTAMP_FUTURE_MS: u64 = 2 * 60 * 60 * 1000;
}
