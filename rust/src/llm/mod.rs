//! LLM abstraction (`BaseLlm`), chat/generation types, prompt formatting, and concrete `Llm`.

pub mod prompt;
pub mod stats;

use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::engine::{BaseEngine, ExecutionTarget, StreamCallback};
use crate::error::{Error, Result};
use crate::model::{ModelPresets, ModelRegistry, ModelSpec};

pub use prompt::format_prompt;
pub use stats::{ModelPricing, SessionStats};

/// Conversational role in a chat prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// System instructions guiding assistant behavior.
    System,
    /// End-user turn.
    User,
    /// Model/assistant response turn.
    Assistant,
    /// Result returned from an executed tool.
    Tool,
}

impl std::fmt::Display for Role {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::System => write!(f, "system"),
            Self::User => write!(f, "user"),
            Self::Assistant => write!(f, "assistant"),
            Self::Tool => write!(f, "tool"),
        }
    }
}

/// A single message in a multi-turn conversation.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ChatMessage {
    /// Author role.
    pub role: Role,
    /// Message text payload.
    pub content: String,
    /// Optional tool name when `role == Role::Tool`.
    pub name: Option<String>,
}

impl ChatMessage {
    /// Creates a system message.
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: Role::System,
            content: content.into(),
            name: None,
        }
    }

    /// Creates a user message.
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: content.into(),
            name: None,
        }
    }

    /// Creates an assistant message.
    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: Role::Assistant,
            content: content.into(),
            name: None,
        }
    }

    /// Creates a tool result message.
    pub fn tool(name: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: Role::Tool,
            content: content.into(),
            name: Some(name.into()),
        }
    }

    /// Rough token estimate (~4 chars per token) for lightweight budget calculations.
    pub fn estimated_tokens(&self) -> usize {
        (self.content.len() / 4).max(1) + 4
    }
}

/// Decoding and sampling controls for LLM generation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GenerationConfig {
    /// Maximum number of new tokens to generate.
    pub max_tokens: usize,
    /// Sampling temperature (`0.0` = greedy/deterministic).
    pub temperature: f64,
    /// Nucleus sampling cumulative probability threshold (`0.0..=1.0`).
    pub top_p: f64,
    /// Repetition penalty (`1.0` = disabled).
    pub repeat_penalty: f32,
    /// Lookback window for repetition penalty.
    pub repeat_last_n: usize,
    /// Deterministic PRNG seed.
    pub seed: u64,
    /// Optional stop sequences terminating generation early.
    pub stop_sequences: Vec<String>,
    /// Whether this request may use the response cache.
    pub use_cache: bool,
}

impl Default for GenerationConfig {
    fn default() -> Self {
        Self {
            max_tokens: 256,
            temperature: 0.7,
            top_p: 0.9,
            repeat_penalty: 1.12,
            repeat_last_n: 64,
            seed: 42,
            stop_sequences: vec!["<|im_end|>".to_string(), "<|endoftext|>".to_string()],
            use_cache: true,
        }
    }
}

impl GenerationConfig {
    /// Deterministic greedy configuration ideal for tests and cache hits.
    pub fn deterministic(max_tokens: usize) -> Self {
        Self {
            max_tokens: max_tokens.max(1),
            temperature: 0.0,
            top_p: 1.0,
            repeat_penalty: 1.1,
            repeat_last_n: 64,
            seed: 42,
            stop_sequences: vec!["<|im_end|>".to_string(), "<|endoftext|>".to_string()],
            use_cache: true,
        }
    }

    /// Returns a safely clamped copy so permissive incoming caller values never cause NaN or panics.
    pub fn sanitized(&self) -> Self {
        let mut out = self.clone();
        out.max_tokens = out.max_tokens.clamp(1, 32_768);
        out.temperature = if out.temperature.is_finite() {
            out.temperature.clamp(0.0, 2.0)
        } else {
            0.7
        };
        out.top_p = if out.top_p.is_finite() {
            out.top_p.clamp(0.01, 1.0)
        } else {
            0.9
        };
        out.repeat_penalty = if out.repeat_penalty.is_finite() {
            out.repeat_penalty.clamp(0.5, 4.0)
        } else {
            1.1
        };
        out.repeat_last_n = out.repeat_last_n.min(4096);
        out
    }
}

/// Structured request sent to a `BaseLlm` or `BaseEngine`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GenerationRequest {
    /// Target model identifier (overrides active model if specified).
    pub model_id: Option<String>,
    /// Ordered conversation turns.
    pub messages: Vec<ChatMessage>,
    /// Sampling and stopping parameters.
    pub config: GenerationConfig,
}

impl GenerationRequest {
    /// Builds a request from conversation messages using default generation settings.
    pub fn new(messages: Vec<ChatMessage>) -> Self {
        Self {
            model_id: None,
            messages,
            config: GenerationConfig::default(),
        }
    }

    /// Attaches an explicit model identifier.
    pub fn with_model(mut self, model_id: impl Into<String>) -> Self {
        self.model_id = Some(model_id.into());
        self
    }

    /// Attaches a custom `GenerationConfig`.
    pub fn with_config(mut self, config: GenerationConfig) -> Self {
        self.config = config;
        self
    }
}

