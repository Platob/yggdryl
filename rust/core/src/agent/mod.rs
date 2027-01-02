//! Unified `Agent` middleware (`BaseAgent`, `Agent`, `AgentManager`), `BaseTool`,
//! `SelfCritic`, `PromptOptimizer`, compact `@A2A` protocol, `ReflectionHub`, and `SelfImprover`.
//!
//! Architecture:
//! - `Model` (`src/model`): pure binary source model (raw or rewritten GGUF / cloud endpoint).
//! - `Agent` (`src/agent`): URI-addressed middleware coupling a `Model` (via `BaseLlm`), isolated
//!   Arrow IPC memory (`<uri>/memory.arrow`), conversation history, stats, `SelfCritic`,
//!   `PromptOptimizer`, self-improvement/consolidation, fork/template cloning, AND recursive
//!   nested inner `Agent`s (full CRUD + recursive routing + hierarchy optimization).
//! - `Engine` (`src/engine`): live auto-adaptive local CPU/GPU/cache + AWS cloud runtime.

#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::module_inception)]
pub mod agent;
pub mod critic;
#[cfg(not(target_arch = "wasm32"))]
pub mod manager;
pub mod moe;
pub mod protocol;
#[cfg(not(target_arch = "wasm32"))]
pub mod self_improve;
#[cfg(not(target_arch = "wasm32"))]
pub mod tools;

use std::fmt;
use std::str::FromStr;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::engine::{ExecutionTarget, StreamCallback};
use crate::error::Result;
use crate::llm::{ChatMessage, SessionStats, TokenUsage};
use crate::memory::{ArrowMemoryStore, ContextCategory};
use crate::model::ModelPrecision;
use crate::uri::{StreamBatchConfig, URI};

#[cfg(not(target_arch = "wasm32"))]
pub use agent::{
    Agent, AgentChildSummary, AgentChildUpdate, AgentManifest, AgentProfile, AgentRoute,
    HierarchyOptimizationReport, sanitize_agent_segment,
};
pub use critic::{
    AgentMode, InputAssessment, OptimizedPrompt, PromptOptimizer, ResultCheck, SelfCritic,
};
#[cfg(not(target_arch = "wasm32"))]
pub use manager::{
    AgentGcReport, AgentManager, AgentSummary, ConsolidationReport, DEFAULT_AGENT_IDLE_TTL_SECS,
    DEFAULT_AUTOSAVE_INTERVAL_MS, DEFAULT_MAX_CUSTOM_AGENTS, DelegationResult, SessionCheckpoint,
};
pub use moe::{ExpertDecision, ExpertProfile, ExpertSnapshot, ExpertTelemetry, MoeRouter};
pub use protocol::{A2AMessage, A2AOp, ReflectionEvent, ReflectionHub, ReflectionKind};
#[cfg(not(target_arch = "wasm32"))]
pub use self_improve::{
    BenchmarkCase, BenchmarkReport, ModelBenchmarkRow, RefinedModelManifest, RefinedTensor,
    RefinementReport, SelfImprover,
};
#[cfg(not(target_arch = "wasm32"))]
pub use tools::{
    CacheStatsTool, CalculatorTool, DataQueryTool, ListDirTool, ReadFileTool, SystemInfoTool,
};

/// Role classification of an `Agent` within the unified Engine / Agents / Models architecture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AgentKind {
    /// Automatically provisioned default agent wrapping a registered binary `Model` (raw or rewritten).
    ModelDefault,
    /// User-created, resumed, or forked agent (unifies persistent sessions with prebuilt memory).
    #[default]
    Custom,
    /// Reusable template agent protected from GC and designed to be copied/forked into new agents.
    Template,
    /// Recursive nested specialist inner agent managed inside a parent `Agent`.
    Specialist,
}

impl fmt::Display for AgentKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ModelDefault => write!(f, "model"),
            Self::Custom => write!(f, "agent"),
            Self::Template => write!(f, "template"),
            Self::Specialist => write!(f, "specialist"),
        }
    }
}

/// Canonical model ID for the pre-integrated, Yggdryl-optimized local fine-tuned model.
pub const PROJECT_MODEL_ID: &str = "yggdryl-local-q4";

