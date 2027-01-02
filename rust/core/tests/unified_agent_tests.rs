//! Isolated core tests for the unified Engine / Agents / Models architecture:
//! - URI-addressed Agents (URI as unique ID & folder location; `uri.file_name()` as name),
//! - Automatic Default Agent per registered Model (raw & rewritten),
//! - Unified Session-as-Agent persistence, recovery, Fork/Copy/Template with prebuilt Arrow IPC memory, & GC,
//! - Recursive nested inner Agents (CRUD: create/read/update/delete, deep routing, hierarchy optimization),
//! - Compact `@A2A` protocol, `ReflectionHub`, `SessionStats` simulated pricing, `SelfCritic`, and `AgentMode`.

use std::sync::Arc;

use async_trait::async_trait;
use tempfile::TempDir;

use yggdryl::agent::{
    A2AMessage, A2AOp, AgentChildUpdate, AgentKind, AgentManager, AgentMode, BaseAgent, MoeRouter,
    PromptOptimizer, ReflectionHub, ReflectionKind, SelfCritic, SelfImprover,
};
use yggdryl::engine::{
    BaseEngine, EngineKind, EngineMetrics, EngineStatus, ExecutionTarget, LoadedModel,
    StreamCallback,
};
use yggdryl::error::Result;
use yggdryl::hardware::{AcceleratorKind, ComputeTier, HardwareProfile, StaticProbe};
use yggdryl::llm::{
    FinishReason, GenerationConfig, GenerationRequest, GenerationResponse, ModelPricing,
    SessionStats, TokenUsage,
};
use yggdryl::memory::{ArrowMemoryConfig, ArrowMemoryStore, ContextCategory, DramConfig, DramPool};
use yggdryl::model::{ModelArtifact, ModelRegistry, ModelSpec};
use yggdryl::source::SourceRouter;
use yggdryl::uri::{BaseURI, Lrl, URI};

struct EchoEngine;

#[async_trait]
impl BaseEngine for EchoEngine {
    fn name(&self) -> &str {
        "echo-engine"
    }
    fn kind(&self) -> EngineKind {
        EngineKind::Local
    }
    fn status(&self) -> EngineStatus {
        EngineStatus::Ready
    }
    fn supports_model(&self, _spec: &ModelSpec) -> bool {
        true
    }
    async fn load_model(&self, artifact: &ModelArtifact) -> Result<LoadedModel> {
        Ok(LoadedModel {
            model_id: artifact.spec.id.clone(),
            target: ExecutionTarget::LocalCpu,
            memory_bytes: artifact.spec.estimated_memory_bytes(),
            threads: 4,
        })
    }
    async fn unload_model(&self, _model_id: &str) -> Result<()> {
        Ok(())
    }
    async fn loaded_models(&self) -> Vec<LoadedModel> {
        Vec::new()
    }
    async fn generate(
        &self,
        spec: &ModelSpec,
        request: &GenerationRequest,
        _on_chunk: Option<StreamCallback>,
    ) -> Result<GenerationResponse> {
        let last = request
            .messages
            .last()
            .map(|m| m.content.as_str())
            .unwrap_or("");
        Ok(GenerationResponse {
            content: format!("verified[{}]: {last}", spec.id),
            model_id: spec.id.clone(),
            target: ExecutionTarget::LocalCpu,
            finish_reason: FinishReason::Stop,
            usage: TokenUsage::new(14, 9),
            latency_ms: 12,
            cached: false,
        })
    }
    fn metrics(&self) -> EngineMetrics {
        EngineMetrics::default()
    }
}