/// Reason generation terminated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinishReason {
    /// Hit natural EOS or configured stop sequence.
    Stop,
    /// Reached `max_tokens`.
    Length,
    /// Returned immediately from response cache.
    CacheHit,
    /// Model requested a tool invocation.
    ToolCall,
}

/// Token accounting for a single completion.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    /// Number of input prompt tokens.
    pub prompt_tokens: usize,
    /// Number of newly generated completion tokens.
    pub completion_tokens: usize,
    /// Total tokens processed.
    pub total_tokens: usize,
}

impl TokenUsage {
    /// Creates a `TokenUsage` computing `total_tokens`.
    pub fn new(prompt_tokens: usize, completion_tokens: usize) -> Self {
        Self {
            prompt_tokens,
            completion_tokens,
            total_tokens: prompt_tokens + completion_tokens,
        }
    }
}

/// Incremental token piece delivered during streaming generation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamChunk {
    /// Newly decoded text delta.
    pub delta: String,
    /// Zero-based generated token index.
    pub token_index: usize,
    /// `true` on the final chunk.
    pub is_final: bool,
}

/// Complete response returned by a `BaseLlm` or `BaseEngine`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GenerationResponse {
    /// Generated assistant text.
    pub content: String,
    /// Identifier of the model that produced the response.
    pub model_id: String,
    /// Where execution actually ran (local or cloud).
    pub target: ExecutionTarget,
    /// Termination reason.
    pub finish_reason: FinishReason,
    /// Token usage counts.
    pub usage: TokenUsage,
    /// Wall-clock generation latency in milliseconds.
    pub latency_ms: u64,
    /// Whether the result came from the local response cache.
    pub cached: bool,
}

/// Core abstract `BaseLlm` trait exposing high-level chat and completion operations.
#[async_trait]
pub trait BaseLlm: Send + Sync {
    /// Returns the currently active model specification.
    fn active_model(&self) -> ModelSpec;

    /// Switches the active model by ID.
    async fn set_model(&self, model_id: &str) -> Result<ModelSpec>;

    /// Executes a full chat generation request.
    async fn chat(&self, request: GenerationRequest) -> Result<GenerationResponse>;

    /// Executes a streaming chat generation request, invoking `on_chunk` for each decoded token.
    async fn chat_stream(
        &self,
        request: GenerationRequest,
        on_chunk: StreamCallback,
    ) -> Result<GenerationResponse>;

    /// Convenience single-prompt completion helper.
    async fn complete(&self, prompt: &str, config: GenerationConfig) -> Result<GenerationResponse> {
        let req = GenerationRequest::new(vec![ChatMessage::user(prompt)]).with_config(config);
        self.chat(req).await
    }
}

/// Generic conversational `Llm` composing a `ModelRegistry` with any `BaseEngine`.
pub struct Llm {
    engine: Arc<dyn BaseEngine>,
    registry: Arc<ModelRegistry>,
    active_model: RwLock<ModelSpec>,
}

impl Llm {
    /// Creates a new `Llm` using `initial_model_id` from `registry`.
    pub fn new(
        engine: Arc<dyn BaseEngine>,
        registry: Arc<ModelRegistry>,
        initial_model_id: &str,
    ) -> Result<Self> {
        let model = registry.get(initial_model_id)?;
        Ok(Self {
            engine,
            registry,
            active_model: RwLock::new(model.spec().clone()),
        })
    }

    /// Returns a handle to the underlying `BaseEngine`.
    pub fn engine(&self) -> Arc<dyn BaseEngine> {
        Arc::clone(&self.engine)
    }

    /// Returns a handle to the `ModelRegistry`.
    pub fn registry(&self) -> Arc<ModelRegistry> {
        Arc::clone(&self.registry)
    }

    fn resolve_spec(&self, request: &GenerationRequest) -> Result<ModelSpec> {
        if let Some(override_id) = &request.model_id {
            return Ok(self.registry.get(override_id)?.spec().clone());
        }
        let guard = self
            .active_model
            .read()
            .map_err(|_| Error::Engine("active model lock poisoned".to_string()))?;
        Ok(guard.clone())
    }
}

#[async_trait]
impl BaseLlm for Llm {
    fn active_model(&self) -> ModelSpec {
        self.active_model
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|_| ModelPresets::smollm2_135m_q4().into_spec())
    }

    async fn set_model(&self, model_id: &str) -> Result<ModelSpec> {
        let spec = self.registry.get(model_id)?.spec().clone();
        let mut guard = self
            .active_model
            .write()
            .map_err(|_| Error::Engine("active model lock poisoned".to_string()))?;
        *guard = spec.clone();
        Ok(spec)
    }

    async fn chat(&self, mut request: GenerationRequest) -> Result<GenerationResponse> {
        request.config = request.config.sanitized();
        let spec = self.resolve_spec(&request)?;
        self.engine.generate(&spec, &request, None).await
    }

    async fn chat_stream(
        &self,
        mut request: GenerationRequest,
        on_chunk: StreamCallback,
    ) -> Result<GenerationResponse> {
        request.config = request.config.sanitized();
        let spec = self.resolve_spec(&request)?;
        self.engine.generate(&spec, &request, Some(on_chunk)).await
    }
}
