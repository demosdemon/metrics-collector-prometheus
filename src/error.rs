use crate::collector::PrometheusCollector;
use metrics::SetRecorderError;
use thiserror::Error;

/// Errors that could occur while building or installing a Prometheus recorder.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum BuildError {
    /// Installing the recorder did not succeed.
    #[error("failed to install collector as global recorder: {0}")]
    FailedToSetGlobalRecorder(#[from] SetRecorderError<PrometheusCollector>),

    /// Bucket bounds or quantiles were empty.
    #[error("bucket bounds/quantiles cannot be empty")]
    EmptyBucketsOrQuantiles,

    /// Bucket duration cannot be zero.
    #[error("bucket durations cannot be set to zero")]
    ZeroBucketDuration,

    /// The native histogram configuration was invalid.
    #[error("invalid native histogram configuration: {0}")]
    InvalidNativeHistogramConfig(&'static str),
}
