//! Isolated tests for `yggdryl-cli` (`Shell`, slash commands, completion/hints, and ergonomics).

use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use rustyline::completion::Completer;
use rustyline::hint::{Hint, Hinter};
use rustyline::history::DefaultHistory;
use rustyline::Context;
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
use yggdryl_cli::{Shell, ShellCommand, ShellHelper, parse_command, suggest_commands};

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
            content: format!("shell-reply[{}]:{user}", self.active_model().id),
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
fn slash_command_parser_recognizes_all_commands_and_suggests_typos() {
    assert_eq!(parse_command("hello"), None);
    assert_eq!(parse_command("/"), Some(ShellCommand::QuickMenu));
    assert_eq!(parse_command("/help"), Some(ShellCommand::Help(None)));
    assert_eq!(
        parse_command("/help model"),
        Some(ShellCommand::Help(Some("model".to_string())))
    );
    assert_eq!(parse_command("/guide"), Some(ShellCommand::Guide));
    assert_eq!(parse_command("/doctor"), Some(ShellCommand::Doctor));
    assert_eq!(parse_command("/retry"), Some(ShellCommand::Retry));
    assert_eq!(parse_command("/undo"), Some(ShellCommand::Undo));
    assert_eq!(
        parse_command("/finetune compact"),
        Some(ShellCommand::FineTune {
            base_model: None,
            preset: Some("compact".to_string()),
        })
    );
    assert_eq!(
        parse_command("/config set refinement.preset compact"),
        Some(ShellCommand::Config(Some(
            "set refinement.preset compact".to_string()
        )))
    );
    assert_eq!(parse_command("/compact"), Some(ShellCommand::Memory { compact: true }));
    assert_eq!(
        parse_command("/uri s3a://bucket/dir//file.gguf"),
        Some(ShellCommand::Uri(Some(
            "s3a://bucket/dir//file.gguf".to_string()
        )))
    );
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

    // Typo suggestion ("Did you mean ...?")
    let suggestions = suggest_commands("modle");
    assert!(suggestions.contains(&"model"));
    match parse_command("/modle") {
        Some(ShellCommand::Unknown(msg)) => assert!(msg.contains("Did you mean")),
        other => panic!("expected Unknown with typo hint, got {other:?}"),
    }
}

#[test]
fn shell_helper_completes_commands_models_goals_and_provides_ghost_hints() {
    let registry = Arc::new(ModelRegistry::with_presets());
    let helper = ShellHelper::new(registry, false);
    let history = DefaultHistory::new();
    let ctx = Context::new(&history);

    // Command Tab completion
    let (start, pairs) = helper.complete("/mod", 4, &ctx).expect("complete /mod");
    assert_eq!(start, 0);
    assert!(pairs.iter().any(|p| p.replacement == "/model "));
    assert!(pairs.iter().any(|p| p.replacement == "/models"));

    // Dynamic model Tab completion
    let (start, pairs) = helper
        .complete("/model q", 8, &ctx)
        .expect("complete /model q");
    assert_eq!(start, 7);
    assert!(pairs.iter().any(|p| p.replacement == "qwen2.5-0.5b-q4"));

    // Dynamic goal Tab completion
    let (_, pairs) = helper
        .complete("/goal low_", 10, &ctx)
        .expect("complete /goal low_");
    assert!(pairs.iter().any(|p| p.replacement == "low_latency"));
    assert!(pairs.iter().any(|p| p.replacement == "low_cost"));

    // Second-token `/config set <CONFIG_KEY>` completion
    let (_, cfg_pairs) = helper
        .complete("/config set ref", 15, &ctx)
        .expect("complete /config set ref");
    assert!(cfg_pairs.iter().any(|p| p.replacement == "refinement.preset"));
    assert!(cfg_pairs.iter().any(|p| p.replacement == "refinement.quant_bits"));

    // Inline ghost hints
    let hint = helper.hint("/mod", 4, &ctx).expect("hint /mod");
    assert!(hint.display().starts_with("el"));
    let hint_goal = helper.hint("/goal low_l", 11, &ctx).expect("hint /goal");
    assert_eq!(hint_goal.completion(), Some("atency"));
}