/// Target bit-width for block-wise quantization shrinking (both Arrow IPC and runnable GGUF).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum QuantBits {
    /// 8-bit symmetric block quantization (~3.7x smaller than f32, >0.999 cosine similarity).
    Q8,
    /// 4-bit nibble-packed symmetric quantization (`Q4_0`, ~6.8x smaller than f32, >0.99 cosine).
    #[default]
    Q4,
    /// 3-bit K-quant (`Q3K`) for aggressive GGUF footprint reduction on attention/FFN weights.
    Q3K,
    /// 2-bit K-quant (`Q2K`) for ultra-compact GGUF shrinking on large FFN matrices.
    Q2K,
}

impl QuantBits {
    /// Maps `QuantBits` to `ModelPrecision` metadata.
    pub const fn as_precision(self) -> ModelPrecision {
        match self {
            Self::Q8 => ModelPrecision::Q8_0,
            Self::Q4 => ModelPrecision::Q4_0,
            Self::Q3K => ModelPrecision::Q3K,
            Self::Q2K => ModelPrecision::Q2K,
        }
    }

    /// Bit width used in Arrow IPC vector archive encoding (`4` or `8`).
    pub const fn arrow_bits(self) -> u32 {
        match self {
            Self::Q8 => 8,
            Self::Q4 | Self::Q3K | Self::Q2K => 4,
        }
    }
}

impl fmt::Display for QuantBits {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Q8 => write!(f, "q8"),
            Self::Q4 => write!(f, "q4"),
            Self::Q3K => write!(f, "q3k"),
            Self::Q2K => write!(f, "q2k"),
        }
    }
}

impl FromStr for QuantBits {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().replace(['-', '_'], "").as_str() {
            "q8" | "q80" | "8" | "8bit" => Ok(Self::Q8),
            "q4" | "q40" | "q4km" | "4" | "4bit" => Ok(Self::Q4),
            "q3" | "q3k" | "3" | "3bit" => Ok(Self::Q3K),
            "q2" | "q2k" | "2" | "2bit" => Ok(Self::Q2K),
            other => Err(format!(
                "unknown quant_bits '{other}' (expected q8, q4, q3k, or q2k)"
            )),
        }
    }
}

/// Curated self-improvement & model-shrinking presets usable from core `Config` and CLI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RefinementPreset {
    /// Balanced Q4_0 shrink + gentle outlier stabilization & pruning (default).
    #[default]
    Balanced,
    /// Stronger pruning + Q3K shrink on large matrices for smaller local disk & RAM footprint.
    Compact,
    /// Aggressive Q2K shrink on non-sensitive matrices while protecting norms & embeddings.
    UltraShrink,
    /// High-fidelity Q8_0 refinement preserving maximum quality (>0.999 cosine).
    HighFidelity,
    /// Pre-integrated Yggdryl project-optimized local model (`yggdryl-local-q4`) with
    /// domain token-embedding calibration, protected sensitive layers, and embedded project metadata.
    YggdrylTuned,
}

impl RefinementPreset {
    /// Converts this preset into a tuned `RefinementConfig`.
    pub fn to_config(self) -> RefinementConfig {
        match self {
            Self::Balanced => RefinementConfig::default(),
            Self::Compact => RefinementConfig {
                preset: self,
                prune_threshold: 0.008,
                outlier_sigma_clip: 4.5,
                residual_gain: 0.004,
                quant_bits: QuantBits::Q3K,
                block_size: 32,
                max_tensors: 0,
                preserve_sensitive_layers: true,
                embed_project_knowledge: true,
                write_runnable_gguf: true,
                domain_calibration_gain: 0.0,
                stream_batch: StreamBatchConfig::large(),
            },
            Self::UltraShrink => RefinementConfig {
                preset: self,
                prune_threshold: 0.015,
                outlier_sigma_clip: 4.0,
                residual_gain: 0.004,
                quant_bits: QuantBits::Q2K,
                block_size: 32,
                max_tensors: 0,
                preserve_sensitive_layers: true,
                embed_project_knowledge: true,
                write_runnable_gguf: true,
                domain_calibration_gain: 0.0,
                stream_batch: StreamBatchConfig::large(),
            },
            Self::HighFidelity => RefinementConfig {
                preset: self,
                prune_threshold: 0.003,
                outlier_sigma_clip: 5.5,
                residual_gain: 0.002,
                quant_bits: QuantBits::Q8,
                block_size: 32,
                max_tensors: 0,
                preserve_sensitive_layers: true,
                embed_project_knowledge: true,
                write_runnable_gguf: true,
                domain_calibration_gain: 0.0,
                stream_batch: StreamBatchConfig::large(),
            },
            Self::YggdrylTuned => RefinementConfig {
                preset: self,
                prune_threshold: 0.004,
                outlier_sigma_clip: 5.0,
                residual_gain: 0.002,
                quant_bits: QuantBits::Q4,
                block_size: 32,
                max_tensors: 0,
                preserve_sensitive_layers: true,
                embed_project_knowledge: true,
                write_runnable_gguf: true,
                domain_calibration_gain: 0.0,
                stream_batch: StreamBatchConfig::large(),
            },
        }
    }
}

