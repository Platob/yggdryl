//! Model source abstraction (`BaseSource`), origin enums, and `SourceRouter` across `hf`, `aws`, and local files.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::model::{ModelArtifact, ModelLocation, ModelSpec};

/// Enumeration of supported model origin providers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    /// HuggingFace Hub (primary open-model source with local caching).
    Hf,
    /// Amazon S3 bucket storing private/custom model artifacts.
    AwsS3,
    /// Amazon Bedrock managed foundation models.
    AwsBedrock,
    /// Amazon SageMaker hosted model endpoints.
    AwsSageMaker,
    /// Local filesystem artifact.
    Local,
}

impl std::fmt::Display for SourceKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Hf => write!(f, "hf"),
            Self::AwsS3 => write!(f, "aws_s3"),
            Self::AwsBedrock => write!(f, "aws_bedrock"),
            Self::AwsSageMaker => write!(f, "aws_sagemaker"),
            Self::Local => write!(f, "local"),
        }
    }
}

/// Query parameters for searching or inspecting models on a `BaseSource`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SourceQuery {
    /// Free-text search term or repository prefix.
    pub search: String,
    /// Maximum results to return.
    pub limit: usize,
    /// Optional tag filter (e.g. `"gguf"`, `"text-generation"`).
    pub tag: Option<String>,
}

/// Remote model catalog summary returned by a `BaseSource`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteModelInfo {
    /// Repository or model identifier on the remote source.
    pub id: String,
    /// Originating source kind.
    pub source: SourceKind,
    /// Files available in the repository (if applicable).
    pub files: Vec<String>,
    /// Popularity/download count if exposed by provider.
    pub downloads: Option<u64>,
    /// Provider tags.
    pub tags: Vec<String>,
}

/// Progress update emitted during streaming downloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadProgress {
    /// Bytes downloaded so far.
    pub downloaded_bytes: u64,
    /// Total expected bytes if `Content-Length` is known.
    pub total_bytes: Option<u64>,
}

/// Optional callback invoked periodically while downloading model files.
pub type ProgressCallback = Arc<dyn Fn(DownloadProgress) + Send + Sync>;

/// Resolved single file artifact fetched via a `BaseSource`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedArtifact {
    /// Local path inside the cache (or original path).
    pub local_path: PathBuf,
    /// Verified SHA-256 hex digest.
    pub sha256: String,
    /// Size in bytes on disk.
    pub size_bytes: u64,
    /// `true` if served directly from local cache without network transfer.
    pub from_cache: bool,
}

/// Core abstract `BaseSource` trait implemented by `hf::HfSource`, `aws::AwsSource`, and `SourceRouter`.
#[async_trait]
pub trait BaseSource: Send + Sync {
    /// Provider kind.
    fn kind(&self) -> SourceKind;

    /// Human-readable source name.
    fn name(&self) -> &str;

    /// Returns `true` if this source can materialize the supplied `ModelSpec`.
    fn supports(&self, spec: &ModelSpec) -> bool;

    /// Resolves and (if local) downloads/caches all required artifacts for `spec`.
    async fn resolve(
        &self,
        spec: &ModelSpec,
        progress: Option<ProgressCallback>,
    ) -> Result<ModelArtifact>;

    /// Searches or lists models available from this source.
    async fn search(&self, query: &SourceQuery) -> Result<Vec<RemoteModelInfo>>;
}

/// Dispatches `ModelSpec` resolution to the first matching `BaseSource` (`hf`, `aws`, or local disk).
pub struct SourceRouter {
    sources: Vec<Arc<dyn BaseSource>>,
}

impl SourceRouter {
    /// Creates a `SourceRouter` from an ordered list of providers (`hf` first, then `aws`).
    pub fn new(sources: Vec<Arc<dyn BaseSource>>) -> Self {
        Self { sources }
    }

    /// Resolves any `ModelSpec` via local filesystem check or registered `BaseSource` providers.
    pub async fn resolve_any(
        &self,
        spec: &ModelSpec,
        progress: Option<ProgressCallback>,
    ) -> Result<ModelArtifact> {
        if let ModelLocation::Local {
            weights_path,
            tokenizer_path,
        } = &spec.location
        {
            if !weights_path.exists() {
                return Err(Error::Source {
                    source_name: "local".to_string(),
                    message: format!("weights file not found: {}", weights_path.display()),
                });
            }
            return Ok(ModelArtifact {
                spec: spec.clone(),
                weights_path: Some(weights_path.clone()),
                tokenizer_path: tokenizer_path.clone(),
                from_cache: true,
            });
        }

        for src in &self.sources {
            if src.supports(spec) {
                return src.resolve(spec, progress).await;
            }
        }

        Err(Error::Source {
            source_name: spec.location.source_kind().to_string(),
            message: format!("no registered BaseSource supports model '{}'", spec.id),
        })
    }

    /// Searches across all registered sources and aggregates results.
    pub async fn search_all(&self, query: &SourceQuery) -> Result<Vec<RemoteModelInfo>> {
        let mut results = Vec::new();
        for src in &self.sources {
            if let Ok(mut items) = src.search(query).await {
                results.append(&mut items);
            }
        }
        Ok(results)
    }
}

#[async_trait]
impl BaseSource for SourceRouter {
    fn kind(&self) -> SourceKind {
        SourceKind::Hf
    }

    fn name(&self) -> &str {
        "router"
    }

    fn supports(&self, spec: &ModelSpec) -> bool {
        matches!(spec.location, ModelLocation::Local { .. })
            || self.sources.iter().any(|s| s.supports(spec))
    }

    async fn resolve(
        &self,
        spec: &ModelSpec,
        progress: Option<ProgressCallback>,
    ) -> Result<ModelArtifact> {
        self.resolve_any(spec, progress).await
    }

    async fn search(&self, query: &SourceQuery) -> Result<Vec<RemoteModelInfo>> {
        self.search_all(query).await
    }
}