#[tokio::test]
async fn shell_executes_slash_commands_guided_flows_and_chat_turns() {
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

    // Quick menu on bare `/`
    let quick = shell.handle_line("/", None).await.expect("quick menu");
    assert!(quick.text.contains("Quick Commands"));
    assert!(quick.text.contains("/guide"));

    // Categorized `/help` & focused `/help model`
    let help = shell.handle_line("/help", None).await.expect("help");
    assert!(help.text.contains("Chat & Session"));
    assert!(help.text.contains("Models & Routing"));
    assert!(help.text.contains("/models"));
    assert!(!help.should_exit);

    let help_model = shell
        .handle_line("/help model", None)
        .await
        .expect("help model");
    assert!(help_model.text.contains("Command /model"));
    assert!(help_model.text.contains("Example"));

    // Guided tour & doctor
    let guide = shell.handle_line("/guide", None).await.expect("guide");
    assert!(guide.text.contains("Guided Quick-Start"));
    let doctor = shell.handle_line("/doctor", None).await.expect("doctor");
    assert!(doctor.text.contains("System Doctor"));

    // Live URI inspector inside shell
    let uri_out = shell
        .handle_line("/uri s3a://ygg-models/gguf//smol.gguf?b=2&a=1", None)
        .await
        .expect("uri");
    assert!(uri_out.text.contains("s3://ygg-models/gguf/smol.gguf?a=1&b=2"));
    assert!(uri_out.text.contains("arn:aws:s3:::ygg-models/gguf/smol.gguf"));

    let models = shell.handle_line("/models", None).await.expect("models");
    assert!(models.text.contains("smollm2-135m-q4"));
    assert!(models.text.contains("aws-claude-haiku"));

    let tools = shell.handle_line("/tools", None).await.expect("tools");
    assert!(tools.text.contains("calculator"));

    // Chat turn + dynamic prompt check
    let chat = shell.handle_line("hello agent", None).await.expect("chat");
    assert_eq!(chat.text, "shell-reply[smollm2-135m-q4]:hello agent");
    assert!(chat.footer.expect("footer").contains("smollm2-135m-q4"));
    assert!(shell.prompt_string().await.contains("smollm2-135m-q4"));

    // Fuzzy prefix model switching (`/model qwen`) + `/retry`
    let switch = shell.handle_line("/model qwen", None).await.expect("switch");
    assert!(switch.text.contains("qwen2.5-0.5b-q4"));

    let retried = shell.handle_line("/retry", None).await.expect("retry");
    assert_eq!(retried.text, "shell-reply[qwen2.5-0.5b-q4]:hello agent");
    // `/retry` replaced the last turn cleanly (no duplicate turns in history!)
    let hist_after_retry = shell.handle_line("/history", None).await.expect("hist");
    assert!(hist_after_retry.text.contains("2 msgs"));

    // Unified `/config` inspection & live dot-key editing
    let cfg_show = shell.handle_line("/config", None).await.expect("config");
    assert!(cfg_show.text.contains("Unified Core Configuration"));
    assert!(cfg_show.text.contains("Refinement"));
    let cfg_set = shell
        .handle_line("/config set refinement.preset compact", None)
        .await
        .expect("config set");
    assert!(cfg_set.text.contains("compact"));

    // Live generation tuning (`/tune`)
    let tune_info = shell.handle_line("/tune", None).await.expect("tune");
    assert!(tune_info.text.contains("Temperature"));
    let tune_prec = shell
        .handle_line("/tune precise", None)
        .await
        .expect("tune precise");
    assert!(tune_prec.text.contains("0.10"));
    let tune_toks = shell
        .handle_line("/tune tokens 512", None)
        .await
        .expect("tune tokens");
    assert!(tune_toks.text.contains("512"));

    // 1-based numbered model switching (`/model 1`)
    let num_switch = shell.handle_line("/model 1", None).await.expect("model 1");
    assert!(num_switch.text.contains("Switched model for agent"));

    // `/undo` removes the last turn cleanly
    let undone = shell.handle_line("/undo", None).await.expect("undo");
    assert!(undone.text.contains("Removed last turn"));
    let empty_hist = shell.handle_line("/history", None).await.expect("empty hist");
    assert!(empty_hist.text.contains("empty"));

    let clear = shell.handle_line("/clear", None).await.expect("clear");
    assert!(clear.text.contains("cleared"));

    let exit = shell.handle_line("/exit", None).await.expect("exit");
    assert!(exit.should_exit);
}