impl fmt::Display for RefinementPreset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Balanced => write!(f, "balanced"),
            Self::Compact => write!(f, "compact"),
            Self::UltraShrink => write!(f, "ultra_shrink"),
            Self::HighFidelity => write!(f, "high_fidelity"),
            Self::YggdrylTuned => write!(f, "yggdryl_tuned"),
        }
    }
}

impl FromStr for RefinementPreset {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().replace(['-', ' '], "_").as_str() {
            "" | "balanced" | "default" => Ok(Self::Balanced),
            "compact" | "shrink" | "small" | "q3k" => Ok(Self::Compact),
            "ultra" | "ultra_shrink" | "tiny" | "q2k" => Ok(Self::UltraShrink),
            "quality" | "high" | "high_fidelity" | "fidelity" | "q8" => Ok(Self::HighFidelity),
            "yggdryl" | "yggdryl_tuned" | "project" | "tuned" | "finetune" => {
                Ok(Self::YggdrylTuned)
            }
            other => Err(format!(
                "unknown refinement preset '{other}' (expected balanced, compact, ultra_shrink, high_fidelity, or yggdryl_tuned)"
            )),
        }
    }
}

fn default_refinement_true() -> bool {
    true
}

fn default_refinement_domain_gain() -> f32 {
    0.0
}

/// Controls vector refinement, dead-weight pruning, quantization shrinking,
/// runnable GGUF rewriting, project knowledge pre-integration, and streaming I/O.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RefinementConfig {
    /// Active preset label (`balanced`, `compact`, `ultra_shrink`, `high_fidelity`, `yggdryl_tuned`).
    pub preset: RefinementPreset,
    /// Relative RMS magnitude threshold below which weights are pruned to 0 (default: `0.004`).
    pub prune_threshold: f32,
    /// Outlier Winsorization sigma cap improving quantization dynamic range (default: `5.0`).
    pub outlier_sigma_clip: f32,
    /// Residual self-improvement sharpening factor (`0.0..=0.25`, default: `0.002`).
    pub residual_gain: f32,
    /// Target quantization bit-width (`Q8`, `Q4`, `Q3K`, `Q2K`).
    pub quant_bits: QuantBits,
    /// Weights per Arrow IPC quantization scale block (default: `32`).
    pub block_size: usize,
    /// Maximum number of tensors to refine (`0` = all tensors in the GGUF for full rewrite).
    pub max_tensors: usize,
    /// Protects sensitive `norm`, `bias`, `token_embd`, `output`, and attention layers from quality loss.
    #[serde(default = "default_refinement_true")]
    pub preserve_sensitive_layers: bool,
    /// Embeds `YggdrylProjectProfile` knowledge into GGUF metadata & indexes project domain tokens.
    #[serde(default = "default_refinement_true")]
    pub embed_project_knowledge: bool,
    /// Writes a directly runnable rewritten `.gguf` alongside the compact `.arrow` vector artifact.
    #[serde(default = "default_refinement_true")]
    pub write_runnable_gguf: bool,
    /// Optional gentle SNR calibration boost (`0.0..=0.05`, default: `0.0` to preserve tied LM heads).
    #[serde(default = "default_refinement_domain_gain")]
    pub domain_calibration_gain: f32,
    /// Streaming batch configuration used for generic `URL` reads & writes.
    pub stream_batch: StreamBatchConfig,
}

