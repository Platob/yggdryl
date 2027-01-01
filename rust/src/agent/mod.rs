//! Agent & Tool abstractions (`BaseAgent`, `BaseTool`), concrete `Agent`, and built-in tools.

pub mod agent;
pub mod moe;
pub mod self_improve;
pub mod tools;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::engine::{ExecutionTarget, StreamCallback};
use crate::error::Result;
use crate::llm::{ChatMessage, TokenUsage};

pub use agent::Agent;
pub use moe::{ExpertDecision, ExpertProfile, ExpertSnapshot, ExpertTelemetry, MoeRouter};
pub use self_improve::{
    PROJECT_MODEL_ID, QuantBits, RefinedModelManifest, RefinedTensor, RefinementConfig,
    RefinementPreset, RefinementReport, SelfImprover, YggdrylProjectProfile,
};
pub use tools::{CacheStatsTool, CalculatorTool, ListDirTool, ReadFileTool, SystemInfoTool};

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

/// Context snapshot describing an agent's session state.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentContext {
    /// Unique session identifier.
    pub session_id: String,
    /// Active system prompt.
    pub system_prompt: String,
    /// Active model identifier.
    pub model_id: String,
    /// Number of messages currently in memory.
    pub message_count: usize,
    /// Estimated tokens currently occupying context memory.
    pub estimated_tokens: usize,
    /// Maximum token budget before automatic context compaction.
    pub max_context_tokens: usize,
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

/// Core abstract `BaseAgent` trait governing multi-turn conversation, memory, and tool use.
#[async_trait]
pub trait BaseAgent: Send + Sync {
    /// Agent name.
    fn name(&self) -> &str;

    /// Current execution state.
    fn state(&self) -> AgentState;

    /// Snapshot of current session context.
    async fn context(&self) -> AgentContext;

    /// Updates the system prompt.
    async fn set_system_prompt(&self, prompt: String);

    /// Switches the active model used by the agent.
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

    /// Processes a user input turn and returns an `AgentResponse`.
    async fn respond(&self, user_input: &str) -> Result<AgentResponse>;

    /// Processes a user input turn while streaming tokens to `on_chunk`.
    async fn respond_stream(
        &self,
        user_input: &str,
        on_chunk: StreamCallback,
    ) -> Result<AgentResponse>;
}
