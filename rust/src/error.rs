//! Unified error definitions for Yggdryl.

use thiserror::Error;

/// Convenience result alias used across all Yggdryl modules.
pub type Result<T> = std::result::Result<T, Error>;

/// Domain error hierarchy spanning configuration, hardware scheduling, caching,
/// model sources (`hf`, `aws`), engines, LLMs, agents, and shell UX.
#[derive(Debug, Error)]
pub enum Error {
    /// Invalid configuration or missing required parameters.
    #[error("configuration error: {0}")]
    Config(String),

    /// Filesystem or streaming I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// JSON serialization or deserialization failure.
    #[error("serialization error: {0}")]
    Serialization(#[from] serde_json::Error),

    /// HTTP / remote transport failure.
    #[error("network error: {0}")]
    Network(String),

    /// Local cache failure (integrity mismatch, eviction error, or index corruption).
    #[error("cache error: {0}")]
    Cache(String),

    /// Model resolution or download failure from HuggingFace, AWS, or local disk.
    #[error("source error ({source_name}): {message}")]
    Source {
        /// Originating source name (`hf`, `aws`, `local`).
        source_name: String,
        /// Human-readable error detail.
        message: String,
    },

    /// Requested model was not found in the registry or remote catalog.
    #[error("model not found: {0}")]
    ModelNotFound(String),

    /// Inference engine failure (loading weights, tokenization, forward pass, or remote API).
    #[error("engine error: {0}")]
    Engine(String),

    /// Hardware resource constraint violated and no fallback target was available.
    #[error("insufficient resources: {0}")]
    InsufficientResources(String),

    /// Agent loop, memory compaction, or tool execution error.
    #[error("agent error: {0}")]
    Agent(String),

    /// Interactive shell command parsing or terminal error.
    #[error("shell error: {0}")]
    Shell(String),

    /// Operation is unsupported by the chosen implementation.
    #[error("unsupported operation: {0}")]
    Unsupported(String),
}

impl From<reqwest::Error> for Error {
    fn from(err: reqwest::Error) -> Self {
        Self::Network(err.to_string())
    }
}

impl From<candle_core::Error> for Error {
    fn from(err: candle_core::Error) -> Self {
        Self::Engine(format!("candle error: {err}"))
    }
}
