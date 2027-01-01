//! Generic `Agent` implementing `BaseAgent` with multi-turn memory, context compaction, and tool execution.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::Instant;

use async_trait::async_trait;
use serde_json::Value;

use crate::agent::{
    AgentAction, AgentContext, AgentResponse, AgentState, BaseAgent, BaseTool, ToolCall, ToolResult,
};
use crate::engine::StreamCallback;
use crate::error::Result;
use crate::llm::{BaseLlm, ChatMessage, GenerationConfig, GenerationRequest, TokenUsage};

/// Primary generic `Agent` managing conversation memory, compaction, and tool execution.
pub struct Agent {
    name: String,
    session_id: String,
    llm: Arc<dyn BaseLlm>,
    tools: HashMap<String, Arc<dyn BaseTool>>,
    generation_config: RwLock<GenerationConfig>,
    system_prompt: tokio::sync::RwLock<String>,
    history: tokio::sync::RwLock<Vec<ChatMessage>>,
    state: RwLock<AgentState>,
    max_context_tokens: usize,
    max_tool_steps: usize,
}

impl Agent {
    /// Creates a new `Agent` backed by `llm`.
    pub fn new(
        name: impl Into<String>,
        llm: Arc<dyn BaseLlm>,
        system_prompt: impl Into<String>,
        max_context_tokens: usize,
    ) -> Self {
        Self {
            name: name.into(),
            session_id: uuid::Uuid::new_v4().to_string(),
            llm,
            tools: HashMap::new(),
            generation_config: RwLock::new(GenerationConfig::default()),
            system_prompt: tokio::sync::RwLock::new(system_prompt.into()),
            history: tokio::sync::RwLock::new(Vec::new()),
            state: RwLock::new(AgentState::Idle),
            max_context_tokens: max_context_tokens.max(256),
            max_tool_steps: 3,
        }
    }

    /// Registers a `BaseTool` that the agent may invoke autonomously.
    pub fn with_tool(mut self, tool: Arc<dyn BaseTool>) -> Self {
        self.tools.insert(tool.name().to_string(), tool);
        self
    }

    /// Sets the default `GenerationConfig` used for LLM turns.
    pub fn with_generation_config(self, config: GenerationConfig) -> Self {
        if let Ok(mut guard) = self.generation_config.write() {
            *guard = config;
        }
        self
    }

    /// Updates the agent's generation config at runtime.
    pub fn set_generation_config(&self, config: GenerationConfig) {
        if let Ok(mut guard) = self.generation_config.write() {
            *guard = config;
        }
    }

    /// Parses an optional structured tool call (`TOOL_CALL: {"name": "...", "arguments": {...}}`).
    pub fn parse_tool_call(text: &str) -> Option<ToolCall> {
        let marker = "TOOL_CALL:";
        let idx = text.find(marker)?;
        let json_slice = text[idx + marker.len()..].trim();
        let end = find_json_object_end(json_slice)?;
        serde_json::from_str::<ToolCall>(&json_slice[..=end]).ok()
    }

    /// Directly executes a registered tool by name.
    pub async fn invoke_tool(&self, name: &str, arguments: Value) -> Result<ToolResult> {
        let Some(tool) = self.tools.get(name) else {
            return Ok(ToolResult {
                name: name.to_string(),
                success: false,
                output: format!("unknown tool '{name}'"),
            });
        };
        tool.execute(arguments).await
    }

    fn set_state(&self, new_state: AgentState) {
        if let Ok(mut guard) = self.state.write() {
            *guard = new_state;
        }
    }

    async fn compact_if_needed(&self, sys_tokens: usize) {
        let mut hist = self.history.write().await;
        let budget = self.max_context_tokens.saturating_sub(sys_tokens).max(128);
        let mut total: usize = hist.iter().map(ChatMessage::estimated_tokens).sum();

        if total <= budget {
            return;
        }

        self.set_state(AgentState::Compacting);
        while total > budget && hist.len() > 2 {
            let removed = hist.remove(0);
            total = total.saturating_sub(removed.estimated_tokens());
        }
    }