impl Default for RefinementConfig {
    fn default() -> Self {
        Self {
            preset: RefinementPreset::Balanced,
            prune_threshold: 0.004,
            outlier_sigma_clip: 5.0,
            residual_gain: 0.002,
            quant_bits: QuantBits::Q4,
            block_size: 32,
            max_tensors: 0,
            preserve_sensitive_layers: true,
            embed_project_knowledge: true,
            write_runnable_gguf: true,
            domain_calibration_gain: 0.0,
            stream_batch: StreamBatchConfig::large(),
        }
    }
}

impl RefinementConfig {
    /// Clamps all numeric parameters into safe, coherent operating ranges.
    pub fn sanitized(mut self) -> Self {
        self.prune_threshold = if self.prune_threshold.is_finite() {
            self.prune_threshold.clamp(0.0, 0.35)
        } else {
            0.004
        };
        self.outlier_sigma_clip = if self.outlier_sigma_clip.is_finite() {
            self.outlier_sigma_clip.clamp(1.8, 10.0)
        } else {
            5.0
        };
        self.residual_gain = if self.residual_gain.is_finite() {
            self.residual_gain.clamp(0.0, 0.25)
        } else {
            0.002
        };
        self.domain_calibration_gain = if self.domain_calibration_gain.is_finite() {
            self.domain_calibration_gain.clamp(0.0, 0.05)
        } else {
            0.0
        };
        self.block_size = self.block_size.clamp(8, 256);
        self
    }
}

/// Pre-integrated Yggdryl project knowledge pack embedded directly into fine-tuned
/// local GGUF models (`yggdryl-local-q4`) for zero-overhead domain awareness.
pub struct YggdrylProjectProfile;

impl YggdrylProjectProfile {
    /// Ultra-compact, token-optimized system prompt baked directly into `yggdryl.project.system_prompt`
    /// (~34 tokens — >70% smaller than full runtime project context) stating crisp domain facts so even
    /// 135M local models prefill 5x faster and answer project architecture questions accurately.
    pub fn system_prompt() -> &'static str {
        "You are Yggdryl, a local-first Rust AI assistant storing AI memory in Apache Arrow IPC and Iceberg v3 tables addressed via BaseURI, DRAM, and AWS. Answer concisely and accurately."
    }

    /// Full Yggdryl project architecture context (~195 tokens) injected when running a raw,
    /// un-rewritten base model with project context (used as the baseline in `benchmark_models`
    /// to compare Base Model + Full Project Context against the Rewritten & Shrunk Project Model).
    pub fn full_project_context() -> &'static str {
        concat!(
            "You are Yggdryl, a pure-Rust autonomous local-first and AWS cloud-adaptive AI framework. ",
            "Core architecture: ",
            "(1) Resource I/O: Scheme + BaseURI/URI, BaseURL/URL, BaseURN/URN across local Disk (Lri/Lrl/Lrn), ",
            "RAM (Mri/Mrl/Mrn), HTTP/HF (HttpUri), AWS SigV4 (Ari/Arl/Arn), and Apache Iceberg v3 (IcebergUri iceberg://). ",
            "(2) Standardized Apache Arrow IPC & Iceberg v3 Storage: ArrowMemoryStore backed by IcebergTable v3 ",
            "with hourly partitions (hour=YYYY-MM-DD-HH), chunked RecordBatches, binary side_data, semi-structured ",
            "VariantValue metadata, named branches & snapshots, v3 Deletion Vectors, history audit tables, and ",
            "pre-prepared SFT/RLHF training columns, tiered with GPU/RAM/Disk DramPool. ",
            "(3) Runtime: live adaptive Engine (Candle LocalEngine + AwsEngine), URI-addressed recursive Agents ",
            "with @A2A wire delegation, SelfCritic, async session autosave, and SelfImprover GGUF shrinking. ",
            "Answer concisely and accurately."
        )
    }

    /// Representative Yggdryl project corpus tokenized to calibrate project-domain embeddings.
    pub fn calibration_corpus() -> &'static str {
        concat!(
            "yggdryl rust workspace crate cargo test build release ",
            "BaseURI URI BaseURL URL BaseURN URN Scheme Lri Lrl Lrn Mri Mrl Mrn HttpUri Ari Arl Arn RfcUrn IcebergUri ",
            "IcebergTable BaseIcebergCatalog StorageIcebergCatalog RestIcebergCatalog DeletionVector PartitionTransform Hour ",
            "BaseExpression Expression Select Filter Group View BaseTable Table DramTable AwsContext AwsCredentialManager ",
            "VariantValue MemoryRecordKind TrainSplit partition_hour created_at_ns row_id sequence_number ",
            "join_path merge resolve_ref hash_sha256 dedup_path read_stream write_stream read_mmap ls glob parents ",
            "BaseEngine Engine LocalEngine AwsEngine Candle GGUF Q4_0 Q8_0 Q3K Q2K ",
            "HfSource AwsSource SourceRouter DiskCache ResponseCache CacheKey ",
            "DramPool ArrowMemoryStore ContextCategory MoeRouter SelfImprover RefinementConfig SessionCheckpoint ",
            "BaseAgent Agent AgentManager BaseTool CalculatorTool SystemInfoTool ReadFileTool ListDirTool ",
            "yggdryl-local-q4 smollm2-135m-q4 qwen2.5-0.5b-q4 llama3-8b-q4 aws-claude-haiku ",
            "/help /guide /doctor /models /model /goal /tune /config /improve /finetune /iceberg /uri /retry /undo /compact /dram /memory /cache /status"
        )
    }

    /// Deterministic 16-char SHA-256 fingerprint of this project knowledge pack.
    pub fn profile_hash() -> String {
        let mut h = Sha256::new();
        h.update(Self::system_prompt().as_bytes());
        h.update(Self::calibration_corpus().as_bytes());
        hex::encode(h.finalize())[..16].to_string()
    }
}