fn build_test_manager(tmp: &TempDir) -> Arc<AgentManager> {
    let probe = Arc::new(StaticProbe::new(HardwareProfile {
        os: "windows".to_string(),
        arch: "x86_64".to_string(),
        cpu_brand: "TestCPU".to_string(),
        physical_cores: 8,
        logical_cores: 16,
        total_memory_bytes: 16 * 1024 * 1024 * 1024,
        available_memory_bytes: 12 * 1024 * 1024 * 1024,
        accelerator: AcceleratorKind::CpuOnly,
        gpu_vram_bytes: None,
        tier: ComputeTier::Laptop,
    }));
    let registry = Arc::new(ModelRegistry::with_presets());
    let dram_cfg = DramConfig {
        dram_dir: tmp.path().join("dram"),
        ..Default::default()
    };
    let dram = Arc::new(DramPool::open(dram_cfg, probe.clone()).expect("dram"));
    let global_mem = Arc::new(
        ArrowMemoryStore::open_sync(
            URI::from(Lrl::from_path(&tmp.path().join("global.arrow"))),
            ArrowMemoryConfig::default(),
            Some(Arc::clone(&dram)),
        )
        .expect("mem"),
    );
    let moe = Arc::new(MoeRouter::with_defaults());
    let improver = Arc::new(SelfImprover::new(global_mem, Arc::clone(&registry)));
    let source = Arc::new(SourceRouter::new(vec![]));
    let hub = Arc::new(ReflectionHub::default());
    let root_uri = URI::from(Lrl::from_path(&tmp.path().join("agents")));

    Arc::new(
        AgentManager::open(
            root_uri,
            Arc::new(EchoEngine),
            registry,
            probe,
            dram,
            moe,
            improver,
            source,
            hub,
            ArrowMemoryConfig::default(),
            GenerationConfig::default(),
            "You are Yggdryl, concise and precise.".to_string(),
            2048,
            vec![],
            "smollm2-135m-q4",
        )
        .expect("manager"),
    )
}

#[tokio::test]
async fn default_agents_exist_for_every_model_and_uri_drives_name_and_location() {
    let tmp = TempDir::new().expect("tempdir");
    let mgr = build_test_manager(&tmp);

    // Every preset model automatically gets a default Agent!
    let list = mgr.list_agents().await;
    assert!(list.iter().any(|a| a.name == "smollm2-135m-q4" && a.kind == AgentKind::ModelDefault));
    assert!(list.iter().any(|a| a.name == "qwen2.5-0.5b-q4" && a.kind == AgentKind::ModelDefault));
    assert!(list.iter().any(|a| a.name == "aws-claude-haiku" && a.kind == AgentKind::ModelDefault));

    // Active agent URI points directly at its folder & `uri.file_name()` IS its name!
    let active = mgr.active();
    assert_eq!(active.name(), active.uri().file_name().unwrap());
    assert!(active.uri().canonical_string().ends_with("/agents/smollm2-135m-q4"));

    // Create a custom agent (replaces creating a session) at an explicit custom folder URI!
    let custom_folder = tmp.path().join("custom_workspaces").join("rust-lab");
    let custom_uri = URI::from(Lrl::from_path(&custom_folder));
    let created = mgr
        .create_agent(&custom_uri.to_string(), Some("smollm2-135m-q4"), None, AgentKind::Custom)
        .await
        .expect("create custom agent");
    assert_eq!(created.name(), "rust-lab");
    assert_eq!(created.uri().file_name().as_deref(), Some("rust-lab"));
    assert!(custom_folder.join("agent.json").exists());
}

#[tokio::test]
async fn agent_fork_and_template_copy_prebuilt_arrow_memory_history_and_nested_children() {
    let tmp = TempDir::new().expect("tempdir");
    let mgr = build_test_manager(&tmp);

    // Create a template agent, run a turn so it builds history + Arrow IPC memory!
    let tpl = mgr
        .create_agent("rust-template", Some("smollm2-135m-q4"), None, AgentKind::Template)
        .await
        .expect("template");
    let _ = tpl.respond("Explain BaseURI canonical hashing in Rust").await.expect("turn");
    tpl.save().await.expect("save tpl");
    assert!(!tpl.history().await.is_empty());
    assert!(tpl.memory_store().unwrap().stats().total_records >= 1);

    // Fork the template into a brand-new working agent — must copy history, Arrow IPC memory & children!
    let forked = mgr
        .fork_agent(Some("rust-template"), "rust-feature-branch", AgentKind::Custom)
        .await
        .expect("fork");
    assert_eq!(forked.name(), "rust-feature-branch");
    assert_eq!(forked.kind(), AgentKind::Custom);
    assert_eq!(forked.history().await.len(), tpl.history().await.len());
    assert_eq!(
        forked.memory_store().unwrap().stats().total_records,
        tpl.memory_store().unwrap().stats().total_records
    );
    assert!(!forked.children().is_empty());
    assert_ne!(forked.uri().canonical_string(), tpl.uri().canonical_string());

    // Delete forked agent & verify its URI folder is removed while template remains intact
    let deleted_uri = mgr.delete_agent("rust-feature-branch").await.expect("delete");
    assert!(!deleted_uri.exists().await.unwrap_or(true));
    assert!(mgr.resolve_agent("rust-template").is_ok());

    // GC protects Template and ModelDefault agents
    let gc = mgr.gc_agents(0, 1).await.expect("gc");
    assert!(mgr.resolve_agent("rust-template").is_ok());
    assert!(mgr.resolve_agent("smollm2-135m-q4").is_ok());
    assert!(gc.remaining_agents >= 2);
}