#[tokio::test]
async fn shell_supports_unified_agents_fork_templates_nested_child_crud_auto_stats_and_reflections() {
    // Parser coverage for unified Agent-first commands
    assert_eq!(parse_command("/agents"), Some(ShellCommand::Agents));
    assert_eq!(
        parse_command("/agent fork my-branch"),
        Some(ShellCommand::Agent(Some("fork my-branch".to_string())))
    );
    assert_eq!(
        parse_command("/use smollm2-135m-q4"),
        Some(ShellCommand::Agent(Some("smollm2-135m-q4".to_string())))
    );
    assert_eq!(
        parse_command("/agent route Fix BaseURI hash"),
        Some(ShellCommand::Agent(Some(
            "route Fix BaseURI hash".to_string()
        )))
    );
    assert_eq!(
        parse_command("/auto on"),
        Some(ShellCommand::Auto(Some("on".to_string())))
    );
    assert_eq!(parse_command("/stats"), Some(ShellCommand::Stats));
    assert_eq!(
        parse_command("/reflections 5"),
        Some(ShellCommand::Reflections(Some(5)))
    );
    assert_eq!(
        parse_command("/consolidate smollm2-135m-q4"),
        Some(ShellCommand::Consolidate(Some(
            "smollm2-135m-q4".to_string()
        )))
    );
    assert_eq!(
        parse_command("/benchmark smollm2-135m-q4 yggdryl-local-q4"),
        Some(ShellCommand::Benchmark {
            base_model: Some("smollm2-135m-q4".to_string()),
            refined_model: Some("yggdryl-local-q4".to_string()),
        })
    );

    // Tab completion coverage
    let registry = Arc::new(ModelRegistry::with_presets());
    let helper = ShellHelper::new(registry, false);
    let history = DefaultHistory::new();
    let ctx = Context::new(&history);
    let (_, ag_pairs) = helper.complete("/agent f", 8, &ctx).expect("complete /agent f");
    assert!(ag_pairs.iter().any(|p| p.replacement == "fork"));
    let (_, ch_pairs) = helper
        .complete("/agent child c", 14, &ctx)
        .expect("complete /agent child c");
    assert!(ch_pairs.iter().any(|p| p.replacement == "create"));
    let (_, auto_pairs) = helper.complete("/auto o", 7, &ctx).expect("complete /auto");
    assert!(auto_pairs.iter().any(|p| p.replacement == "on"));

    // Live Runtime-backed shell flow using an isolated temp cache root
    let tmp = TempDir::new().expect("tempdir");
    let mut cfg = yggdryl::config::Config::default();
    cfg.cache.root_dir = tmp.path().to_path_buf();
    let runtime = yggdryl::Runtime::build(cfg, None).expect("runtime");
    let shell = Shell::from_runtime(runtime).with_theme(yggdryl_cli::Theme::plain());

    // Every model has a default Agent listed by `/agents`
    let list = shell.handle_line("/agents", None).await.expect("agents");
    assert!(list.text.contains("Unified Agents"));
    assert!(list.text.contains("smollm2-135m-q4"));

    // Active agent exposes its generic URI location & name
    let info = shell.handle_line("/agent", None).await.expect("agent info");
    assert!(info.text.contains("Active Unified Agent"));
    assert!(info.text.contains("file://"));

    // Toggle /auto on -> prompt badge reflects AUTO
    let auto_on = shell.handle_line("/auto on", None).await.expect("auto on");
    assert!(auto_on.text.contains("Autonomous mode ENABLED"));
    assert!(shell.prompt_string().await.contains("AUTO"));
    let auto_off = shell.handle_line("/auto off", None).await.expect("auto off");
    assert!(auto_off.text.contains("Guided mode ENABLED"));

    // Inspect recursive nested inner-agent tree, route, CRUD & optimize
    let tree = shell.handle_line("/agent tree", None).await.expect("tree");
    assert!(tree.text.contains("Recursive Nested Agent Tree"));
    assert!(tree.text.contains("rust_uri"));

    let route = shell
        .handle_line("/agent route Fix BaseURI hash", None)
        .await
        .expect("route");
    assert!(route.text.contains("rust_uri"));
    assert!(route.text.contains("coding -> rust_uri"));

    let child_create = shell
        .handle_line("/agent child create sql_bot coding sql parquet", None)
        .await
        .expect("child create");
    assert!(child_create.text.contains("Created nested inner agent"));
    let child_upd = shell
        .handle_line("/agent child update sql_bot topic Arrow SQL Specialist", None)
        .await
        .expect("child update");
    assert!(child_upd.text.contains("Arrow SQL Specialist"));
    let child_del = shell
        .handle_line("/agent child delete sql_bot", None)
        .await
        .expect("child delete");
    assert!(child_del.text.contains("Deleted nested inner agent"));

    let opt = shell
        .handle_line("/agent optimize", None)
        .await
        .expect("optimize");
    assert!(opt.text.contains("Optimization Complete"));

    // Create, template, fork, replicate & delete custom agents
    let custom_dir = tmp.path().join("my-custom-agent");
    let created = shell
        .handle_line(&format!("/agent new {}", custom_dir.display()), None)
        .await
        .expect("agent new");
    assert!(created.text.contains("my-custom-agent"));

    let tpl = shell
        .handle_line("/agent template rust-tpl", None)
        .await
        .expect("template");
    assert!(tpl.text.contains("reusable template agent"));

    let forked = shell
        .handle_line("/agent fork rust-branch rust-tpl", None)
        .await
        .expect("fork");
    assert!(forked.text.contains("Forked & activated agent"));

    let rep = shell
        .handle_line("/agent replicate", None)
        .await
        .expect("replicate");
    assert!(rep.text.contains("Self-replicated agent"));

    let refs = shell
        .handle_line("/reflections 10", None)
        .await
        .expect("reflections");
    assert!(refs.text.contains("@A2A|1|REP|"));

    let stats = shell.handle_line("/stats", None).await.expect("stats");
    assert!(stats.text.contains("Sim Haiku"));
    assert!(stats.text.contains("Sim Sonnet"));

    // Clean up custom test agents so user's ~/.cache/yggdryl/agents stays spotless!
    let _ = shell.handle_line("/agent smollm2-135m-q4", None).await;
    let _ = shell.handle_line("/agent delete my-custom-agent", None).await;
    let _ = shell.handle_line("/agent delete rust-branch-r1", None).await;
    let _ = shell.handle_line("/agent delete rust-branch", None).await;
    let _ = shell.handle_line("/agent delete rust-tpl", None).await;
}
