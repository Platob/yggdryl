//! Isolated tests for `yggdryl::agent` (`Agent` memory, compaction, and tool execution).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;

use yggdryl::agent::{Agent, AgentAction, AgentState, BaseAgent, CalculatorTool};
use yggdryl::engine::{ExecutionTarget, StreamCallback};
use yggdryl::error::Result;
use yggdryl::llm::{
    BaseLlm, FinishReason, GenerationRequest, GenerationResponse, Role, TokenUsage,
};
use yggdryl::model::{ModelPresets, ModelSpec};

struct ToolTriggeringLlm {
    turn: AtomicUsize,
}

#[async_trait]
impl BaseLlm for ToolTriggeringLlm {
    fn active_model(&self) -> ModelSpec {
        ModelPresets::smollm2_135m_q4().into_spec()
    }
    async fn set_model(&self, _model_id: &str) -> Result<ModelSpec> {
        Ok(self.active_model())
    }
    async fn chat(&self, request: GenerationRequest) -> Result<GenerationResponse> {
        let count = self.turn.fetch_add(1, Ordering::SeqCst);
        let content = if count == 0 {
            r#"Let me compute that. TOOL_CALL: {"name": "calculator", "arguments": {"expression": "(6 * 7) + 10"}}"#.to_string()
        } else {
            let tool_msg = request
                .messages
                .iter()
                .rev()
                .find(|m| m.role == Role::Tool)
                .map(|m| m.content.clone())
                .unwrap_or_default();
            format!("The answer is {tool_msg}.")
        };

        Ok(GenerationResponse {
            content,
            model_id: "smollm2-135m-q4".to_string(),
            target: ExecutionTarget::LocalCpu,
            finish_reason: FinishReason::Stop,
            usage: TokenUsage::new(10, 8),
            latency_ms: 1,
            cached: false,
        })
    }
    async fn chat_stream(
        &self,
        request: GenerationRequest,
        _on_chunk: StreamCallback,
    ) -> Result<GenerationResponse> {
        self.chat(request).await
    }
}

#[tokio::test]
async fn agent_executes_tool_call_loop_and_synthesizes_answer() {
    let llm = Arc::new(ToolTriggeringLlm {
        turn: AtomicUsize::new(0),
    });
    let agent = Agent::new("yggdryl-test", llm, "You are helpful.", 2048)
        .with_tool(Arc::new(CalculatorTool));

    assert_eq!(agent.state(), AgentState::Idle);
    assert_eq!(agent.available_tools().len(), 1);

    let resp = agent.respond("What is (6 * 7) + 10?").await.expect("respond");
    assert_eq!(resp.content, "The answer is 52.");
    assert_eq!(agent.state(), AgentState::Idle);

    match resp.action {
        AgentAction::UsedTools { results, .. } => {
            assert_eq!(results.len(), 1);
            assert!(results[0].success);
            assert_eq!(results[0].name, "calculator");
            assert_eq!(results[0].output, "52");
        }
        other => panic!("expected UsedTools action, got {other:?}"),
    }
}

#[tokio::test]
async fn agent_compacts_history_when_budget_is_exceeded() {
    let llm = Arc::new(ToolTriggeringLlm {
        turn: AtomicUsize::new(10),
    });
    let agent = Agent::new("yggdryl-compact", llm, "Sys", 256);

    for i in 0..20 {
        let long_input = format!("Turn {i}: {}", "alpha beta gamma delta ".repeat(15));
        let _ = agent.respond(&long_input).await.expect("turn");
    }

    let ctx = agent.context().await;
    assert!(
        ctx.message_count < 40,
        "history must be compacted when token budget is exceeded (got {} msgs)",
        ctx.message_count
    );

    agent.clear_history().await;
    assert!(agent.history().await.is_empty());
}