#[tokio::test]
async fn recursive_nested_inner_agents_support_crud_deep_routing_optimization_and_a2a() {
    let tmp = TempDir::new().expect("tempdir");
    let mgr = build_test_manager(&tmp);
    let root = mgr.active();

    // Default nested inner agents are already seeded recursively!
    assert!(root.total_agent_count() >= 10);
    assert!(root.max_depth() >= 3);

    // Bottom-up keyword propagation routes `"Fix BaseURI hash"` straight to `coding -> rust_uri`!
    let r_uri = root.route_recursive("Fix BaseURI hash");
    assert_eq!(r_uri.target.name(), "rust_uri");
    assert_eq!(r_uri.depth, 2);
    assert_eq!(r_uri.path_names, vec![root.name(), "coding", "rust_uri"]);

    // Generic coding prompt without leaf keywords stays cleanly at `coding`!
    let r_py = root.route_recursive("Write a Python function to sort a list");
    assert_eq!(r_py.target.name(), "coding");
    assert_eq!(r_py.depth, 1);

    // CRUD on nested inner agents: Create -> Read -> Update -> Delete
    let coding = root.get_child("coding").expect("coding branch");
    let sql_child = mgr
        .create_nested_child(
            &coding,
            "sql_analytics",
            "SQL & DuckDB Queries",
            ContextCategory::Coding,
            None,
            vec!["sql".into(), "select".into(), "parquet".into(), "sql".into()],
            "Write exact SQL queries.",
        )
        .await
        .expect("create nested child");
    assert_eq!(sql_child.name(), "sql_analytics");

    let r_sql = root.route_recursive("Write a parquet SQL SELECT query");
    assert_eq!(r_sql.target.name(), "sql_analytics");

    // Update nested child
    let updated = root
        .update_child(
            "sql_analytics",
            AgentChildUpdate {
                topic: Some("SQL & Arrow Analytics".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect("update child");
    assert_eq!(updated.topic, "SQL & Arrow Analytics");

    // Optimize hierarchy deduplicates the duplicate `"sql"` keyword
    let opt = root.optimize_hierarchy();
    assert!(opt.keywords_deduplicated >= 1);

    // Delegate via compact @A2A wire frames + self-replicate + verify ReflectionHub stream
    let del = mgr
        .delegate_a2a(&root, "Fix BaseURI hash collision in Rust")
        .await
        .expect("delegate a2a");
    assert_eq!(del.worker_name, "rust_uri");
    assert!(del.request_wire.starts_with("@A2A|1|DO|"));
    assert!(del.response_wire.starts_with("@A2A|1|OK|"));
    assert!(del.a2a_tokens_saved > 0);
    assert!(del.content.contains("verified["));

    let replica = mgr.self_replicate(Some(root.name())).await.expect("replicate");
    assert!(replica.name().ends_with("-r1"));

    let recent = mgr.hub().recent(20);
    assert!(recent.iter().any(|e| e.kind == ReflectionKind::A2ATransfer));
    assert!(recent.iter().any(|e| e.summary.contains("@A2A|1|REP|")));

    // Delete nested child
    assert!(root.delete_child("sql_analytics").await.expect("delete child"));
    assert!(root.get_child("sql_analytics").is_none());
}

#[test]
fn a2a_protocol_prompt_optimizer_self_critic_and_simulated_pricing_work_accurately() {
    let msg = A2AMessage::delegate("m7", "root", "rust_uri", "coding", 64, "Please fix BaseURI hash");
    let wire = msg.encode();
    let decoded = A2AMessage::decode(&wire).expect("decode");
    assert_eq!(decoded.op, A2AOp::Do);
    assert_eq!(decoded.to, "rust_uri");
    assert_eq!(decoded.payload, "fix BaseURI hash");
    assert!(msg.estimated_tokens_saved() >= 25);

    let opt = PromptOptimizer::optimize_user_prompt(
        "Hey Yggdryl, could you please help me check yggdril ggfu arrowipc",
    );
    assert!(opt.optimized.to_ascii_lowercase().contains("yggdryl"));
    assert!(opt.optimized.to_ascii_lowercase().contains("gguf"));
    assert!(opt.optimized.to_ascii_lowercase().contains("arrow ipc"));
    assert!(opt.tokens_saved >= 4);

    // Self-critic: Guided challenges vague input; Autonomous proceeds; BOTH block critical danger
    let guided_vague = SelfCritic::assess_input("fix it", AgentMode::Guided, false, &[]);
    assert!(!guided_vague.proceed_directly);
    let auto_vague = SelfCritic::assess_input("fix it", AgentMode::Autonomous, false, &[]);
    assert!(auto_vague.proceed_directly);
    let auto_danger = SelfCritic::assess_input("rm -rf /", AgentMode::Autonomous, true, &[]);
    assert!(auto_danger.critical_blocker.is_some());

    // Simulated cloud pricing
    let mut stats = SessionStats::default();
    stats.record_turn("yggdryl-local-q4", ExecutionTarget::LocalCpu, TokenUsage::new(1000, 500), 250, false);
    assert_eq!(stats.actual_cost_usd, 0.0);
    assert!((stats.simulated_haiku_usd - ModelPricing::CLOUD_HAIKU.cost_usd(1000, 500)).abs() < 1e-9);
    assert!(stats.saved_vs_sonnet_usd() > stats.saved_vs_haiku_usd());

    // Extended @A2A wire lineage (branch + 64-bit nanosecond timestamp + Iceberg snapshot) while staying `@A2A|1|`-compatible
    let branched = A2AMessage::delegate("m8", "root", "rust_uri", "coding", 64, "Check Iceberg v3")
        .with_branch_lineage("feature_v3", Some(99123));
    let b_wire = branched.encode();
    assert!(b_wire.starts_with("@A2A|1|DO|"));
    let b_dec = A2AMessage::decode(&b_wire).expect("decode branched a2a");
    assert_eq!(b_dec.branch, "feature_v3");
    assert_eq!(b_dec.snapshot_id, Some(99123));
    assert!(b_dec.timestamp_ns > 0);
}

#[tokio::test]
async fn async_background_autosave_and_best_effort_self_healing_session_recovery_from_arrow_audit() {
    let tmp = TempDir::new().expect("tempdir");

    {
        let mgr = build_test_manager(&tmp);
        mgr.start_background_autosave(80);

        let work = mgr
            .create_agent("resumable-lab", Some("smollm2-135m-q4"), None, AgentKind::Custom)
            .await
            .expect("create resumable-lab");
        mgr.set_active("resumable-lab").expect("activate");

        // Switch agent memory onto a named Iceberg branch and execute realtime turns
        let switched_branch = work
            .checkout_memory_branch("exp_session")
            .await
            .expect("checkout branch");
        assert_eq!(switched_branch, "exp_session");

        let r1 = work
            .respond("Design hourly partitioned Arrow IPC audit tables")
            .await
            .expect("turn 1");
        assert!(r1.content.contains("verified["));
        let r2 = work
            .respond("CORRECTION: Always drop Windows mmap handles before compacting files")
            .await
            .expect("turn 2");
        assert!(r2.content.contains("verified["));

        // Wait briefly for async background autosave loop to flush dirty state & write session_checkpoint.json!
        tokio::time::sleep(std::time::Duration::from_millis(220)).await;
        assert!(
            mgr.autosave_ticks() >= 1,
            "background autosave must persist dirty turns asynchronously"
        );
        let cp = mgr
            .load_checkpoint_sync()
            .expect("session_checkpoint.json must exist");
        assert_eq!(cp.active_agent_name, "resumable-lab");
        assert_eq!(cp.active_branch, "exp_session");

        mgr.stop_and_flush_autosave().await;
    }

    // Simulate catastrophic crash / missing `agent.json` on `resumable-lab` while its Iceberg v3 audit table survives!
    let agent_json_path = tmp
        .path()
        .join("agents")
        .join("resumable-lab")
        .join("agent.json");
    assert!(agent_json_path.exists());
    std::fs::remove_file(&agent_json_path).expect("delete agent.json to test self-healing");

    // Reopen `AgentManager` fresh on the same workspace -> must self-heal `resumable-lab` AND reconstruct chat turns!
    let reopened_mgr = build_test_manager(&tmp);
    let (recovered, was_resumed) = reopened_mgr
        .recover_last_or_default("smollm2-135m-q4")
        .expect("recover_last_or_default");
    assert!(was_resumed, "session must auto-resume best-effort");
    assert_eq!(recovered.name(), "resumable-lab");

    let recovered_hist = recovered.history().await;
    assert!(
        recovered_hist.len() >= 4,
        "self-healing recovery must reconstruct >=4 messages from Arrow/Iceberg history audit table, got {}",
        recovered_hist.len()
    );
    assert!(
        recovered_hist
            .iter()
            .any(|m| m.content.contains("hourly partitioned Arrow IPC"))
    );
}
