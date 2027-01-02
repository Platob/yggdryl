//! Engine abstraction (`BaseEngine`), `EngineSupervisor`, `TieredExpertBank`, speculative drafters,
//! target/status enums, and dedicated engine implementations (`LocalEngine`, `AwsEngine`, and hybrid routing `Engine`).

#[cfg(not(target_arch = "wasm32"))]
pub mod expert_bank;
#[cfg(not(target_arch = "wasm32"))]
pub mod local;
#[cfg(not(target_arch = "wasm32"))]
pub mod router;
pub mod speculative;
pub mod supervisor;

use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::llm::{GenerationRequest, GenerationResponse, StreamChunk};
use crate::model::{ModelArtifact, ModelSpec};

#[cfg(not(target_arch = "wasm32"))]
pub use crate::aws::AwsEngine;
#[cfg(not(target_arch = "wasm32"))]
pub use expert_bank::{
    ExpertPrefetcher, ExpertResidency, TensorSliceDescriptor, TieredExpertBank, WeightRole,
};
#[cfg(not(target_arch = "wasm32"))]
pub use local::LocalEngine;
#[cfg(not(target_arch = "wasm32"))]
pub use router::Engine;
pub use speculative::{BaseSpeculativeDrafter, PromptLookupDrafter, SpeculativeVerifyStats};
pub use supervisor::EngineSupervisor;

/// Callback invoked for each streamed token chunk.
pub type StreamCallback = Arc<dyn Fn(StreamChunk) + Send + Sync>;

/// Category of inference engine implementation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineKind {
    /// Local pure-Rust inference powered by Candle.
    Local,
    /// Remote cloud inference powered by AWS (Bedrock / SageMaker).
    Aws,
    /// Smart orchestrator routing across local and cloud engines.
    Hybrid,
    /// Mock/test engine implementation.
    Mock,
}

impl std::fmt::Display for EngineKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Local => write!(f, "local"),
            Self::Aws => write!(f, "aws"),
            Self::Hybrid => write!(f, "hybrid"),
            Self::Mock => write!(f, "mock"),
        }
    }
}

/// Concrete hardware/cloud target where an inference run executes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionTarget {
    /// Local host CPU.
    LocalCpu,
    /// Local GPU / hardware accelerator.
    LocalGpu,
    /// Remote AWS Bedrock runtime.
    AwsBedrock,
    /// Remote AWS SageMaker endpoint.
    AwsSageMaker,
    /// Served directly from local response cache without running inference.
    LocalCache,
}

impl std::fmt::Display for ExecutionTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LocalCpu => write!(f, "local:cpu"),
            Self::LocalGpu => write!(f, "local:gpu"),
            Self::AwsBedrock => write!(f, "aws:bedrock"),
            Self::AwsSageMaker => write!(f, "aws:sagemaker"),
            Self::LocalCache => write!(f, "local:cache"),
        }
    }
}

/// Operational health status of a `BaseEngine`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineStatus {
    /// Ready to accept load/inference requests.
    Ready,
    /// Currently loading a model.
    Loading,
    /// Unavailable (e.g. missing credentials or incompatible hardware).
    Unavailable(String),
}

/// Handle representing a model loaded and ready inside a `BaseEngine`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoadedModel {
    /// Model identifier.
    pub model_id: String,
    /// Target where this model is resident.
    pub target: ExecutionTarget,
    /// Estimated memory footprint in bytes on local host (0 if remote).
    pub memory_bytes: u64,
    /// Number of threads configured for local inference (0 if remote).
    pub threads: usize,
}

/// Cumulative runtime telemetry for a `BaseEngine`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EngineMetrics {
    /// Total inference requests completed.
    pub total_requests: u64,
    /// Requests served locally.
    pub local_requests: u64,
    /// Requests offloaded to cloud resources.
    pub remote_requests: u64,
    /// Requests satisfied directly from response cache.
    pub cache_hits: u64,
    /// Cumulative tokens generated.
    pub total_tokens_generated: u64,
}

/// Core abstract `BaseEngine` trait implemented by `LocalEngine`, `AwsEngine`, and `Engine`.
#[async_trait]
pub trait BaseEngine: Send + Sync {
    /// Engine category.
    fn kind(&self) -> EngineKind;

    /// Human-readable engine name.
    fn name(&self) -> &str;

    /// Current readiness status.
    fn status(&self) -> EngineStatus;

    /// Returns whether this engine can execute the given model specification.
    fn supports_model(&self, spec: &ModelSpec) -> bool;

    /// Loads or binds a resolved `ModelArtifact` into the engine.
    async fn load_model(&self, artifact: &ModelArtifact) -> Result<LoadedModel>;

    /// Unloads a previously loaded model to reclaim host memory.
    async fn unload_model(&self, model_id: &str) -> Result<()>;

    /// Lists currently loaded models.
    async fn loaded_models(&self) -> Vec<LoadedModel>;

    /// Runs text generation for a request, optionally invoking a streaming callback.
    async fn generate(
        &self,
        spec: &ModelSpec,
        request: &GenerationRequest,
        on_chunk: Option<StreamCallback>,
    ) -> Result<GenerationResponse>;

    /// Snapshot of cumulative engine metrics.
    fn metrics(&self) -> EngineMetrics;
}