/// Lifecycle state of an agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentState {
    /// Waiting for user input.
    Idle,
    /// Thinking / invoking the underlying LLM.
    Thinking,
    /// Executing a tool requested by the model.
    ExecutingTool,
    /// Compacting conversation context to respect memory limits.
    Compacting,
}

/// Structured tool invocation requested by an agent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    /// Name of the tool to execute.
    pub name: String,
    /// JSON arguments passed to the tool.
    pub arguments: Value,
}

/// Outcome returned from executing a `BaseTool`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolResult {
    /// Tool name.
    pub name: String,
    /// Whether execution succeeded.
    pub success: bool,
    /// Textual output fed back to the agent/user.
    pub output: String,
}

/// Action taken by an agent during a turn.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum AgentAction {
    /// Direct text answer to the user.
    Respond { content: String },
    /// Invoked one or more tools before answering.
    UsedTools {
        /// Tool results collected during this turn.
        results: Vec<ToolResult>,
        /// Final synthesized answer.
        final_content: String,
    },
}

/// Context snapshot describing a URI-addressed agent's live state.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentContext {
    /// Time-ordered RFC 9562 UUIDv7 unique identifier for this agent.
    #[serde(default = "crate::uuid_ext::uuid_v7_now")]
    pub uuid: uuid::Uuid,
    /// Unique agent `URI` pointing directly to its storage folder (e.g. `file:///.../agents/my-work`).
    pub uri: URI,
    /// Agent/session name derived directly from `uri.file_name()`.
    pub name: String,
    /// Agent role kind (`model_default`, `custom`, `template`, `specialist`).
    pub kind: AgentKind,
    /// Active system prompt.
    pub system_prompt: String,
    /// Active backing binary `Model` identifier.
    pub model_id: String,
    /// Number of messages currently in conversation history.
    pub message_count: usize,
    /// Estimated tokens currently occupying context memory.
    pub estimated_tokens: usize,
    /// Maximum token budget before automatic context compaction.
    pub max_context_tokens: usize,
    /// Number of direct nested inner agents.
    pub child_count: usize,
    /// Semantic domain compartment.
    pub domain: ContextCategory,
}

