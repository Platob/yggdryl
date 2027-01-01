//! Isolated tests for `yggdryl-cli` (`Shell`, slash command parser, and session interactions).

use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use tempfile::TempDir;

use yggdryl::agent::{Agent, CalculatorTool};
use yggdryl::cache::{BaseCache, DiskCache};
use yggdryl::config::{CacheConfig, OptimizationGoal};
use yggdryl::engine::{ExecutionTarget, StreamCallback};
use yggdryl::error::Result;
use yggdryl::llm::{
    BaseLlm, FinishReason, GenerationRequest, GenerationResponse, TokenUsage,
};
use yggdryl::model::{ModelRegistry, ModelSpec};
use yggdryl_cli::{Shell, ShellCommand, parse_command};

struct StaticLlm {
    registry: Arc<ModelRegistry>,
    active: RwLock<ModelSpec>,
}

impl StaticLlm {
    fn new(registry: Arc<ModelRegistry>, id: &str) -> Self {
        let spec = registry.get(id).expect("model").spec().clone();
        Self {
            registry,
            active: RwLock::new(spec),
        }
    }
}

#[async_trait]
impl BaseLlm for StaticLlm {
    fn active_model(&self) -> ModelSpec {
        self.active.read().unwrap().clone()
    }
    async fn set_model(&self, model_id: &str) -> Result<ModelSpec> {
        let spec = self.registry.get(model_id)?.spec().clone();
        *self.active.write().unwrap() = spec.clone();
        Ok(spec)
    }
    async fn chat(&self, request: GenerationRequest) -> Result<GenerationResponse> {
        let user = request
            .messages
            .last()
            .map(|m| m.content.as_str())
            .unwrap_or("");
        Ok(GenerationResponse {
            content: format!("shell-reply:{user}"),
            model_id: self.active_model().id,
            target: ExecutionTarget::LocalCpu,
            finish_reason: FinishReason::Stop,
            usage: TokenUsage::new(4, 3),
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

#[test]
fn slash_command_parser_recognizes_all_commands() {
    assert_eq!(parse_command("hello"), None);
    assert_eq!(parse_command("/help"), Some(ShellCommand::Help));
    assert_eq!(parse_command("/backends"), Some(ShellCommand::Backends));
    assert_eq!(
        parse_command("/model qwen2.5-0.5b-q4"),
        Some(ShellCommand::Model(Some("qwen2.5-0.5b-q4".to_string())))
    );
    assert_eq!(
        parse_command("/goal low_latency"),
        Some(ShellCommand::Goal(Some(OptimizationGoal::LowLatency)))
    );
    assert_eq!(
        parse_command("/cache clear"),
        Some(ShellCommand::Cache { clear: true })
    );
    assert_eq!(parse_command("/exit"), Some(ShellCommand::Exit));
}

#[tokio::test]
async fn shell_executes_slash_commands_and_chat_turns() {
    let tmp = TempDir::new().expect("tempdir");
    let mut cache_cfg = CacheConfig::default();
    cache_cfg.root_dir = tmp.path().to_path_buf();
    let cache: Arc<dyn BaseCache> = Arc::new(DiskCache::open(&cache_cfg).expect("cache"));
    let registry = Arc::new(ModelRegistry::with_presets());
    let llm = Arc::new(StaticLlm::new(Arc::clone(&registry), "smollm2-135m-q4"));
    let agent = Arc::new(
        Agent::new("yggdryl", llm, "System prompt", 2048).with_tool(Arc::new(CalculatorTool)),
    );

    let shell = Shell::new(agent, registry, cache, None);

    let help = shell.handle_line("/help", None).await.expect("help");
    assert!(help.text.contains("/models"));
    assert!(!help.should_exit);

    let models = shell.handle_line("/models", None).await.expect("models");
    assert!(models.text.contains("smollm2-135m-q4"));
    assert!(models.text.contains("aws-claude-haiku"));

    let tools = shell.handle_line("/tools", None).await.expect("tools");
    assert!(tools.text.contains("calculator"));

    let chat = shell.handle_line("hello agent", None).await.expect("chat");
    assert_eq!(chat.text, "shell-reply:hello agent");
    assert!(chat.footer.expect("footer").contains("smollm2-135m-q4"));

    let switch = shell
        .handle_line("/model qwen2.5-0.5b-q4", None)
        .await
        .expect("switch");
    assert!(switch.text.contains("qwen2.5-0.5b-q4"));

    let hist = shell.handle_line("/history", None).await.expect("history");
    assert!(hist.text.contains("hello agent"));

    let clear = shell.handle_line("/clear", None).await.expect("clear");
    assert!(clear.text.contains("cleared"));

    let exit = shell.handle_line("/exit", None).await.expect("exit");
    assert!(exit.should_exit);
}
