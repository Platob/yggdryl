//! Configuration for the HuggingFace Hub source.

use serde::{Deserialize, Serialize};

/// Settings governing HuggingFace Hub downloads and API queries.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HfConfig {
    /// Base Hub endpoint (overridable for mirrors or mock testing).
    pub endpoint: String,
    /// Optional API token (`HF_TOKEN` or `HUGGING_FACE_HUB_TOKEN`).
    pub token: Option<String>,
    /// Default Git revision (e.g. `"main"`).
    pub default_revision: String,
    /// Connect/metadata request timeout in seconds.
    pub request_timeout_secs: u64,
}

impl Default for HfConfig {
    fn default() -> Self {
        let token = std::env::var("HF_TOKEN")
            .or_else(|_| std::env::var("HUGGING_FACE_HUB_TOKEN"))
            .ok()
            .filter(|v| !v.is_empty());
        Self {
            endpoint: std::env::var("HF_ENDPOINT")
                .unwrap_or_else(|_| "https://huggingface.co".to_string()),
            token,
            default_revision: "main".to_string(),
            request_timeout_secs: 30,
        }
    }
}