/// Full turn response returned by a `BaseAgent`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentResponse {
    /// Final user-visible answer.
    pub content: String,
    /// Structured action trace.
    pub action: AgentAction,
    /// Model identifier used.
    pub model_id: String,
    /// Execution target used (local or cloud).
    pub target: ExecutionTarget,
    /// Token usage across LLM invocations in this turn.
    pub usage: TokenUsage,
    /// Total turn wall-clock latency in milliseconds.
    pub latency_ms: u64,
    /// Whether the final response hit the response cache.
    pub cached: bool,
}

/// Core abstract `BaseTool` trait allowing agents to inspect or act safely.
#[async_trait]
pub trait BaseTool: Send + Sync {
    /// Unique tool name (e.g. `"system_info"`, `"calculator"`).
    fn name(&self) -> &str;

    /// Concise description presented to the model and shell `/tools` listing.
    fn description(&self) -> &str;

    /// JSON Schema describing expected arguments.
    fn parameters_schema(&self) -> Value;

    /// Executes the tool with the provided JSON arguments.
    async fn execute(&self, arguments: Value) -> Result<ToolResult>;
}

/// Core abstract `BaseAgent` trait governing URI-identified & UUIDv7-tagged unified agents, memory, tools, and turns.
#[async_trait]
pub trait BaseAgent: Send + Sync {
    /// Time-ordered RFC 9562 UUIDv7 unique identifier for this agent.
    fn uuid(&self) -> uuid::Uuid {
        use crate::uri::BaseURI;
        crate::uuid_ext::uuid_v7_deterministic(0, self.uri().hash_u64())
    }

    /// Unique `URI` pointing directly to this agent's storage folder (serves as its unique ID).
    fn uri(&self) -> &URI;

    /// Agent name derived from `uri.file_name()`.
    fn name(&self) -> &str;

    /// Current execution state.
    fn state(&self) -> AgentState;

    /// Snapshot of current agent context.
    async fn context(&self) -> AgentContext;

    /// Updates the system prompt.
    async fn set_system_prompt(&self, prompt: String);

    /// Switches the active backing `Model` used by the agent.
    async fn set_model(&self, model_id: &str) -> Result<String>;

    /// Returns a copy of the conversation history.
    async fn history(&self) -> Vec<ChatMessage>;

    /// Clears conversation history while preserving the system prompt.
    async fn clear_history(&self);

    /// Removes the most recent user+assistant turn from history and returns the popped user prompt.
    async fn pop_last_turn(&self) -> Option<String> {
        None
    }

    /// Lists registered tool names and descriptions.
    fn available_tools(&self) -> Vec<(String, String)>;

    /// Returns the active `GenerationConfig` (temperature, max_tokens, top_p, etc.).
    fn generation_config(&self) -> crate::llm::GenerationConfig {
        crate::llm::GenerationConfig::default()
    }

    /// Updates the active `GenerationConfig` at runtime (permissively sanitized).
    fn set_generation_config(&self, _config: crate::llm::GenerationConfig) {}

    /// Returns the agent's active autonomy mode (`Guided` or `Autonomous`).
    fn mode(&self) -> AgentMode {
        AgentMode::Guided
    }

    /// Updates the agent's autonomy mode (`Guided` or `Autonomous`).
    fn set_mode(&self, _mode: AgentMode) {}

    /// Returns cumulative per-agent token & simulated pricing statistics.
    fn stats(&self) -> SessionStats {
        SessionStats::default()
    }

    /// Returns the isolated `ArrowMemoryStore` attached to this agent, if any.
    fn memory_store(&self) -> Option<std::sync::Arc<ArrowMemoryStore>> {
        None
    }

    /// Persists this agent's manifest (`<uri>/agent.json`) and memory (`<uri>/memory.arrow`).
    async fn save(&self) -> Result<URI> {
        Ok(self.uri().clone())
    }

    /// Processes a user input turn and returns an `AgentResponse`.
    async fn respond(&self, user_input: &str) -> Result<AgentResponse>;

    /// Processes a user input turn while streaming tokens to `on_chunk`.
    async fn respond_stream(
        &self,
        user_input: &str,
        on_chunk: StreamCallback,
    ) -> Result<AgentResponse>;
}
