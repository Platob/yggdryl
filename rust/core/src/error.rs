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

    /// Prompt plus generation budget exceeds the served or native model context window.
    #[error(
        "context length exceeded: prompt ({prompt_tokens} tokens) + max_tokens ({requested_max_tokens}) exceeds served context ({served_context_tokens} of {native_context_tokens} native tokens)"
    )]
    ContextLengthExceeded {
        /// Token count of the encoded prompt.
        prompt_tokens: usize,
        /// Requested generation token budget.
        requested_max_tokens: usize,
        /// Negotiated served context length for current hardware memory budget.
        served_context_tokens: usize,
        /// Model's native architectural maximum context window.
        native_context_tokens: usize,
    },

    /// Typed memory or storage tier capacity shortage after cache eviction and negotiation.
    #[error(
        "capacity shortage on {resource}: {required_bytes} bytes required, {available_bytes} bytes available"
    )]
    CapacityShortage {
        /// Physical store or memory resource identifier.
        resource: String,
        /// Minimum committed bytes required.
        required_bytes: u64,
        /// Bytes available after releasing yieldable caches.
        available_bytes: u64,
    },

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

#[cfg(not(target_arch = "wasm32"))]
impl From<reqwest::Error> for Error {
    fn from(err: reqwest::Error) -> Self {
        Self::Network(err.to_string())
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl From<candle_core::Error> for Error {
    fn from(err: candle_core::Error) -> Self {
        Self::Engine(format!("candle error: {err}"))
    }
}

impl From<std::convert::Infallible> for Error {
    fn from(never: std::convert::Infallible) -> Self {
        match never {}
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl From<duckdb::Error> for Error {
    fn from(err: duckdb::Error) -> Self {
        Self::Engine(format!("DuckDB error: {err}"))
    }
}

/// Runs a CPU- or I/O-bound closure on Tokio's blocking pool on native targets,
/// and inline on single-threaded `wasm32` targets.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) async fn run_blocking<F, T>(f: F) -> Result<T>
where
    F: FnOnce() -> Result<T> + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| Error::Engine(format!("blocking task join error: {e}")))?
}

/// Runs a closure directly inline on single-threaded `wasm32` targets.
#[cfg(target_arch = "wasm32")]
pub(crate) async fn run_blocking<F, T>(f: F) -> Result<T>
where
    F: FnOnce() -> Result<T> + Send + 'static,
    T: Send + 'static,
{
    f()
}

/// Cross-platform user home directory lookup (`dirs::home_dir()` on native, `$HOME` on `wasm32`).
pub(crate) fn platform_home_dir() -> Option<std::path::PathBuf> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        dirs::home_dir()
    }
    #[cfg(target_arch = "wasm32")]
    {
        std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(std::path::PathBuf::from)
    }
}

/// Cross-platform cache directory lookup (`dirs::cache_dir()` on native, `$XDG_CACHE_HOME` / `$HOME/.cache` on `wasm32`).
pub(crate) fn platform_cache_dir() -> Option<std::path::PathBuf> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        dirs::cache_dir()
    }
    #[cfg(target_arch = "wasm32")]
    {
        std::env::var("XDG_CACHE_HOME")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(std::path::PathBuf::from)
            .or_else(|| platform_home_dir().map(|h| h.join(".cache")))
    }
}

/// Cross-platform local data directory lookup (`dirs::data_local_dir()` on native, `$XDG_DATA_HOME` / `$HOME/.local/share` on `wasm32`).
pub(crate) fn platform_data_local_dir() -> Option<std::path::PathBuf> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        dirs::data_local_dir()
    }
    #[cfg(target_arch = "wasm32")]
    {
        std::env::var("XDG_DATA_HOME")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(std::path::PathBuf::from)
            .or_else(|| platform_home_dir().map(|h| h.join(".local").join("share")))
    }
}