    async fn run_turn(
        &self,
        user_input: &str,
        on_chunk: Option<StreamCallback>,
    ) -> Result<AgentResponse> {
        let started = Instant::now();
        {
            let mut hist = self.history.write().await;
            hist.push(ChatMessage::user(user_input));
        }

        let sys_prompt = self.system_prompt.read().await.clone();
        self.compact_if_needed(ChatMessage::system(&sys_prompt).estimated_tokens())
            .await;

        let gen_cfg = self
            .generation_config
            .read()
            .map(|g| g.clone())
            .unwrap_or_default();

        let mut total_usage = TokenUsage::default();
        let mut collected_tool_results: Vec<ToolResult> = Vec::new();
        let mut step = 0usize;

        loop {
            self.set_state(AgentState::Thinking);
            let messages = {
                let hist = self.history.read().await;
                let mut msgs = Vec::with_capacity(hist.len() + 1);
                if !sys_prompt.is_empty() {
                    msgs.push(ChatMessage::system(sys_prompt.clone()));
                }
                msgs.extend(hist.iter().cloned());
                msgs
            };

            let req = GenerationRequest::new(messages).with_config(gen_cfg.clone());
            let resp = match &on_chunk {
                Some(cb) => self.llm.chat_stream(req, Arc::clone(cb)).await?,
                None => self.llm.chat(req).await?,
            };

            total_usage.prompt_tokens += resp.usage.prompt_tokens;
            total_usage.completion_tokens += resp.usage.completion_tokens;
            total_usage.total_tokens += resp.usage.total_tokens;

            if step < self.max_tool_steps {
                if let Some(call) = Self::parse_tool_call(&resp.content) {
                    self.set_state(AgentState::ExecutingTool);
                    let result = self.invoke_tool(&call.name, call.arguments).await?;
                    {
                        let mut hist = self.history.write().await;
                        hist.push(ChatMessage::assistant(resp.content.clone()));
                        hist.push(ChatMessage::tool(
                            result.name.clone(),
                            result.output.clone(),
                        ));
                    }
                    collected_tool_results.push(result);
                    step += 1;
                    continue;
                }
            }

            {
                let mut hist = self.history.write().await;
                hist.push(ChatMessage::assistant(resp.content.clone()));
            }
            self.set_state(AgentState::Idle);

            let action = if collected_tool_results.is_empty() {
                AgentAction::Respond {
                    content: resp.content.clone(),
                }
            } else {
                AgentAction::UsedTools {
                    results: collected_tool_results,
                    final_content: resp.content.clone(),
                }
            };

            return Ok(AgentResponse {
                content: resp.content,
                action,
                model_id: resp.model_id,
                target: resp.target,
                usage: total_usage,
                latency_ms: started.elapsed().as_millis() as u64,
                cached: resp.cached,
            });
        }
    }
}

fn find_json_object_end(s: &str) -> Option<usize> {
    let mut depth = 0i32;
    let mut in_string = false;
    let mut escaped = false;

    for (idx, ch) in s.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(idx);
                }
            }
            _ => {}
        }
    }
    None
}

#[async_trait]
impl BaseAgent for Agent {
    fn name(&self) -> &str {
        &self.name
    }

    fn state(&self) -> AgentState {
        self.state.read().map(|s| *s).unwrap_or(AgentState::Idle)
    }

    async fn context(&self) -> AgentContext {
        let sys = self.system_prompt.read().await.clone();
        let hist = self.history.read().await;
        let est_tokens: usize = ChatMessage::system(&sys).estimated_tokens()
            + hist.iter().map(ChatMessage::estimated_tokens).sum::<usize>();

        AgentContext {
            session_id: self.session_id.clone(),
            system_prompt: sys,
            model_id: self.llm.active_model().id,
            message_count: hist.len(),
            estimated_tokens: est_tokens,
            max_context_tokens: self.max_context_tokens,
        }
    }

    async fn set_system_prompt(&self, prompt: String) {
        *self.system_prompt.write().await = prompt;
    }

    async fn set_model(&self, model_id: &str) -> Result<String> {
        let spec = self.llm.set_model(model_id).await?;
        Ok(spec.id)
    }

    async fn history(&self) -> Vec<ChatMessage> {
        self.history.read().await.clone()
    }

    async fn clear_history(&self) {
        self.history.write().await.clear();
    }

    fn available_tools(&self) -> Vec<(String, String)> {
        let mut items: Vec<(String, String)> = self
            .tools
            .values()
            .map(|t| (t.name().to_string(), t.description().to_string()))
            .collect();
        items.sort_by(|a, b| a.0.cmp(&b.0));
        items
    }

    async fn respond(&self, user_input: &str) -> Result<AgentResponse> {
        self.run_turn(user_input, None).await
    }

    async fn respond_stream(
        &self,
        user_input: &str,
        on_chunk: StreamCallback,
    ) -> Result<AgentResponse> {
        self.run_turn(user_input, Some(on_chunk)).await
    }
}
