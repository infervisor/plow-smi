//! Application-level error types.

use thiserror::Error;

/// Top-level error type for the GPU exporter.
#[derive(Debug, Error)]
pub enum ExporterError {
    /// Unified `plows-gpu` discovery / init failure.
    #[error("GPU initialization failed: {0}")]
    GpuInit(String),

    /// System collector failure.
    #[error("System metrics collection failed: {0}")]
    System(String),

    /// Prometheus registry failure.
    #[error("Prometheus registry error: {0}")]
    Registry(#[from] prometheus::Error),

    /// HTTP server failure.
    #[error("HTTP server error: {0}")]
    Http(String),

    /// Invalid configuration.
    #[error("Configuration error: {0}")]
    Config(String),
}

/// Convenience type alias.
pub type Result<T> = std::result::Result<T, ExporterError>;
