//! Core `DaemonService` dispatching all JSON-RPC 2.0 domain methods (`system.*`, `hardware.show`,
//! `devices.*`, `memory.limits.*`, `models.*`, `engine.*`, `agents.*`, `data.*`, `sql.query`,
//! `iceberg.*`, `ai_memory.*`, `dram.*`, `uri.inspect`, `aws.status`, `hf.*`, `config.*`,
//! `mcp.inspect`), OpenAI-compatible chat/models execution, SSE token streaming, and MCP bridging.
//!
//! Designed for sub-25ms cold one-shot RPC execution: `Runtime` (LLM engines, `AgentManager`,
//! background autosave) is initialized lazily ONLY when `agents.*`, `models.load`,
//! `engine.improve`/`engine.benchmark`, or live chat generation requires it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Instant;

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use yggdryl::Runtime;
use yggdryl::agent::{
    AgentChildUpdate, AgentKind, AgentMode, BaseAgent, BenchmarkCase, DEFAULT_AGENT_IDLE_TTL_SECS,
    DEFAULT_MAX_CUSTOM_AGENTS, MoeRouter, PROJECT_MODEL_ID, RefinementPreset, SelfImprover,
};
use yggdryl::aws::{configure_global_aws, global_aws_context};
use yggdryl::cache::{BaseCache, CacheKey, DiskCache};
use yggdryl::compression::{
    CompressionCodec, CompressionLevel, CompressionOptions, ZipUriSpec, compress_with_report,
    strip_compression_extension, zip_list_entries,
};
use yggdryl::config::{CONFIG_KEYS, Config, OptimizationGoal};
use yggdryl::duckdb_ext::YggdrylDuckDb;
use yggdryl::engine::{BaseEngine, EngineSupervisor, StreamCallback};
use yggdryl::error::{Error, Result};
use yggdryl::expr::{BaseExpression, Expression, SelectExpr};
use yggdryl::hardware::{
    BaseHardwareProbe, DeviceTopology, PhysicalStoreKind, Scheduler, SystemProbe,
};
use yggdryl::hf::HfSource;
use yggdryl::iceberg::{
    IcebergConfig, IcebergTable, MAIN_BRANCH, PartitionTransform, monotonic_now_ns,
};
use yggdryl::llm::{
    ChatMessage, FinishReason, GenerationConfig, GenerationRequest, Role, StreamChunk,
};
use yggdryl::mcp::{
    BaseMcpServer, JsonRpcError, JsonRpcId, JsonRpcResponse, McpCapabilities, McpServerConfig,
    YggdrylMcpServer,
};
use yggdryl::media::BaseMediaType;
use yggdryl::memory::{
    ArrowMemoryStore, ContextCategory, DramPool, MemoryLimits, yggdryl_agents_dir,
    yggdryl_home_cache_root,
};
use yggdryl::model::{
    GgufHeaderSummary, Model, ModelArtifact, ModelCapabilities, ModelFamily, ModelLocation,
    ModelPrecision, ModelPresets, ModelRegistry, ModelSpec, SafetensorsHeaderSummary,
};
use yggdryl::source::{BaseSource, SourceRouter};
use yggdryl::table::{
    ArrowDisplay, BaseTable, ByKeepStrategy, BySelector, DisplayOptions, DisplayStyle,
    GenericArrowReader, Table, TableCompression, TableFormat, TableReadOptions, TableWriteOptions,
    WriteMode, global_spill_dram_pool,
};
use yggdryl::uri::{BaseURI, Lrl, URI, URL, glob_uri_pattern};
use yggdryl::uuid_ext::uuid_v7_now;

/// Persisted lightweight model metadata overrides stored at `<cache_root>/model_overrides.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelOverrides {
    pub hidden: BTreeSet<String>,
    pub contexts: BTreeMap<String, usize>,
    pub drafters: BTreeMap<String, String>,
    pub sampling: BTreeMap<String, GenerationConfig>,
    pub custom_specs: BTreeMap<String, ModelSpec>,
    pub memory_limits: MemoryLimits,
    pub active_devices: Option<Vec<String>>,
}

/// Central headless Yggdryl service shared across HTTP/SSE, `rpc`, `stdio-rpc`, and `mcp`.
pub struct DaemonService {
    config: Arc<RwLock<Config>>,
    supervisor: Arc<EngineSupervisor>,
    registry: Arc<ModelRegistry>,
    overrides: RwLock<ModelOverrides>,
    runtime: tokio::sync::Mutex<Option<Arc<Runtime>>>,
    no_runtime: bool,
    started_at_ns: i64,
    shutdown_notify: Arc<tokio::sync::Notify>,
}

impl DaemonService {
    /// Creates a new `DaemonService` from `Config::load_or_default()` without booting `Runtime`.
    pub fn new(no_runtime: bool) -> Self {
        Self::with_config(Config::load_or_default(), no_runtime)
    }

    /// Creates a new `DaemonService` with an explicit `Config` without booting `Runtime`.
    pub fn with_config(config: Config, no_runtime: bool) -> Self {
        let config = config.sanitized();
        configure_global_aws(config.aws.clone());
        let supervisor = Arc::new(EngineSupervisor::discover());
        Self::with_config_and_supervisor(config, supervisor, no_runtime)
    }

    /// Creates a new `DaemonService` with explicit `Config` and `EngineSupervisor` (ideal for hermetic tests).
    pub fn with_config_and_supervisor(
        config: Config,
        supervisor: Arc<EngineSupervisor>,
        no_runtime: bool,
    ) -> Self {
        let config = config.sanitized();
        configure_global_aws(config.aws.clone());
        let registry = Arc::new(ModelRegistry::with_presets());
        let _ = SelfImprover::discover_local_models(&registry, None);

        let cache_root = effective_cache_root(&config);
        let overrides = load_overrides(&cache_root);
        if overrides.memory_limits != MemoryLimits::default() {
            supervisor.set_memory_limits(overrides.memory_limits.clone());
        }
        if overrides.active_devices.is_some() {
            supervisor.set_active_devices(overrides.active_devices.clone());
        }
        for spec in overrides.custom_specs.values() {
            let mut adjusted = spec.clone();
            if let Some(&ctx) = overrides.contexts.get(&adjusted.id) {
                adjusted.capabilities.context_length = ctx;
            }
            registry.register(Arc::new(Model::new(adjusted)));
        }
        // Apply context overrides to built-in presets too
        for (model_id, &ctx) in &overrides.contexts {
            if let Ok(existing) = registry.get(model_id) {
                let mut spec = existing.spec().clone();
                spec.capabilities.context_length = ctx;
                registry.register(Arc::new(Model::new(spec)));
            }
        }

        let svc = Self {
            config: Arc::new(RwLock::new(config)),
            supervisor,
            registry,
            overrides: RwLock::new(overrides),
            runtime: tokio::sync::Mutex::new(None),
            no_runtime,
            started_at_ns: monotonic_now_ns(),
            shutdown_notify: Arc::new(tokio::sync::Notify::new()),
        };
        svc.discover_models_in_watched_folders();
        svc
    }

    /// Returns the nanosecond timestamp when this daemon instance started.
    pub fn started_at_ns(&self) -> i64 {
        self.started_at_ns
    }

    /// Returns the shutdown notification handle triggered by `system.shutdown`.
    pub fn shutdown_notify(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.shutdown_notify)
    }

    /// Returns the shared `EngineSupervisor`.
    pub fn supervisor(&self) -> &Arc<EngineSupervisor> {
        &self.supervisor
    }

    /// Returns the effective `DeviceTopology` governed by active devices and `MemoryLimits`.
    pub fn topology(&self) -> DeviceTopology {
        self.supervisor.topology()
    }

    /// Returns the shared `ModelRegistry`.
    pub fn registry(&self) -> &Arc<ModelRegistry> {
        &self.registry
    }

    /// Snapshots the current `Config`.
    pub fn current_config(&self) -> Config {
        self.config.read().map(|c| c.clone()).unwrap_or_default()
    }

    fn cache_root(&self) -> PathBuf {
        let cfg = self.current_config();
        effective_cache_root(&cfg)
    }

    fn persist_overrides_best_effort(&self) {
        let root = self.cache_root();
        let Ok(guard) = self.overrides.read() else {
            return;
        };
        let _ = std::fs::create_dir_all(&root);
        if let Ok(bytes) = serde_json::to_vec_pretty(&*guard) {
            let _ = std::fs::write(root.join("model_overrides.json"), bytes);
        }
    }

    fn model_folders_file(&self) -> PathBuf {
        let env_root = yggdryl_home_cache_root();
        let cfg_root = self.cache_root();
        // Use `cfg_root` when overridden by test `Config`, else `yggdryl_home_cache_root()`.
        let base = if cfg_root != Config::default().cache.root_dir {
            cfg_root
        } else {
            env_root
        };
        base.join("model_folders.json")
    }

    fn read_watched_folders(&self) -> Vec<String> {
        let path = self.model_folders_file();
        std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Vec<String>>(&b).ok())
            .unwrap_or_default()
    }

    fn write_watched_folders(&self, folders: &[String]) -> Result<()> {
        let path = self.model_folders_file();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let bytes = serde_json::to_vec_pretty(folders)?;
        std::fs::write(&path, bytes)?;
        Ok(())
    }

    fn discover_models_in_watched_folders(&self) -> Vec<ModelSpec> {
        let folders = self.read_watched_folders();
        let mut discovered = Vec::new();
        for folder in folders {
            let dir = PathBuf::from(&folder);
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let p = entry.path();
                if !p.is_file() {
                    continue;
                }
                let ext = p
                    .extension()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if ext == "gguf" || ext == "safetensors" {
                    let spec = synthesize_local_file_spec(&p, None);
                    self.registry.register(Arc::new(Model::new(spec.clone())));
                    discovered.push(spec);
                }
            }
        }
        discovered
    }

    /// Lazily initializes `Runtime` (sharing `self.supervisor` and `self.registry`) when needed.
    pub async fn ensure_runtime(&self) -> Result<Arc<Runtime>> {
        if self.no_runtime {
            return Err(Error::Config(
                "daemon was launched with --no-runtime; live agent/engine runtime is disabled"
                    .to_string(),
            ));
        }
        let mut guard = self.runtime.lock().await;
        if let Some(ref rt) = *guard {
            return Ok(Arc::clone(rt));
        }
        let cfg = self.current_config();
        let rt = Arc::new(Runtime::build_with_shared(
            cfg,
            Arc::clone(&self.supervisor),
            Arc::clone(&self.registry),
            None,
        )?);
        *guard = Some(Arc::clone(&rt));
        Ok(rt)
    }

    /// Returns the already-initialized `Runtime` if active, without booting it.
    pub async fn try_runtime(&self) -> Option<Arc<Runtime>> {
        self.runtime.lock().await.clone()
    }

    /// Builds a `YggdrylMcpServer` wired to this daemon's live config, supervisor, registry, and runtime (if active).
    pub async fn mcp_server(&self) -> YggdrylMcpServer {
        if let Some(rt) = self.try_runtime().await {
            return YggdrylMcpServer::from_runtime(&rt);
        }
        YggdrylMcpServer::new(McpServerConfig {
            config: self.current_config(),
            ..McpServerConfig::default()
        })
        .with_supervisor(
            Arc::clone(&self.supervisor),
            Some(Arc::clone(&self.registry)),
        )
        .with_components(Arc::clone(&self.config), None, None, None, None)
    }

    /// Builds the `GET /health` payload.
    pub async fn health_payload(&self, address: &str) -> Value {
        let cfg = self.current_config();
        let (active_model, active_agent, loaded_models) =
            if let Some(rt) = self.try_runtime().await {
                let active_ag = rt.agents.active();
                let ctx = active_ag.context().await;
                let loaded: Vec<String> = rt
                    .engine
                    .loaded_models()
                    .await
                    .into_iter()
                    .map(|m| m.model_id)
                    .collect();
                (ctx.model_id, Value::String(ctx.name), loaded)
            } else {
                let default_m = if cfg.default_model == "auto" {
                    "smollm2-135m-q4".to_string()
                } else {
                    cfg.default_model
                };
                (default_m, Value::Null, Vec::new())
            };

        json!({
            "status": "ok",
            "state": "Ready",
            "version": env!("CARGO_PKG_VERSION"),
            "pid": std::process::id(),
            "startedAtNs": self.started_at_ns,
            "address": address,
            "activeModel": active_model,
            "activeAgent": active_agent,
            "loadedModels": loaded_models,
            "endpoints": {
                "rpc": "/api/rpc",
                "chatStream": "/api/chat/stream",
                "openai": "/v1",
                "mcp": "/mcp",
                "sse": "/sse"
            }
        })
    }

    /// Dispatches a JSON-RPC 2.0 request envelope (`{"jsonrpc":"2.0","id":1,"method":"...","params":{...}}`).
    pub async fn handle_jsonrpc_value(&self, raw_req: Value) -> JsonRpcResponse {
        let id = raw_req
            .get("id")
            .and_then(|v| serde_json::from_value::<JsonRpcId>(v.clone()).ok())
            .unwrap_or(JsonRpcId::Number(1));
        let Some(method) = raw_req.get("method").and_then(|v| v.as_str()) else {
            return JsonRpcResponse::err(
                id,
                JsonRpcError::new(-32600, "missing required string field 'method'"),
            );
        };
        let params = raw_req.get("params").cloned().unwrap_or_else(|| json!({}));
        match self.dispatch_rpc(method, params).await {
            Ok(result) => JsonRpcResponse::ok(id, result),
            Err(err) => JsonRpcResponse::err(id, JsonRpcError::new(-32000, err.to_string())),
        }
    }

    /// Dispatches any `<domain.action>` RPC method using real `yggdryl` core types.
    pub async fn dispatch_rpc(&self, method: &str, params: Value) -> Result<Value> {
        let m = method.trim();
        match m {
            // System / Hardware / Devices / Memory Limits
            "system.status" => self.rpc_system_status().await,
            "system.doctor" => self.rpc_system_doctor().await,
            "system.shutdown" | "daemon.shutdown" => self.rpc_system_shutdown().await,
            "hardware.show" => self.rpc_hardware_show(),
            "devices.list" => self.rpc_devices_list(),
            "devices.set" => self.rpc_devices_set(&params),
            "memory.limits.show" => self.rpc_memory_limits_show(),
            "memory.limits.set" => self.rpc_memory_limits_set(&params),
            "memory.limits.reset" => self.rpc_memory_limits_reset(&params),

            // Managed Models
            "models.list" => self.rpc_models_list(&params).await,
            "models.recommend" => self.rpc_models_recommend(&params),
            "models.search" => self.rpc_models_search(&params),
            "models.show" => self.rpc_models_show(&params).await,
            "models.pull" => self.rpc_models_pull(&params).await,
            "models.register" => self.rpc_models_register(&params),
            "models.load" => self.rpc_models_load(&params).await,
            "models.stop" | "models.unload" => self.rpc_models_stop(&params).await,
            "models.rm" | "models.remove" => self.rpc_models_rm(&params).await,
            "models.hide" => self.rpc_models_set_hidden(&params, true),
            "models.unhide" => self.rpc_models_set_hidden(&params, false),
            "models.drafter" => self.rpc_models_drafter(&params),
            "models.context" => self.rpc_models_context(&params),
            "models.sampling" => self.rpc_models_sampling(&params),
            "models.folders" => self.rpc_models_folders(&params),
            "models.families" => self.rpc_models_families(),

            // Engine
            "engine.status" => self.rpc_engine_status().await,
            "engine.ledger" => self.rpc_engine_ledger(),
            "engine.admit" => self.rpc_engine_admit(&params),
            "engine.flex" => self.rpc_engine_flex(&params).await,
            "engine.goal" => self.rpc_engine_goal(&params).await,
            "engine.improve" => self.rpc_engine_improve(&params).await,
            "engine.benchmark" => self.rpc_engine_benchmark(&params).await,

            // Managed Agents
            "agents.list" => self.rpc_agents_list().await,
            "agents.inspect" => self.rpc_agents_inspect(&params).await,
            "agents.tree" => self.rpc_agents_tree(&params).await,
            "agents.use" => self.rpc_agents_use(&params).await,
            "agents.create" => self.rpc_agents_create(&params).await,
            "agents.fork" => self.rpc_agents_fork(&params).await,
            "agents.delete" => self.rpc_agents_delete(&params).await,
            "agents.gc" => self.rpc_agents_gc(&params).await,
            "agents.mode" => self.rpc_agents_mode(&params).await,
            "agents.tune" => self.rpc_agents_tune(&params).await,
            "agents.child" => self.rpc_agents_child(&params).await,
            "agents.route" => self.rpc_agents_route(&params).await,
            "agents.delegate" => self.rpc_agents_delegate(&params).await,
            "agents.optimize" => self.rpc_agents_optimize(&params).await,
            "agents.history" => self.rpc_agents_history(&params).await,
            "agents.undo" => self.rpc_agents_undo(&params).await,
            "agents.clear" => self.rpc_agents_clear(&params).await,
            "agents.consolidate" => self.rpc_agents_consolidate(&params).await,
            "agents.reflections" => self.rpc_agents_reflections(&params).await,
            "agents.moe" => self.rpc_agents_moe(&params).await,
            "agents.chat" => self.rpc_agents_chat(&params).await,

            // Universal Data, Table & Filesystem I/O
            "data.read" | "table.read" => self.rpc_data_read(&params).await,
            "data.write" | "table.write" => self.rpc_data_write(&params).await,
            "data.convert" | "table.convert" => self.rpc_data_convert(&params).await,
            "data.schema" | "table.schema" => self.rpc_data_schema(&params).await,
            "data.stats" | "table.stats" => self.rpc_data_stats(&params).await,
            "table.compact" => self.rpc_table_compact(&params).await,
            "data.ls" | "fs.ls" => self.rpc_data_ls(&params).await,
            "data.glob" | "fs.glob" => self.rpc_data_glob(&params).await,
            "data.compress" | "fs.compress" => self.rpc_data_compress(&params).await,
            "data.decompress" | "fs.decompress" => self.rpc_data_decompress(&params).await,
            "data.zip" | "fs.zip" => self.rpc_data_zip(&params).await,
            "fs.cat" => self.rpc_fs_cat(&params).await,
            "fs.put" => self.rpc_fs_put(&params).await,
            "fs.cp" => self.rpc_fs_cp(&params).await,
            "fs.mv" => self.rpc_fs_mv(&params).await,
            "fs.rm" => self.rpc_fs_rm(&params).await,
            "fs.stat" => self.rpc_fs_stat(&params).await,
            "fs.hash" | "xxhash.hash" => self.rpc_fs_hash(&params).await,

            // DuckDB 2.0 SQL & Extension Info
            "sql.query" => self.rpc_sql_query(&params).await,
            "sql.duckdb_ext_info" => self.rpc_sql_duckdb_ext_info(),

            // Apache Iceberg v3
            "iceberg.inspect" => self.rpc_iceberg_inspect(&params).await,
            "iceberg.schema"
            | "iceberg.stats"
            | "iceberg.properties"
            | "iceberg.partition_spec"
            | "iceberg.branches"
            | "iceberg.snapshots"
            | "iceberg.explain" => {
                let sub = m.trim_start_matches("iceberg.");
                let mut p = params;
                if let Some(obj) = p.as_object_mut() {
                    obj.insert("action".to_string(), Value::String(sub.to_string()));
                }
                self.rpc_iceberg_inspect(&p).await
            }
            "iceberg.query" => self.rpc_iceberg_query(&params).await,
            "iceberg.mutate" => self.rpc_iceberg_mutate(&params).await,
            "iceberg.compact"
            | "iceberg.expire"
            | "iceberg.expire_snapshots"
            | "iceberg.delete_where"
            | "iceberg.create_branch"
            | "iceberg.create_tag"
            | "iceberg.merge_branch"
            | "iceberg.set_property"
            | "iceberg.set_properties"
            | "iceberg.remove_properties"
            | "iceberg.update_partition_spec" => {
                let sub = m.trim_start_matches("iceberg.");
                let mut p = params;
                if let Some(obj) = p.as_object_mut() {
                    obj.insert("action".to_string(), Value::String(sub.to_string()));
                }
                self.rpc_iceberg_mutate(&p).await
            }

            // AI Memory & DRAM
            "ai_memory.stats" => self.rpc_ai_memory_stats(&params).await,
            "ai_memory.remember" => self.rpc_ai_memory_remember(&params).await,
            "ai_memory.recall" => self.rpc_ai_memory_recall(&params).await,
            "ai_memory.audit" => self.rpc_ai_memory_audit(&params).await,
            "ai_memory.training" => self.rpc_ai_memory_training(&params).await,
            "ai_memory.branches" => self.rpc_ai_memory_branches(&params).await,
            "ai_memory.compact" => self.rpc_ai_memory_compact(&params).await,
            "dram.status" => self.rpc_dram_status().await,
            "dram.gc" => self.rpc_dram_gc().await,
            "dram.defragment" => self.rpc_dram_defragment().await,

            // URI & MediaType, Cloud, Config, MCP
            "uri.inspect" => self.rpc_uri_inspect(&params).await,
            "aws.status" => self.rpc_aws_status(&params),
            "aws.validate" => self.rpc_aws_validate(&params).await,
            "aws.s3tables" => self.rpc_aws_s3tables(&params).await,
            "aws.iam" => self.rpc_aws_iam(&params).await,
            "aws.sso" => self.rpc_aws_sso(&params).await,
            "aws.bedrock" => self.rpc_aws_bedrock(&params).await,
            "hf.status" => self.rpc_hf_status(),
            "hf.configure" => self.rpc_hf_configure(&params).await,
            "config.show" => self.rpc_config_show(),
            "config.set" => self.rpc_config_set(&params),
            "config.save" => self.rpc_config_save(&params).await,
            "config.reset" => self.rpc_config_reset().await,
            "mcp.inspect" => self.rpc_mcp_inspect().await,
            "mcp.tools" => {
                let mcp = self.mcp_server().await;
                Ok(json!({ "tools": mcp.list_tools() }))
            }
            "mcp.resources" => {
                let mcp = self.mcp_server().await;
                Ok(json!({
                    "resources": mcp.list_resources(),
                    "resource_templates": mcp.list_resource_templates(),
                }))
            }
            "mcp.prompts" => {
                let mcp = self.mcp_server().await;
                Ok(json!({ "prompts": mcp.list_prompts() }))
            }
            "mcp.call" => {
                let tool_name = opt_str(&params, "name")
                    .or_else(|| opt_str(&params, "tool"))
                    .ok_or_else(|| Error::Config("mcp.call requires 'name' or 'tool'".to_string()))?;
                let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
                let mcp = self.mcp_server().await;
                let res = mcp.call_tool(tool_name, args).await?;
                let text = res
                    .content
                    .iter()
                    .filter_map(|b| match b {
                        yggdryl::mcp::McpContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                Ok(json!({
                    "tool": tool_name,
                    "is_error": res.is_error,
                    "text": text,
                    "result": res,
                }))
            }

            other => Err(Error::Config(format!("unknown RPC method '{other}'"))),
        }
    }

    // =========================================================================
    // OpenAI-Compatible & SSE Streaming Execution
    // =========================================================================

    /// Builds OpenAI-compatible `GET /v1/models` list including all registered models + `agent:<name>`.
    pub async fn openai_models_list(&self) -> Value {
        let created = (self.started_at_ns / 1_000_000_000).max(0);
        let hidden = self
            .overrides
            .read()
            .map(|o| o.hidden.clone())
            .unwrap_or_default();

        let mut items: Vec<Value> = Vec::new();
        for spec in self.registry.list() {
            if hidden.contains(&spec.id) {
                continue;
            }
            items.push(json!({
                "id": spec.id,
                "object": "model",
                "created": created,
                "owned_by": "yggdryl",
                "family": spec.family.to_string(),
                "precision": format!("{:?}", spec.precision),
                "context_length": spec.capabilities.context_length,
            }));
        }

        if let Some(rt) = self.try_runtime().await {
            for ag in rt.agents.list_agents().await {
                items.push(json!({
                    "id": format!("agent:{}", ag.name),
                    "object": "model",
                    "created": created,
                    "owned_by": "yggdryl-agent",
                    "backing_model": ag.model_id,
                    "uri": ag.uri,
                }));
            }
        } else {
            // Fast-path agent listing without booting Runtime
            let mut names: BTreeSet<String> = self.registry.list().into_iter().map(|s| s.id).collect();
            if let Ok(entries) = std::fs::read_dir(yggdryl_agents_dir()) {
                for e in entries.flatten() {
                    if e.path().is_dir() {
                        if let Some(n) = e.file_name().to_str() {
                            names.insert(n.to_string());
                        }
                    }
                }
            }
            for name in names {
                items.push(json!({
                    "id": format!("agent:{name}"),
                    "object": "model",
                    "created": created,
                    "owned_by": "yggdryl-agent",
                }));
            }
        }

        json!({
            "object": "list",
            "data": items,
        })
    }

    /// Executes `POST /api/chat/stream`, invoking `on_token` for every emitted token chunk and returning the final response JSON.
    pub async fn execute_chat_stream(
        &self,
        body: &Value,
        on_token: StreamCallback,
    ) -> Result<Value> {
        let prompt = opt_str(body, "prompt")
            .or_else(|| opt_str(body, "message"))
            .ok_or_else(|| Error::Config("missing required string field 'prompt'".to_string()))?;
        let agent_opt = opt_str(body, "agent");
        let model_opt = opt_str(body, "model");
        let max_tokens = opt_usize(body, "max_tokens");
        let temperature = opt_f64(body, "temperature");

        let rt = self.ensure_runtime().await?;
        let emitted = Arc::new(AtomicBool::new(false));
        let emitted_flag = Arc::clone(&emitted);
        let user_cb = Arc::clone(&on_token);
        let wrapped_cb: StreamCallback = Arc::new(move |chunk: StreamChunk| {
            if !chunk.delta.is_empty() {
                emitted_flag.store(true, Ordering::Release);
                user_cb(chunk);
            }
        });

        // If `model` is specified WITHOUT `agent` and isn't `"agent:..."`, execute directly on `Engine`!
        if agent_opt.is_none() {
            if let Some(m_raw) = model_opt {
                if !m_raw.starts_with("agent:") {
                    let spec = self.resolve_candidate_model(m_raw)?;
                    self.ensure_model_ready_for_inference(&rt, &spec)?;
                    let mut gcfg = self.effective_sampling_for(&spec.id);
                    if let Some(mt) = max_tokens {
                        gcfg.max_tokens = mt.max(1);
                    }
                    if let Some(t) = temperature {
                        gcfg.temperature = t;
                    }
                    let req = GenerationRequest::new(vec![ChatMessage::user(prompt)])
                        .with_config(gcfg.sanitized());
                    let resp = rt.engine.generate(&spec, &req, Some(wrapped_cb)).await?;
                    if !emitted.load(Ordering::Acquire) && !resp.content.is_empty() {
                        on_token(StreamChunk {
                            delta: resp.content.clone(),
                            token_index: 0,
                            is_final: true,
                        });
                    }
                    return Ok(json!({
                        "content": resp.content,
                        "model_id": resp.model_id,
                        "target": resp.target,
                        "finish_reason": resp.finish_reason,
                        "usage": resp.usage,
                        "latency_ms": resp.latency_ms,
                        "cached": resp.cached,
                    }));
                }
            }
        }

        let target_agent = if let Some(ag_q) = agent_opt {
            rt.agents.resolve_agent(ag_q)?
        } else if let Some(m_raw) = model_opt.and_then(|s| s.strip_prefix("agent:")) {
            rt.agents.resolve_agent(m_raw)?
        } else {
            rt.agents.active()
        };

        if let Some(m_id) = model_opt.filter(|s| !s.starts_with("agent:")) {
            let spec = self.resolve_candidate_model(m_id)?;
            self.ensure_model_ready_for_inference(&rt, &spec)?;
            let _ = target_agent.set_model(&spec.id).await?;
        } else {
            let cur_model_id = target_agent.context().await.model_id;
            if let Ok(spec) = self.resolve_candidate_model(&cur_model_id) {
                self.ensure_model_ready_for_inference(&rt, &spec)?;
            }
        }

        let prev_gen = target_agent.generation_config();
        let mut next_gen = prev_gen.clone();
        let mut restore_gen = false;
        if let Some(mt) = max_tokens {
            next_gen.max_tokens = mt.max(1);
            restore_gen = true;
        }
        if let Some(t) = temperature {
            next_gen.temperature = t;
            restore_gen = true;
        }
        if restore_gen {
            target_agent.set_generation_config(next_gen);
        }

        let res = target_agent.respond_stream(prompt, wrapped_cb).await;
        if restore_gen {
            target_agent.set_generation_config(prev_gen);
        }
        let resp = res?;
        if !emitted.load(Ordering::Acquire) && !resp.content.is_empty() {
            on_token(StreamChunk {
                delta: resp.content.clone(),
                token_index: 0,
                is_final: true,
            });
        }
        Ok(json!({
            "agent_uuid": target_agent.uuid(),
            "agent_name": target_agent.name(),
            "agent_uri": target_agent.uri().canonical_string(),
            "content": resp.content,
            "model_id": resp.model_id,
            "target": resp.target,
            "usage": resp.usage,
            "latency_ms": resp.latency_ms,
            "cached": resp.cached,
        }))
    }

    /// Pre-validates an OpenAI `/v1/chat/completions` request before switching HTTP wire output to SSE.
    pub async fn precheck_openai_request(&self, body: &Value) -> Result<()> {
        let rt = self.ensure_runtime().await?;
        let messages = parse_openai_messages(body)?;
        if messages.is_empty() {
            return Err(Error::Config(
                "'messages' array must contain at least one message".to_string(),
            ));
        }
        let model_name = match opt_str(body, "model") {
            Some(m) if !m.trim().is_empty() => m.trim().to_string(),
            _ => rt.agents.active().context().await.model_id,
        };
        if let Some(agent_query) = model_name.strip_prefix("agent:") {
            let agent = rt.agents.resolve_agent(agent_query)?;
            let backing_id = agent.context().await.model_id;
            let spec = self.resolve_candidate_model(&backing_id)?;
            self.ensure_model_ready_for_inference(&rt, &spec)?;
        } else {
            let spec = self.resolve_candidate_model(&model_name)?;
            self.ensure_model_ready_for_inference(&rt, &spec)?;
        }
        Ok(())
    }

    /// Executes OpenAI-compatible `POST /v1/chat/completions` (supporting both non-streaming and SSE token callbacks).
    pub async fn execute_openai_chat_completions(
        &self,
        body: &Value,
        on_stream_token: Option<StreamCallback>,
    ) -> Result<(String, Value)> {
        let rt = self.ensure_runtime().await?;
        let model_name = match opt_str(body, "model") {
            Some(m) if !m.trim().is_empty() => m.trim().to_string(),
            _ => rt.agents.active().context().await.model_id,
        };

        let messages = parse_openai_messages(body)?;
        if messages.is_empty() {
            return Err(Error::Config(
                "'messages' array must contain at least one message".to_string(),
            ));
        }

        let max_tokens = opt_usize(body, "max_tokens")
            .or_else(|| opt_usize(body, "max_completion_tokens"));
        let temperature = opt_f64(body, "temperature");
        let top_p = opt_f64(body, "top_p");
        let stop_seqs = opt_string_vec(body, "stop").unwrap_or_default();

        let completion_id = format!("chatcmpl-{}", uuid_v7_now().simple());
        let created = (monotonic_now_ns() / 1_000_000_000).max(0);

        let emitted = Arc::new(AtomicBool::new(false));
        let wrapped_cb: Option<StreamCallback> = on_stream_token.as_ref().map(|cb| {
            let flag = Arc::clone(&emitted);
            let inner = Arc::clone(cb);
            Arc::new(move |chunk: StreamChunk| {
                if !chunk.delta.is_empty() {
                    flag.store(true, Ordering::Release);
                    inner(chunk);
                }
            }) as StreamCallback
        });

        if let Some(agent_query) = model_name.strip_prefix("agent:") {
            let agent = rt.agents.resolve_agent(agent_query)?;
            let backing_id = agent.context().await.model_id;
            if let Ok(spec) = self.resolve_candidate_model(&backing_id) {
                self.ensure_model_ready_for_inference(&rt, &spec)?;
            }

            let prompt_text = messages
                .iter()
                .rev()
                .find(|m| matches!(m.role, Role::User))
                .map(|m| m.content.clone())
                .unwrap_or_else(|| messages.last().map(|m| m.content.clone()).unwrap_or_default());

            let prev_gen = agent.generation_config();
            let mut next_gen = prev_gen.clone();
            if let Some(mt) = max_tokens {
                next_gen.max_tokens = mt.max(1);
            }
            if let Some(t) = temperature {
                next_gen.temperature = t;
            }
            if let Some(tp) = top_p {
                next_gen.top_p = tp;
            }
            if !stop_seqs.is_empty() {
                next_gen.stop_sequences = stop_seqs;
            }
            agent.set_generation_config(next_gen);

            let res = match wrapped_cb {
                Some(cb) => agent.respond_stream(&prompt_text, cb).await,
                None => agent.respond(&prompt_text).await,
            };
            agent.set_generation_config(prev_gen);
            let resp = res?;

            if let Some(ref cb) = on_stream_token {
                if !emitted.load(Ordering::Acquire) && !resp.content.is_empty() {
                    cb(StreamChunk {
                        delta: resp.content.clone(),
                        token_index: 0,
                        is_final: true,
                    });
                }
            }

            let payload = build_openai_completion_json(
                &completion_id,
                created,
                &model_name,
                &resp.content,
                "stop",
                resp.usage.prompt_tokens,
                resp.usage.completion_tokens,
            );
            return Ok((completion_id, payload));
        }

        // Direct model execution via `Engine`
        let spec = self.resolve_candidate_model(&model_name)?;
        self.ensure_model_ready_for_inference(&rt, &spec)?;

        let mut gcfg = self.effective_sampling_for(&spec.id);
        if let Some(mt) = max_tokens {
            gcfg.max_tokens = mt.max(1);
        }
        if let Some(t) = temperature {
            gcfg.temperature = t;
        }
        if let Some(tp) = top_p {
            gcfg.top_p = tp;
        }
        if !stop_seqs.is_empty() {
            gcfg.stop_sequences = stop_seqs;
        }
        let req = GenerationRequest::new(messages).with_config(gcfg.sanitized());
        let resp = rt.engine.generate(&spec, &req, wrapped_cb).await?;

        if let Some(ref cb) = on_stream_token {
            if !emitted.load(Ordering::Acquire) && !resp.content.is_empty() {
                cb(StreamChunk {
                    delta: resp.content.clone(),
                    token_index: 0,
                    is_final: true,
                });
            }
        }

        let finish_str = match resp.finish_reason {
            FinishReason::Length => "length",
            FinishReason::ToolCall => "tool_calls",
            FinishReason::Stop | FinishReason::CacheHit => "stop",
        };
        let payload = build_openai_completion_json(
            &completion_id,
            created,
            &resp.model_id,
            &resp.content,
            finish_str,
            resp.usage.prompt_tokens,
            resp.usage.completion_tokens,
        );
        Ok((completion_id, payload))
    }

    fn ensure_model_ready_for_inference(&self, rt: &Runtime, spec: &ModelSpec) -> Result<()> {
        match &spec.location {
            ModelLocation::Local { weights_path, .. } => {
                if !weights_path.is_file() {
                    return Err(Error::ModelNotFound(format!(
                        "local model '{}' weights file '{}' does not exist",
                        spec.id,
                        weights_path.display()
                    )));
                }
                Ok(())
            }
            ModelLocation::Hf {
                repo_id,
                filename,
                revision,
                ..
            } => {
                let key: CacheKey = URL::hf_locator(repo_id, revision, filename)?.into();
                if rt.cache.get(&key)?.is_none() {
                    let cfg = self.current_config();
                    let fallback_cloud = spec.cloud_fallback_id.is_some() && cfg.aws.is_ready();
                    if !fallback_cloud {
                        return Err(Error::ModelNotFound(format!(
                            "model '{}' weights ({}/{}) are not downloaded locally yet — run 'models.pull' first",
                            spec.id, repo_id, filename
                        )));
                    }
                }
                Ok(())
            }
            ModelLocation::AwsBedrock { .. } | ModelLocation::AwsSageMaker { .. } => {
                let cfg = self.current_config();
                if !cfg.aws.is_ready() {
                    return Err(Error::Source {
                        source_name: "aws".to_string(),
                        message: format!(
                            "AWS credentials are not configured for remote model '{}'",
                            spec.id
                        ),
                    });
                }
                Ok(())
            }
            ModelLocation::AwsS3 { bucket, key, .. } => {
                let cache_key: CacheKey = URL::Arl(yggdryl::aws::Arl::s3(bucket, key)).into();
                if rt.cache.get(&cache_key)?.is_none() && !self.current_config().aws.is_ready() {
                    return Err(Error::ModelNotFound(format!(
                        "S3 model '{}' (s3://{}/{}) is not cached locally and AWS credentials are not configured",
                        spec.id, bucket, key
                    )));
                }
                Ok(())
            }
        }
    }

    fn effective_sampling_for(&self, model_id: &str) -> GenerationConfig {
        if let Ok(guard) = self.overrides.read() {
            if let Some(cfg) = guard.sampling.get(model_id) {
                return cfg.clone();
            }
        }
        self.current_config().generation
    }

    // =========================================================================
    // 1. System / Hardware / Devices / Memory Limits
    // =========================================================================

    async fn rpc_system_status(&self) -> Result<Value> {
        let cfg = self.current_config();
        let topo = self.supervisor.topology();
        let probe: Arc<dyn BaseHardwareProbe> = Arc::new(SystemProbe::new());
        let scheduler = Scheduler::new(probe, cfg.scheduler.clone(), cfg.aws.clone());
        let budget = scheduler.compute_budget(&topo.profile);
        let now_ns = monotonic_now_ns();
        let uptime_ms = ((now_ns.saturating_sub(self.started_at_ns)) / 1_000_000).max(0);

        let rt_opt = self.try_runtime().await;
        let (active_model, active_agent, loaded_models) = if let Some(ref rt) = rt_opt {
            let ctx = rt.agents.active().context().await;
            let loaded = rt.engine.loaded_models().await;
            (ctx.model_id, Value::String(ctx.name), loaded)
        } else {
            let m = if cfg.default_model == "auto" {
                "smollm2-135m-q4".to_string()
            } else {
                cfg.default_model.clone()
            };
            (m, Value::Null, Vec::new())
        };

        Ok(json!({
            "status": "ok",
            "state": "Ready",
            "version": env!("CARGO_PKG_VERSION"),
            "pid": std::process::id(),
            "started_at_ns": self.started_at_ns,
            "timestamp_ns": now_ns,
            "uptime_ms": uptime_ms,
            "runtime_initialized": rt_opt.is_some(),
            "active_model": active_model,
            "active_agent": active_agent,
            "loaded_models": loaded_models,
            "goal": cfg.scheduler.goal,
            "compute_budget": budget,
            "topology": topo,
            "memory_limits": self.supervisor.memory_limits(),
            "active_devices": self.supervisor.active_devices(),
            "aws_ready": cfg.aws.is_ready(),
            "hf_token_present": cfg.hf.token.is_some(),
            "cache_root": self.cache_root().to_string_lossy(),
        }))
    }

    async fn rpc_system_doctor(&self) -> Result<Value> {
        let cfg = self.current_config();
        let topo = self.supervisor.topology();
        let cache_root = self.cache_root();
        let cache_ok = std::fs::create_dir_all(&cache_root).is_ok();
        let duckdb_ok = tokio::task::spawn_blocking(|| {
            YggdrylDuckDb::global().and_then(|db| db.query_batches("SELECT 1 AS ok"))
        })
        .await
        .ok()
        .and_then(|r| r.ok())
        .is_some();

        let checks = vec![
            json!({
                "name": "hardware_topology",
                "ok": topo.host_ram_available_bytes() > 0,
                "detail": format!(
                    "tier={:?}, cores={}/{}, host_ram_avail={} MiB, vram_avail={} MiB",
                    topo.profile.tier,
                    topo.profile.physical_cores,
                    topo.profile.logical_cores,
                    topo.host_ram_available_bytes() / (1024 * 1024),
                    topo.device_vram_available_bytes() / (1024 * 1024)
                ),
            }),
            json!({
                "name": "cache_directory",
                "ok": cache_ok,
                "detail": cache_root.to_string_lossy(),
            }),
            json!({
                "name": "duckdb_sql_engine",
                "ok": duckdb_ok,
                "detail": if duckdb_ok { "DuckDB 2.0 + yggdryl extension active" } else { "DuckDB unavailable" },
            }),
            json!({
                "name": "model_registry",
                "ok": !self.registry.list().is_empty(),
                "detail": format!("{} registered models", self.registry.list().len()),
            }),
            json!({
                "name": "aws_cloud",
                "ok": true,
                "configured": cfg.aws.is_ready(),
                "detail": format!("region={}, ready={}", cfg.aws.region, cfg.aws.is_ready()),
            }),
            json!({
                "name": "huggingface_hub",
                "ok": true,
                "token_configured": cfg.hf.token.is_some(),
                "detail": cfg.hf.endpoint,
            }),
        ];
        let healthy = cache_ok && duckdb_ok && topo.host_ram_available_bytes() > 0;
        Ok(json!({
            "healthy": healthy,
            "timestamp_ns": monotonic_now_ns(),
            "checks": checks,
        }))
    }

    async fn rpc_system_shutdown(&self) -> Result<Value> {
        if let Some(rt) = self.try_runtime().await {
            let _ = rt.agents.stop_and_flush_autosave().await;
        }
        self.shutdown_notify.notify_waiters();
        Ok(json!({
            "status": "shutting_down",
            "pid": std::process::id(),
            "timestamp_ns": monotonic_now_ns(),
        }))
    }

    fn rpc_hardware_show(&self) -> Result<Value> {
        let cfg = self.current_config();
        let topo = self.supervisor.topology();
        let raw_topo = self.supervisor.raw_topology();
        let probe: Arc<dyn BaseHardwareProbe> = Arc::new(SystemProbe::new());
        let scheduler = Scheduler::new(probe, cfg.scheduler, cfg.aws);
        let budget = scheduler.compute_budget(&topo.profile);
        Ok(json!({
            "profile": topo.profile,
            "topology": topo,
            "raw_topology": raw_topo,
            "memory_limits": self.supervisor.memory_limits(),
            "active_devices": self.supervisor.active_devices(),
            "compute_budget": budget,
        }))
    }

    fn rpc_devices_list(&self) -> Result<Value> {
        let raw = self.supervisor.raw_topology();
        let effective = self.supervisor.topology();
        let active_sel = self.supervisor.active_devices();

        let mut devices: Vec<Value> = Vec::new();
        devices.push(json!({
            "id": "cpu",
            "kind": "cpu",
            "name": raw.profile.cpu_brand,
            "physical_cores": raw.profile.physical_cores,
            "logical_cores": raw.profile.logical_cores,
            "active": true,
        }));
        for store in &raw.stores {
            let eff_avail = effective
                .stores
                .iter()
                .find(|s| s.id == store.id)
                .map(|s| s.sample.available_bytes)
                .unwrap_or(0);
            let is_active = match &active_sel {
                None => true,
                Some(sel) => {
                    if store.kind != PhysicalStoreKind::DeviceVram {
                        true
                    } else {
                        sel.iter().any(|id| {
                            id.eq_ignore_ascii_case(&store.id)
                                || id.eq_ignore_ascii_case("gpu")
                                || id.eq_ignore_ascii_case("all")
                                || id.eq_ignore_ascii_case("auto")
                        })
                    }
                }
            };
            devices.push(json!({
                "id": store.id,
                "kind": store.kind,
                "name": store.name,
                "mount_or_device": store.mount_or_device,
                "total_bytes": store.sample.total_bytes,
                "raw_available_bytes": store.sample.available_bytes,
                "effective_available_bytes": eff_avail,
                "bandwidth_gbps": (store.sample.bandwidth_bytes_per_sec as f64) / 1_000_000_000.0,
                "active": is_active,
            }));
        }

        Ok(json!({
            "active_selection": active_sel,
            "mode": if active_sel.is_none() { "auto" } else { "manual" },
            "is_unified_memory": raw.is_unified_memory,
            "devices": devices,
        }))
    }

    fn rpc_devices_set(&self, params: &Value) -> Result<Value> {
        let selection: Option<Vec<String>> = if let Some(arr) = params.get("selection").and_then(|v| v.as_array()) {
            let vec: Vec<String> = arr
                .iter()
                .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
                .filter(|s| !s.is_empty())
                .collect();
            if vec.is_empty()
                || vec
                    .iter()
                    .any(|s| s.eq_ignore_ascii_case("auto") || s.eq_ignore_ascii_case("all"))
            {
                None
            } else {
                Some(vec)
            }
        } else if let Some(s) = opt_str(params, "selection") {
            if s.is_empty() || s.eq_ignore_ascii_case("auto") || s.eq_ignore_ascii_case("all") {
                None
            } else {
                Some(
                    s.split(',')
                        .map(|p| p.trim().to_string())
                        .filter(|p| !p.is_empty())
                        .collect(),
                )
            }
        } else {
            None
        };

        self.supervisor.set_active_devices(selection.clone());
        if let Ok(mut guard) = self.overrides.write() {
            guard.active_devices = selection;
        }
        self.persist_overrides_best_effort();
        self.rpc_devices_list()
    }

    fn rpc_memory_limits_show(&self) -> Result<Value> {
        let limits = self.supervisor.memory_limits();
        let topo = self.supervisor.topology();
        let ledger = self.ledger_snapshot_json();
        Ok(json!({
            "limits": limits,
            "effective_topology": topo,
            "ledger": ledger,
        }))
    }

    fn rpc_memory_limits_set(&self, params: &Value) -> Result<Value> {
        let mut limits = self.supervisor.memory_limits();
        if let Some(v) = opt_u64(params, "ram_max_bytes") {
            limits.ram_max_bytes = Some(v);
        }
        if let Some(v) = opt_u64(params, "ram_reserve_bytes") {
            limits.ram_reserve_bytes = Some(v);
        }
        if let Some(v) = opt_u64(params, "vram_reserve_bytes") {
            limits.vram_reserve_bytes = Some(v);
        }
        if let Some(dev) = opt_str(params, "device").filter(|d| !d.trim().is_empty()) {
            if let Some(v) = opt_u64(params, "vram_max_bytes")
                .or_else(|| opt_u64(params, "device_vram_max_bytes"))
            {
                limits.per_device_vram_max.insert(dev.trim().to_string(), v);
            }
        } else if let Some(v) = opt_u64(params, "vram_max_bytes") {
            limits.vram_max_bytes = Some(v);
        }

        self.supervisor.set_memory_limits(limits.clone());
        if let Ok(mut guard) = self.overrides.write() {
            guard.memory_limits = limits;
        }
        self.persist_overrides_best_effort();
        self.rpc_memory_limits_show()
    }

    fn rpc_memory_limits_reset(&self, params: &Value) -> Result<Value> {
        let dev = opt_str(params, "device").filter(|d| !d.trim().is_empty());
        self.supervisor.reset_memory_limits(dev);
        if let Ok(mut guard) = self.overrides.write() {
            guard.memory_limits = self.supervisor.memory_limits();
        }
        self.persist_overrides_best_effort();
        self.rpc_memory_limits_show()
    }

    // =========================================================================
    // 2. Managed Models (`models.*`)
    // =========================================================================

    fn all_candidate_specs(&self, include_extended: bool) -> Vec<ModelSpec> {
        self.discover_models_in_watched_folders();
        let contexts = self
            .overrides
            .read()
            .map(|o| o.contexts.clone())
            .unwrap_or_default();

        let mut specs = self.registry.list();
        if include_extended {
            for ext in ModelPresets::extended_all() {
                let s = ext.into_spec();
                if !specs.iter().any(|e| e.id == s.id) {
                    specs.push(s);
                }
            }
        }
        for s in &mut specs {
            if let Some(&ctx) = contexts.get(&s.id) {
                s.capabilities.context_length = ctx;
            }
        }
        specs
    }

    fn resolve_candidate_model(&self, query: &str) -> Result<ModelSpec> {
        let q = query.trim();
        let contexts = self
            .overrides
            .read()
            .map(|o| o.contexts.clone())
            .unwrap_or_default();

        let apply_ctx = |mut s: ModelSpec| -> ModelSpec {
            if let Some(&ctx) = contexts.get(&s.id) {
                s.capabilities.context_length = ctx;
            }
            s
        };

        if let Ok(m) = self.registry.get(q) {
            return Ok(apply_ctx(m.spec().clone()));
        }
        let specs = self.all_candidate_specs(true);
        let lower = q.to_ascii_lowercase();
        if let Some(exact) = specs.iter().find(|s| s.id.to_ascii_lowercase() == lower) {
            return Ok(apply_ctx(exact.clone()));
        }
        let prefix: Vec<&ModelSpec> = specs
            .iter()
            .filter(|s| s.id.to_ascii_lowercase().starts_with(&lower))
            .collect();
        if prefix.len() == 1 {
            return Ok(apply_ctx(prefix[0].clone()));
        }
        let substr: Vec<&ModelSpec> = specs
            .iter()
            .filter(|s| s.id.to_ascii_lowercase().contains(&lower))
            .collect();
        if substr.len() == 1 {
            return Ok(apply_ctx(substr[0].clone()));
        }
        Err(Error::ModelNotFound(format!("unknown model '{q}'")))
    }

    async fn rpc_models_list(&self, params: &Value) -> Result<Value> {
        let include_all = opt_bool(params, "all").unwrap_or(false);
        let show_hidden = opt_bool(params, "hidden").unwrap_or(false);
        let sort_by = opt_str(params, "sort").unwrap_or("id").to_ascii_lowercase();
        let family_filter = opt_str(params, "family").map(|s| s.to_ascii_lowercase());
        let provider_filter = opt_str(params, "provider")
            .unwrap_or("all")
            .trim()
            .to_ascii_lowercase();

        let (hidden_set, drafters, contexts, sampling) = self
            .overrides
            .read()
            .map(|o| {
                (
                    o.hidden.clone(),
                    o.drafters.clone(),
                    o.contexts.clone(),
                    o.sampling.clone(),
                )
            })
            .unwrap_or_default();

        let loaded_ids: BTreeSet<String> = if let Some(rt) = self.try_runtime().await {
            rt.engine
                .loaded_models()
                .await
                .into_iter()
                .map(|m| m.model_id)
                .collect()
        } else {
            BTreeSet::new()
        };

        let mut specs = self.all_candidate_specs(include_all);

        // Dynamically append TTL-cached live AWS Bedrock & SageMaker models when connected to AWS!
        let wants_aws = !matches!(provider_filter.as_str(), "local" | "hf" | "gguf");
        if wants_aws {
            let mut aws_cfg = self.current_config().aws;
            if aws_cfg.has_credential_source() {
                aws_cfg.enabled = true;
            }
            let ctx = if !global_aws_context().config().enabled && aws_cfg.enabled {
                Arc::new(yggdryl::aws::AwsContext::new(aws_cfg)?)
            } else {
                global_aws_context()
            };
            if ctx.resolve_credentials_sync().is_some()
                || matches!(
                    provider_filter.as_str(),
                    "aws" | "bedrock" | "sagemaker"
                )
            {
                if let Ok(live_aws_models) = yggdryl::aws::discover_aws_llm_models(&ctx).await {
                    for m in live_aws_models {
                        if !specs.iter().any(|existing| existing.id == m.id) {
                            specs.push(m);
                        }
                    }
                }
            }
        }

        let mut rows: Vec<(ModelSpec, yggdryl::hardware::PlacementPlan, bool)> = Vec::new();
        for spec in specs {
            let is_bedrock = matches!(spec.location, ModelLocation::AwsBedrock { .. });
            let is_sagemaker = matches!(spec.location, ModelLocation::AwsSageMaker { .. });
            let is_aws = is_bedrock || is_sagemaker || matches!(spec.location, ModelLocation::AwsS3 { .. });
            let matches_provider = match provider_filter.as_str() {
                "local" => !is_bedrock && !is_sagemaker,
                "aws" => is_aws,
                "bedrock" => is_bedrock,
                "sagemaker" => is_sagemaker,
                _ => true,
            };
            if !matches_provider {
                continue;
            }
            let is_hidden = hidden_set.contains(&spec.id);
            if is_hidden && !show_hidden {
                continue;
            }
            if let Some(ref fam) = family_filter {
                if !spec.family.to_string().to_ascii_lowercase().contains(fam) {
                    continue;
                }
            }
            let plan = self.supervisor.plan_model(&spec);
            rows.push((spec, plan, is_hidden));
        }

        match sort_by.as_str() {
            "speed" | "tok_s" | "tps" => rows.sort_by(|a, b| {
                b.1.estimated_decode_tok_per_sec
                    .partial_cmp(&a.1.estimated_decode_tok_per_sec)
                    .unwrap_or(std::cmp::Ordering::Equal)
            }),
            "size" | "bytes" | "params" => {
                rows.sort_by_key(|r| std::cmp::Reverse(r.0.total_weight_bytes()))
            }
            "intelligence" | "quality" | "rank" => rows.sort_by(|a, b| {
                b.0.geometry()
                    .intelligence_index
                    .partial_cmp(&a.0.geometry().intelligence_index)
                    .unwrap_or(std::cmp::Ordering::Equal)
            }),
            _ => rows.sort_by(|a, b| a.0.id.cmp(&b.0.id)),
        }

        let items: Vec<Value> = rows
            .into_iter()
            .map(|(spec, plan, is_hidden)| {
                let geom = spec.geometry();
                let id = spec.id.clone();
                json!({
                    "spec": spec,
                    "geometry": geom,
                    "plan": plan,
                    "context_window_label": plan.context_window_label(),
                    "loaded": loaded_ids.contains(&id),
                    "hidden": is_hidden,
                    "drafter": drafters.get(&id),
                    "context_override": contexts.get(&id),
                    "sampling_override": sampling.get(&id),
                })
            })
            .collect();

        Ok(json!({
            "count": items.len(),
            "models": items,
        }))
    }

    fn rpc_models_recommend(&self, params: &Value) -> Result<Value> {
        let hidden = self
            .overrides
            .read()
            .map(|o| o.hidden.clone())
            .unwrap_or_default();
        let mut candidates: Vec<ModelSpec> = self
            .all_candidate_specs(true)
            .into_iter()
            .filter(|s| !hidden.contains(&s.id))
            .collect();

        if let Some(fam) = opt_str(params, "family") {
            let fam_l = fam.to_ascii_lowercase();
            candidates.retain(|s| s.family.to_string().to_ascii_lowercase().contains(&fam_l));
        }
        let mut recs = self.supervisor.recommend_models(&candidates);
        if let Some(min_speed) = opt_f64(params, "min_speed") {
            recs.retain(|r| r.plan.estimated_decode_tok_per_sec >= min_speed);
        }
        if let Some(lim) = opt_usize(params, "limit") {
            recs.truncate(lim);
        }
        let topo = self.supervisor.topology();
        Ok(json!({
            "count": recs.len(),
            "recommendations": recs,
            "topology": {
                "is_unified_memory": topo.is_unified_memory,
                "device_vram_available_bytes": topo.device_vram_available_bytes(),
                "host_ram_available_bytes": topo.host_ram_available_bytes(),
                "ssd_available_bytes": topo.ssd_available_bytes(),
            }
        }))
    }

    fn rpc_models_search(&self, params: &Value) -> Result<Value> {
        let query = opt_str(params, "query").unwrap_or("").trim();
        let q_lower = query.to_ascii_lowercase();
        let only_fits = opt_bool(params, "fits").unwrap_or(false);
        let min_speed = opt_f64(params, "min_speed");
        let sort_by = opt_str(params, "sort")
            .unwrap_or("intelligence")
            .to_ascii_lowercase();
        let limit = opt_usize(params, "limit");

        let candidates = self.all_candidate_specs(true);
        let mut matches = Vec::new();
        for spec in candidates {
            let repo_hay = match &spec.location {
                ModelLocation::Hf {
                    repo_id, filename, ..
                } => format!("{repo_id} {filename}"),
                ModelLocation::Local { weights_path, .. } => {
                    weights_path.to_string_lossy().to_string()
                }
                ModelLocation::AwsS3 { bucket, key, .. } => format!("{bucket}/{key}"),
                ModelLocation::AwsBedrock { model_id } => model_id.clone(),
                ModelLocation::AwsSageMaker { endpoint_name } => endpoint_name.clone(),
            };
            let hay = format!(
                "{} {} {} {}",
                spec.id, spec.display_name, spec.family, repo_hay
            )
            .to_ascii_lowercase();
            if !q_lower.is_empty() && !hay.contains(&q_lower) {
                continue;
            }
            let plan = self.supervisor.plan_model(&spec);
            if only_fits && !plan.is_runnable() {
                continue;
            }
            if let Some(ms) = min_speed {
                if plan.estimated_decode_tok_per_sec < ms {
                    continue;
                }
            }
            matches.push((spec, plan));
        }

        // If query looks like `owner/repo[:quant]` and produced no catalog hits, synthesize it live!
        if matches.is_empty() && query.contains('/') && !query.ends_with(".gguf") {
            if let Ok(synth) = synthesize_hf_repo_spec(query) {
                let plan = self.supervisor.plan_model(&synth);
                if (!only_fits || plan.is_runnable())
                    && min_speed.is_none_or(|ms| plan.estimated_decode_tok_per_sec >= ms)
                {
                    matches.push((synth, plan));
                }
            }
        }

        match sort_by.as_str() {
            "speed" | "tok_s" | "tps" => matches.sort_by(|a, b| {
                b.1.estimated_decode_tok_per_sec
                    .partial_cmp(&a.1.estimated_decode_tok_per_sec)
                    .unwrap_or(std::cmp::Ordering::Equal)
            }),
            "size" | "bytes" => matches.sort_by_key(|m| m.0.total_weight_bytes()),
            "id" | "name" => matches.sort_by(|a, b| a.0.id.cmp(&b.0.id)),
            _ => matches.sort_by(|a, b| {
                b.1.is_runnable()
                    .cmp(&a.1.is_runnable())
                    .then_with(|| {
                        b.0.geometry()
                            .intelligence_index
                            .partial_cmp(&a.0.geometry().intelligence_index)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
                    .then_with(|| {
                        b.1.estimated_decode_tok_per_sec
                            .partial_cmp(&a.1.estimated_decode_tok_per_sec)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
            }),
        }

        if let Some(lim) = limit {
            matches.truncate(lim);
        }

        let results: Vec<Value> = matches
            .into_iter()
            .map(|(spec, plan)| {
                let geom = spec.geometry();
                json!({
                    "spec": spec,
                    "geometry": geom,
                    "plan": plan,
                    "context_window_label": plan.context_window_label(),
                })
            })
            .collect();

        Ok(json!({
            "query": query,
            "count": results.len(),
            "results": results,
        }))
    }

    async fn rpc_models_show(&self, params: &Value) -> Result<Value> {
        let raw = required_str(params, "model")?.trim();

        // 1. Check if `raw` points to a `.gguf` or `.safetensors` file/URI!
        let lower = raw.to_ascii_lowercase();
        let looks_like_file = lower.ends_with(".gguf")
            || lower.ends_with(".safetensors")
            || Path::new(raw).is_file()
            || lower.starts_with("file://");

        if looks_like_file {
            let parsed_uri = URI::parse(raw)?;
            let url = parsed_uri.to_url()?;
            let local_path = url
                .as_lrl()
                .and_then(|l| l.to_path().ok())
                .unwrap_or_else(|| PathBuf::from(raw));

            if lower.ends_with(".safetensors") {
                let st = SafetensorsHeaderSummary::inspect_url(&url).await?;
                let spec = synthesize_local_file_spec(&local_path, Some(st.total_elements / 1_000_000));
                let plan = self.supervisor.plan_model(&spec);
                return Ok(json!({
                    "format": "safetensors",
                    "model": spec,
                    "geometry": spec.geometry(),
                    "plan": plan,
                    "context_window_label": plan.context_window_label(),
                    "safetensors_header": st,
                }));
            } else {
                let gguf = GgufHeaderSummary::inspect_url(&url).await?;
                let est_params_m = (gguf.total_elements / 1_000_000).max(1);
                let mut spec = synthesize_local_file_spec(&local_path, Some(est_params_m));
                if let Some(ctx) = gguf.context_length {
                    spec.capabilities.context_length = ctx as usize;
                }
                let plan = self.supervisor.plan_model(&spec);
                return Ok(json!({
                    "format": "gguf",
                    "model": spec,
                    "geometry": spec.geometry(),
                    "plan": plan,
                    "context_window_label": plan.context_window_label(),
                    "gguf_header": gguf,
                }));
            }
        }

        // 2. Registered or extended catalog model ID, OR `owner/repo[:quant]` shorthand
        let spec = match self.resolve_candidate_model(raw) {
            Ok(s) => s,
            Err(_) if raw.contains('/') => synthesize_hf_repo_spec(raw)?,
            Err(e) => return Err(e),
        };

        let model_wrapper = Model::new(spec.clone());
        let gguf_header = model_wrapper.inspect_local_gguf().await.ok().flatten();
        let safetensors_header = if gguf_header.is_none() {
            model_wrapper
                .inspect_local_safetensors()
                .await
                .ok()
                .flatten()
        } else {
            None
        };

        let plan = self.supervisor.plan_model(&spec);
        let (hidden, drafter, context_override, sampling_override) = self
            .overrides
            .read()
            .map(|o| {
                (
                    o.hidden.contains(&spec.id),
                    o.drafters.get(&spec.id).cloned(),
                    o.contexts.get(&spec.id).copied(),
                    o.sampling.get(&spec.id).cloned(),
                )
            })
            .unwrap_or((false, None, None, None));

        Ok(json!({
            "model": spec,
            "geometry": spec.geometry(),
            "plan": plan,
            "context_window_label": plan.context_window_label(),
            "hidden": hidden,
            "drafter": drafter,
            "context_override": context_override,
            "sampling_override": sampling_override,
            "gguf_header": gguf_header,
            "safetensors_header": safetensors_header,
        }))
    }

    async fn rpc_models_pull(&self, params: &Value) -> Result<Value> {
        let raw = required_str(params, "model")?.trim();
        let skip_download = opt_bool(params, "skip_download").unwrap_or(false);
        let force = opt_bool(params, "force").unwrap_or(false);

        let mut spec = match self.resolve_candidate_model(raw) {
            Ok(s) => s,
            Err(_) if raw.contains('/') => synthesize_hf_repo_spec(raw)?,
            Err(e) => return Err(e),
        };

        if let Some(ctx) = opt_usize(params, "context").filter(|&c| c > 0) {
            spec.capabilities.context_length = ctx;
            if let Ok(mut guard) = self.overrides.write() {
                guard.contexts.insert(spec.id.clone(), ctx);
            }
        }
        if let Some(drafter) = opt_str(params, "drafter").filter(|d| !d.trim().is_empty()) {
            if let Ok(mut guard) = self.overrides.write() {
                guard
                    .drafters
                    .insert(spec.id.clone(), drafter.trim().to_string());
            }
        }

        self.registry.register(Arc::new(Model::new(spec.clone())));
        if let Ok(mut guard) = self.overrides.write() {
            guard.custom_specs.insert(spec.id.clone(), spec.clone());
        }
        self.persist_overrides_best_effort();
        if let Some(rt) = self.try_runtime().await {
            let _ = rt.agents.ensure_default_model_agents();
        }

        let plan = self.supervisor.plan_model(&spec);
        if skip_download {
            return Ok(json!({
                "model": spec,
                "registered": true,
                "downloaded": false,
                "plan": plan,
            }));
        }

        let cfg = self.current_config();
        let cache: Arc<dyn BaseCache> = Arc::new(DiskCache::open(&cfg.cache)?);
        if force {
            if let ModelLocation::Hf {
                repo_id,
                filename,
                revision,
                ..
            } = &spec.location
            {
                if let Ok(loc) = URL::hf_locator(repo_id, revision, filename) {
                    let key: CacheKey = loc.into();
                    let _ = cache.remove(&key);
                }
            }
        }
        let hf_src: Arc<dyn BaseSource> =
            Arc::new(HfSource::new(cfg.hf.clone(), Arc::clone(&cache))?);
        let aws_src: Arc<dyn BaseSource> = Arc::new(yggdryl::aws::AwsSource::with_context(
            global_aws_context(),
            Arc::clone(&cache),
        ));
        let router = SourceRouter::new(vec![hf_src, aws_src]);
        let artifact = router.resolve_any(&spec, None).await?;

        Ok(json!({
            "model": spec,
            "registered": true,
            "downloaded": true,
            "artifact": artifact,
            "plan": plan,
        }))
    }

    fn rpc_models_register(&self, params: &Value) -> Result<Value> {
        let id = required_str(params, "id")?.trim().to_string();
        if id.is_empty() {
            return Err(Error::Config("model 'id' cannot be empty".to_string()));
        }
        let source_uri = required_str(params, "source_uri")?.trim();
        let location = ModelLocation::from_uri(source_uri)?;

        let family = opt_str(params, "family")
            .map(parse_model_family)
            .unwrap_or_else(|| infer_family_from_name(&id));
        let precision = opt_str(params, "precision")
            .map(parse_model_precision)
            .unwrap_or_else(|| infer_precision_from_name(source_uri));

        let inferred_params_m = match &location {
            ModelLocation::Local { weights_path, .. } => std::fs::metadata(weights_path)
                .ok()
                .map(|m| {
                    let bpp = precision.bytes_per_param().max(0.5);
                    ((m.len() as f64) / bpp / 1_000_000.0).ceil() as u64
                })
                .unwrap_or(135)
                .max(1),
            _ => 1_000,
        };
        let params_millions = opt_u64(params, "params_millions")
            .filter(|&p| p > 0)
            .unwrap_or(inferred_params_m);
        let context_length = opt_usize(params, "context_length")
            .filter(|&c| c > 0)
            .unwrap_or(4096);
        let display_name = opt_str(params, "display_name")
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.to_string())
            .unwrap_or_else(|| id.clone());

        let spec = ModelSpec {
            id: id.clone(),
            display_name,
            family,
            precision,
            params_millions,
            location,
            cloud_fallback_id: None,
            capabilities: ModelCapabilities {
                chat: true,
                streaming: true,
                tool_calling: true,
                context_length,
            },
        };

        self.registry.register(Arc::new(Model::new(spec.clone())));
        if let Ok(mut guard) = self.overrides.write() {
            guard.custom_specs.insert(id, spec.clone());
        }
        self.persist_overrides_best_effort();

        let plan = self.supervisor.plan_model(&spec);
        Ok(json!({
            "registered": true,
            "model": spec,
            "plan": plan,
        }))
    }

    async fn rpc_models_load(&self, params: &Value) -> Result<Value> {
        let model_q = required_str(params, "model")?;
        if let Some(ctx) = opt_usize(params, "context").filter(|&c| c > 0) {
            let _ = self.rpc_models_context(&json!({ "model": model_q, "context": ctx }))?;
        }
        let spec = self.resolve_candidate_model(model_q)?;
        self.registry.register(Arc::new(Model::new(spec.clone())));

        let rt = self.ensure_runtime().await?;
        let _ = rt.agents.ensure_default_model_agents();
        self.ensure_model_ready_for_inference(&rt, &spec)?;

        let artifact = match &spec.location {
            ModelLocation::Local {
                weights_path,
                tokenizer_path,
            } => ModelArtifact {
                spec: spec.clone(),
                weights_path: Some(weights_path.clone()),
                tokenizer_path: tokenizer_path.clone(),
                from_cache: true,
            },
            _ => rt.source.resolve_any(&spec, None).await?,
        };
        let loaded = rt.engine.load_model(&artifact).await?;
        let plan = self.supervisor.plan_model(&spec);
        Ok(json!({
            "loaded": loaded,
            "plan": plan,
        }))
    }

    async fn rpc_models_stop(&self, params: &Value) -> Result<Value> {
        let target_opt = opt_str(params, "model").filter(|s| !s.trim().is_empty());
        let mut unloaded: Vec<String> = Vec::new();

        if let Some(rt) = self.try_runtime().await {
            if let Some(m_q) = target_opt {
                let id = self
                    .resolve_candidate_model(m_q)
                    .map(|s| s.id)
                    .unwrap_or_else(|_| m_q.to_string());
                rt.engine.unload_model(&id).await?;
                self.supervisor.release_model(&id);
                unloaded.push(id);
            } else {
                for m in rt.engine.loaded_models().await {
                    rt.engine.unload_model(&m.model_id).await?;
                    self.supervisor.release_model(&m.model_id);
                    unloaded.push(m.model_id);
                }
            }
            let remaining = rt.engine.loaded_models().await;
            return Ok(json!({
                "unloaded": unloaded,
                "remaining_loaded": remaining,
            }));
        }

        if let Some(m_q) = target_opt {
            self.supervisor.release_model(m_q);
            unloaded.push(m_q.to_string());
        }
        Ok(json!({
            "unloaded": unloaded,
            "remaining_loaded": [],
        }))
    }

    async fn rpc_models_rm(&self, params: &Value) -> Result<Value> {
        let raw = required_str(params, "model")?.trim();
        let id = self
            .resolve_candidate_model(raw)
            .map(|s| s.id)
            .unwrap_or_else(|_| raw.to_string());

        if let Some(rt) = self.try_runtime().await {
            let _ = rt.engine.unload_model(&id).await;
        }
        self.supervisor.release_model(&id);
        let removed_reg = self.registry.remove(&id).is_some();
        if let Ok(mut guard) = self.overrides.write() {
            guard.custom_specs.remove(&id);
            guard.contexts.remove(&id);
            guard.drafters.remove(&id);
            guard.sampling.remove(&id);
            guard.hidden.remove(&id);
        }
        self.persist_overrides_best_effort();

        Ok(json!({
            "model": id,
            "removed": removed_reg,
        }))
    }

    fn rpc_models_set_hidden(&self, params: &Value, hidden: bool) -> Result<Value> {
        let raw = required_str(params, "model")?.trim();
        let id = self
            .resolve_candidate_model(raw)
            .map(|s| s.id)
            .unwrap_or_else(|_| raw.to_string());
        if let Ok(mut guard) = self.overrides.write() {
            if hidden {
                guard.hidden.insert(id.clone());
            } else {
                guard.hidden.remove(&id);
            }
        }
        self.persist_overrides_best_effort();
        Ok(json!({
            "model": id,
            "hidden": hidden,
        }))
    }

    fn rpc_models_drafter(&self, params: &Value) -> Result<Value> {
        let raw = required_str(params, "model")?.trim();
        let spec = self.resolve_candidate_model(raw)?;
        let drafter_opt = opt_str(params, "drafter").map(|s| s.trim().to_string());

        let effective = if let Some(d) = drafter_opt {
            if d.is_empty() || d.eq_ignore_ascii_case("none") || d.eq_ignore_ascii_case("off") {
                if let Ok(mut guard) = self.overrides.write() {
                    guard.drafters.remove(&spec.id);
                }
                None
            } else {
                if let Ok(mut guard) = self.overrides.write() {
                    guard.drafters.insert(spec.id.clone(), d.clone());
                }
                Some(d)
            }
        } else {
            self.overrides
                .read()
                .ok()
                .and_then(|o| o.drafters.get(&spec.id).cloned())
                .or_else(|| spec.geometry().drafter_model_id)
        };
        self.persist_overrides_best_effort();

        Ok(json!({
            "model": spec.id,
            "drafter": effective,
            "default_speculative_method": spec.geometry().speculative_method,
        }))
    }

    fn rpc_models_context(&self, params: &Value) -> Result<Value> {
        let raw = required_str(params, "model")?.trim();
        let mut spec = self.resolve_candidate_model(raw)?;

        if let Some(ctx) = opt_usize(params, "context") {
            if ctx == 0 {
                if let Ok(mut guard) = self.overrides.write() {
                    guard.contexts.remove(&spec.id);
                }
            } else {
                spec.capabilities.context_length = ctx;
                self.registry.register(Arc::new(Model::new(spec.clone())));
                if let Ok(mut guard) = self.overrides.write() {
                    guard.contexts.insert(spec.id.clone(), ctx);
                }
            }
            self.persist_overrides_best_effort();
        }

        let plan = self.supervisor.plan_model(&spec);
        Ok(json!({
            "model": spec.id,
            "context_length": spec.capabilities.context_length,
            "served_context_tokens": plan.served_context_tokens,
            "context_window_label": plan.context_window_label(),
            "plan": plan,
        }))
    }

    fn rpc_models_sampling(&self, params: &Value) -> Result<Value> {
        let raw = required_str(params, "model")?.trim();
        let spec = self.resolve_candidate_model(raw)?;

        if opt_bool(params, "reset").unwrap_or(false) {
            if let Ok(mut guard) = self.overrides.write() {
                guard.sampling.remove(&spec.id);
            }
            self.persist_overrides_best_effort();
            return Ok(json!({
                "model": spec.id,
                "reset": true,
                "sampling": self.effective_sampling_for(&spec.id),
            }));
        }

        let mut cfg = self.effective_sampling_for(&spec.id);
        let mut mutated = false;
        if let Some(t) = opt_f64(params, "temperature") {
            cfg.temperature = t;
            mutated = true;
        }
        if let Some(tp) = opt_f64(params, "top_p") {
            cfg.top_p = tp;
            mutated = true;
        }
        if let Some(rp) =
            opt_f64(params, "repetition_penalty").or_else(|| opt_f64(params, "repeat_penalty"))
        {
            cfg.repeat_penalty = rp as f32;
            mutated = true;
        }
        if let Some(mt) = opt_usize(params, "max_tokens") {
            cfg.max_tokens = mt.max(1);
            mutated = true;
        }

        let cfg = cfg.sanitized();
        if mutated {
            if let Ok(mut guard) = self.overrides.write() {
                guard.sampling.insert(spec.id.clone(), cfg.clone());
            }
            self.persist_overrides_best_effort();
        }

        Ok(json!({
            "model": spec.id,
            "sampling": cfg,
        }))
    }

    fn rpc_models_folders(&self, params: &Value) -> Result<Value> {
        let action = opt_str(params, "action")
            .unwrap_or("list")
            .to_ascii_lowercase();
        let mut folders = self.read_watched_folders();

        match action.as_str() {
            "list" => {}
            "add" => {
                let p = required_str(params, "path")?.trim();
                let canonical = std::fs::canonicalize(p)
                    .unwrap_or_else(|_| PathBuf::from(p))
                    .to_string_lossy()
                    .replace('\\', "/");
                if !folders.iter().any(|f| f.eq_ignore_ascii_case(&canonical)) {
                    folders.push(canonical);
                    self.write_watched_folders(&folders)?;
                }
            }
            "remove" | "rm" => {
                let p = required_str(params, "path")?.trim();
                let canonical = std::fs::canonicalize(p)
                    .unwrap_or_else(|_| PathBuf::from(p))
                    .to_string_lossy()
                    .replace('\\', "/");
                folders.retain(|f| {
                    !f.eq_ignore_ascii_case(&canonical) && !f.eq_ignore_ascii_case(p)
                });
                self.write_watched_folders(&folders)?;
            }
            other => {
                return Err(Error::Config(format!(
                    "unknown models.folders action '{other}' (expected list|add|remove)"
                )));
            }
        }

        let discovered = self.discover_models_in_watched_folders();
        Ok(json!({
            "action": action,
            "folders_file": self.model_folders_file().to_string_lossy(),
            "folders": folders,
            "discovered_count": discovered.len(),
            "discovered_models": discovered,
        }))
    }

    fn rpc_models_families(&self) -> Result<Value> {
        let specs = self.all_candidate_specs(true);
        let families = [
            (ModelFamily::Llama, false, "llama3"),
            (ModelFamily::SmolLm, false, "chatml"),
            (ModelFamily::Qwen2, false, "chatml"),
            (ModelFamily::Qwen3, false, "chatml"),
            (ModelFamily::Qwen3Moe, true, "chatml"),
            (ModelFamily::DeepSeek, true, "deepseek"),
            (ModelFamily::Mistral, false, "mistral_inst"),
            (ModelFamily::Mixtral, true, "mistral_inst"),
            (ModelFamily::Gemma, false, "gemma"),
            (ModelFamily::Glm, true, "chatml"),
            (ModelFamily::Nemotron, true, "chatml"),
            (ModelFamily::Claude, false, "bedrock_messages"),
            (ModelFamily::AmazonNova, false, "bedrock_converse"),
        ];
        let rows: Vec<Value> = families
            .iter()
            .map(|(fam, supports_moe, template)| {
                let count = specs.iter().filter(|s| &s.family == fam).count();
                json!({
                    "family": fam.to_string(),
                    "supports_moe": supports_moe,
                    "prompt_template": template,
                    "catalog_models": count,
                })
            })
            .collect();
        Ok(json!({
            "count": rows.len(),
            "families": rows,
        }))
    }

    // =========================================================================
    // 3. Engine (`engine.*`)
    // =========================================================================

    fn ledger_snapshot_json(&self) -> Value {
        let is_unified = self.supervisor.topology().is_unified_memory;
        self.supervisor
            .with_ledger(|ledger| {
                let stores: Vec<Value> = [
                    PhysicalStoreKind::DeviceVram,
                    PhysicalStoreKind::HostRam,
                    PhysicalStoreKind::VolumeSsd,
                ]
                .into_iter()
                .filter_map(|kind| {
                    let cap = ledger.capacity_bytes(kind);
                    if cap == 0 {
                        return None;
                    }
                    Some(json!({
                        "store": kind,
                        "capacity_bytes": cap,
                        "committed_bytes": ledger.committed_bytes(kind),
                        "cache_bytes": ledger.cache_bytes(kind),
                        "used_bytes": ledger.used_bytes(kind),
                        "available_bytes": ledger.available_bytes(kind),
                    }))
                })
                .collect();
                json!({
                    "is_unified_memory": is_unified,
                    "stores": stores,
                    "entries": ledger.entries(),
                })
            })
            .unwrap_or(Value::Null)
    }

    async fn rpc_engine_status(&self) -> Result<Value> {
        let cfg = self.current_config();
        let topo = self.supervisor.topology();
        let (loaded, snapshots, metrics) = if let Some(rt) = self.try_runtime().await {
            (
                rt.engine.loaded_models().await,
                rt.engine.live_snapshots().await,
                serde_json::to_value(rt.engine.metrics())?,
            )
        } else {
            (Vec::new(), Vec::new(), Value::Null)
        };
        Ok(json!({
            "goal": cfg.scheduler.goal,
            "topology": topo,
            "memory_limits": self.supervisor.memory_limits(),
            "active_devices": self.supervisor.active_devices(),
            "loaded_models": loaded,
            "backends": snapshots,
            "metrics": metrics,
            "ledger": self.ledger_snapshot_json(),
        }))
    }

    fn rpc_engine_ledger(&self) -> Result<Value> {
        Ok(self.ledger_snapshot_json())
    }

    fn rpc_engine_admit(&self, params: &Value) -> Result<Value> {
        let model_q = opt_str(params, "model")
            .or_else(|| opt_str(params, "model_id"))
            .ok_or_else(|| Error::Config("engine.admit requires 'model'".to_string()))?;
        let mut spec = self.resolve_candidate_model(model_q)?;
        let prompt_tokens = opt_usize(params, "prompt_tokens").unwrap_or(1024);
        let max_tokens = opt_usize(params, "max_tokens").unwrap_or(512);
        if let Some(requested_ctx) = opt_usize(params, "requested_context_tokens").filter(|&c| c > 0)
        {
            spec.capabilities.context_length = requested_ctx;
        }

        let reservation = self
            .supervisor
            .admit_model(&spec, prompt_tokens, max_tokens)?;
        self.supervisor.mark_model_idle(&spec.id, true);
        Ok(json!({
            "model": spec.id,
            "reservation": reservation,
            "ledger": self.ledger_snapshot_json(),
        }))
    }

    async fn rpc_engine_flex(&self, params: &Value) -> Result<Value> {
        let model_opt = opt_str(params, "model").or_else(|| opt_str(params, "model_id"));
        let reclaimed_bytes = self.supervisor.flex_idle(model_opt);
        Ok(json!({
            "model": model_opt,
            "reclaimed_bytes": reclaimed_bytes,
            "ledger": self.ledger_snapshot_json(),
        }))
    }

    async fn rpc_engine_goal(&self, params: &Value) -> Result<Value> {
        if let Some(raw_goal) = opt_str(params, "goal").filter(|s| !s.trim().is_empty()) {
            let goal = raw_goal
                .parse::<OptimizationGoal>()
                .map_err(Error::Config)?;
            if let Ok(mut cfg) = self.config.write() {
                cfg.scheduler.goal = goal;
            }
            if let Some(rt) = self.try_runtime().await {
                rt.engine.set_goal(goal);
                if let Ok(mut rcfg) = rt.config.write() {
                    rcfg.scheduler.goal = goal;
                }
            }
        }
        let goal = self.current_config().scheduler.goal;
        Ok(json!({
            "goal": goal,
        }))
    }

    async fn rpc_engine_improve(&self, params: &Value) -> Result<Value> {
        let rt = self.ensure_runtime().await?;
        let base_id = match opt_str(params, "model").or_else(|| opt_str(params, "base_model")) {
            Some(m) => self.resolve_candidate_model(m)?.id,
            None => rt.agents.active().context().await.model_id,
        };
        let mut ref_cfg = self.current_config().refinement;
        if let Some(preset_str) = opt_str(params, "preset") {
            let p = match preset_str.to_ascii_lowercase().as_str() {
                "compact" => RefinementPreset::Compact,
                "ultra" | "ultra_shrink" => RefinementPreset::UltraShrink,
                "high_fidelity" | "hq" => RefinementPreset::HighFidelity,
                "yggdryl" | "yggdryl_tuned" | "project" => RefinementPreset::YggdrylTuned,
                _ => RefinementPreset::Balanced,
            };
            ref_cfg = p.to_config();
        }
        let base_model = rt.registry.get(&base_id)?;
        let artifact = match &base_model.spec().location {
            ModelLocation::Local {
                weights_path,
                tokenizer_path,
            } => ModelArtifact {
                spec: base_model.spec().clone(),
                weights_path: Some(weights_path.clone()),
                tokenizer_path: tokenizer_path.clone(),
                from_cache: true,
            },
            _ => rt.source.resolve_any(base_model.spec(), None).await?,
        };
        let report = rt
            .improver
            .build_project_local_model_with_memory(
                &artifact,
                &ref_cfg,
                Some(&rt.memory),
                Some(&rt.moe),
            )
            .await?;
        let _ = rt.agents.ensure_default_model_agents();
        Ok(serde_json::to_value(report)?)
    }

    async fn rpc_engine_benchmark(&self, params: &Value) -> Result<Value> {
        let rt = self.ensure_runtime().await?;
        let active_id = rt.agents.active().context().await.model_id;
        let base_id = opt_str(params, "base_model")
            .or_else(|| opt_str(params, "model"))
            .unwrap_or(&active_id);
        let refined_id = opt_str(params, "refined_model").unwrap_or_else(|| {
            if rt.registry.get(PROJECT_MODEL_ID).is_ok() {
                PROJECT_MODEL_ID
            } else {
                base_id
            }
        });
        let cases: Vec<BenchmarkCase> = params
            .get("cases")
            .and_then(|v| serde_json::from_value::<Vec<BenchmarkCase>>(v.clone()).ok())
            .unwrap_or_default();
        let engine_arc: Arc<dyn BaseEngine> = Arc::clone(&rt.engine) as Arc<dyn BaseEngine>;
        let rep = rt
            .improver
            .benchmark_models(&engine_arc, base_id, refined_id, &cases)
            .await?;
        Ok(serde_json::to_value(rep)?)
    }

    // =========================================================================
    // 4. Managed Agents (`agents.*`)
    // =========================================================================

    async fn rpc_agents_list(&self) -> Result<Value> {
        let rt = self.ensure_runtime().await?;
        let summaries = rt.agents.list_agents().await;
        let active = rt.agents.active().context().await;
        Ok(json!({
            "active_agent": active.name,
            "active_uri": active.uri.canonical_string(),
            "count": summaries.len(),
            "agents": summaries,
        }))
    }

    async fn rpc_agents_inspect(&self, params: &Value) -> Result<Value> {
        let rt = self.ensure_runtime().await?;
        let agent = match opt_str(params, "agent") {
            Some(q) if !q.trim().is_empty() => rt.agents.resolve_agent(q)?,
            _ => rt.agents.active(),
        };
        let ctx = agent.context().await;
        let children: Vec<_> = agent.children().into_iter().map(|c| c.child_summary()).collect();
        Ok(json!({
            "context": ctx,
            "profile": agent.profile(),
            "stats": agent.stats(),
            "mode": agent.mode(),
            "active_branch": agent.active_memory_branch(),
            "branches": agent.memory_branches(),
            "generation_config": agent.generation_config(),
            "tools": agent.available_tools(),
            "children": children,
        }))
    }

    async fn rpc_agents_tree(&self, params: &Value) -> Result<Value> {
        let rt = self.ensure_runtime().await?;
        let agent = match opt_str(params, "agent") {
            Some(q) if !q.trim().is_empty() => rt.agents.resolve_agent(q)?,
            _ => rt.agents.active(),
        };
        let _ = rt.agents.seed_default_specialists(&agent);
        let lines = agent.render_tree_lines();
        Ok(json!({
            "root": agent.name(),
            "uri": agent.uri().canonical_string(),
            "total_agents": agent.total_agent_count(),
            "max_depth": agent.max_depth(),
            "lines": lines,
            "tree": lines.join("\n"),
        }))
    }

    async fn rpc_agents_use(&self, params: &Value) -> Result<Value> {
        let rt = self.ensure_runtime().await?;
        let query = required_str(params, "agent")?;
        let active = rt.agents.set_active(query)?;
        Ok(json!({
            "active": active.context().await,
        }))
    }

    async fn rpc_agents_create(&self, params: &Value) -> Result<Value> {
        let rt = self.ensure_runtime().await?;
        let name = opt_str(params, "name")
            .or_else(|| opt_str(params, "uri"))
            .ok_or_else(|| Error::Config("agents.create requires 'name'".to_string()))?;
        let model = opt_str(params, "model").or_else(|| opt_str(params, "model_id"));
        let sys_prompt = opt_str(params, "system_prompt")
            .or_else(|| opt_str(params, "system"))
            .map(ToString::to_string);
        let kind = if opt_str(params, "kind").is_none() && opt_bool(params, "template") == Some(true)
        {
            yggdryl::agent::AgentKind::Template
        } else {
            parse_agent_kind(opt_str(params, "kind"))
        };
        let created = rt.agents.create_agent(name, model, sys_prompt, kind).await?;
        if opt_bool(params, "activate").unwrap_or(false) {
            let _ = rt.agents.set_active(&created.uri().canonical_string());
        }
        Ok(json!({
            "agent": created.context().await,
        }))
    }

    async fn rpc_agents_fork(&self, params: &Value) -> Result<Value> {
        let rt = self.ensure_runtime().await?;
        let source = opt_str(params, "source").or_else(|| opt_str(params, "from"));
        let forked = if let Some(dest) = opt_str(params, "name")
            .or_else(|| opt_str(params, "dest"))
            .or_else(|| opt_str(params, "target"))
            .filter(|s| !s.trim().is_empty())
        {
            let kind = parse_agent_kind(opt_str(params, "kind"));
            rt.agents.fork_agent(source, dest, kind).await?
        } else {
            rt.agents.self_replicate(source).await?
        };
        if opt_bool(params, "activate").unwrap_or(false) {
            let _ = rt.agents.set_active(&forked.uri().canonical_string());
        }
        Ok(json!({
            "agent": forked.context().await,
        }))
    }

    async fn rpc_agents_delete(&self, params: &Value) -> Result<Value> {
        let rt = self.ensure_runtime().await?;
        let query = required_str(params, "agent")?;
        let deleted_uri = rt.agents.delete_agent(query).await?;
        Ok(json!({
            "deleted": true,
            "uri": deleted_uri.canonical_string(),
        }))
    }

    async fn rpc_agents_gc(&self, params: &Value) -> Result<Value> {
        let rt = self.ensure_runtime().await?;
        let ttl = opt_u64(params, "idle_ttl_secs").unwrap_or(DEFAULT_AGENT_IDLE_TTL_SECS);
        let max_custom =
            opt_usize(params, "max_custom_agents").unwrap_or(DEFAULT_MAX_CUSTOM_AGENTS);
        let rep = rt.agents.gc_agents(ttl, max_custom).await?;
        Ok(serde_json::to_value(rep)?)
    }

    async fn rpc_agents_mode(&self, params: &Value) -> Result<Value> {
        let rt = self.ensure_runtime().await?;
        let agent = match opt_str(params, "agent") {
            Some(q) if !q.trim().is_empty() => rt.agents.resolve_agent(q)?,
            _ => rt.agents.active(),
        };
        if let Some(m_raw) = opt_str(params, "mode") {
            let mode = match m_raw.trim().to_ascii_lowercase().as_str() {
                "autonomous" | "auto" => AgentMode::Autonomous,
                "guided" | "manual" => AgentMode::Guided,
                other => {
                    return Err(Error::Config(format!(
                        "invalid agent mode '{other}' (expected guided|autonomous)"
                    )));
                }
            };
            agent.set_mode(mode);
            let _ = agent.save_dirty_best_effort().await;
        }
        Ok(json!({
            "agent": agent.name(),
            "mode": agent.mode(),
        }))
    }

    async fn rpc_agents_tune(&self, params: &Value) -> Result<Value> {
        let rt = self.ensure_runtime().await?;
        let agent = match opt_str(params, "agent") {
            Some(q) if !q.trim().is_empty() => rt.agents.resolve_agent(q)?,
            _ => rt.agents.active(),
        };
        if let Some(m) = opt_str(params, "model").or_else(|| opt_str(params, "model_id")) {
            let _ = agent.set_model(m).await?;
        }
        if let Some(sp) = opt_str(params, "system_prompt").or_else(|| opt_str(params, "system")) {
            agent.set_system_prompt(sp.to_string()).await;
        }
        let mut g = agent.generation_config();
        let mut g_changed = false;
        if let Some(t) = opt_f64(params, "temperature") {
            g.temperature = t;
            g_changed = true;
        }
        if let Some(tp) = opt_f64(params, "top_p") {
            g.top_p = tp;
            g_changed = true;
        }
        if let Some(rp) =
            opt_f64(params, "repeat_penalty").or_else(|| opt_f64(params, "repetition_penalty"))
        {
            g.repeat_penalty = rp as f32;
            g_changed = true;
        }
        if let Some(mt) = opt_usize(params, "max_tokens") {
            g.max_tokens = mt.max(1);
            g_changed = true;
        }
        if g_changed {
            agent.set_generation_config(g);
        }
        if let Some(ctx_tokens) =
            opt_usize(params, "max_context_tokens").or_else(|| opt_usize(params, "context"))
        {
            agent.set_max_context_tokens(ctx_tokens);
        } else if opt_bool(params, "scale_context").unwrap_or(false)
            || opt_str(params, "context")
                .map(|s| s.eq_ignore_ascii_case("auto"))
                .unwrap_or(false)
        {
            let topo = self.supervisor.topology();
            let _ = agent.scale_context_to_topology(Some(&topo));
        }
        let _ = agent.save_dirty_best_effort().await;
        Ok(json!({
            "context": agent.context().await,
            "generation_config": agent.generation_config(),
        }))
    }

    async fn rpc_agents_child(&self, params: &Value) -> Result<Value> {
        let rt = self.ensure_runtime().await?;
        let parent = match opt_str(params, "agent").or_else(|| opt_str(params, "parent")) {
            Some(q) if !q.trim().is_empty() => rt.agents.resolve_agent(q)?,
            _ => rt.agents.active(),
        };
        let _ = rt.agents.seed_default_specialists(&parent);
        let action = opt_str(params, "action")
            .unwrap_or("list")
            .to_ascii_lowercase();
        let resolve_child_name = || {
            opt_str(params, "name")
                .or_else(|| opt_str(params, "child"))
                .ok_or_else(|| Error::Config("agents.child requires 'name' or 'child'".to_string()))
        };

        match action.as_str() {
            "list" => {
                let kids: Vec<_> = parent
                    .children()
                    .into_iter()
                    .map(|c| c.child_summary())
                    .collect();
                Ok(json!({
                    "parent": parent.name(),
                    "count": kids.len(),
                    "children": kids,
                }))
            }
            "add" | "create" => {
                let name = resolve_child_name()?;
                let topic = opt_str(params, "topic")
                    .or_else(|| opt_str(params, "specialty"))
                    .unwrap_or(name);
                let domain = opt_str(params, "domain")
                    .or_else(|| opt_str(params, "specialty"))
                    .and_then(|d| d.parse::<ContextCategory>().ok())
                    .unwrap_or(ContextCategory::Coding);
                let model = opt_str(params, "model").or_else(|| opt_str(params, "model_id"));
                let keywords = opt_string_vec(params, "keywords").unwrap_or_default();
                let directive = opt_str(params, "directive")
                    .or_else(|| opt_str(params, "system"))
                    .or_else(|| opt_str(params, "system_prompt"))
                    .unwrap_or("Respond concisely and verify results.");
                let child = rt
                    .agents
                    .create_nested_child(&parent, name, topic, domain, model, keywords, directive)
                    .await?;
                Ok(json!({
                    "parent": parent.name(),
                    "child": child.child_summary(),
                }))
            }
            "remove" | "delete" | "rm" => {
                let name = resolve_child_name()?;
                let removed = parent.delete_child(name).await?;
                Ok(json!({
                    "parent": parent.name(),
                    "name": name,
                    "removed": removed,
                }))
            }
            "inspect" | "show" => {
                let name = resolve_child_name()?;
                let child = parent
                    .get_child(name)
                    .ok_or_else(|| Error::Agent(format!("child agent '{name}' not found")))?;
                Ok(json!({
                    "parent": parent.name(),
                    "summary": child.child_summary(),
                    "context": child.context().await,
                    "profile": child.profile(),
                }))
            }
            "update" => {
                let name = resolve_child_name()?;
                let patch = AgentChildUpdate {
                    model_id: opt_str(params, "model")
                        .or_else(|| opt_str(params, "model_id"))
                        .map(ToString::to_string),
                    topic: opt_str(params, "topic")
                        .or_else(|| opt_str(params, "specialty"))
                        .map(ToString::to_string),
                    domain: opt_str(params, "domain")
                        .or_else(|| opt_str(params, "specialty"))
                        .and_then(|d| d.parse::<ContextCategory>().ok()),
                    keywords: opt_string_vec(params, "keywords"),
                    compact_directive: opt_str(params, "directive").map(ToString::to_string),
                    system_prompt: opt_str(params, "system_prompt")
                        .or_else(|| opt_str(params, "system"))
                        .map(ToString::to_string),
                };
                let summary = parent.update_child(name, patch).await?;
                Ok(json!({
                    "parent": parent.name(),
                    "child": summary,
                }))
            }
            other => Err(Error::Config(format!(
                "unknown agents.child action '{other}' (expected list|add|remove|inspect|show|update)"
            ))),
        }
    }

    async fn rpc_agents_route(&self, params: &Value) -> Result<Value> {
        let rt = self.ensure_runtime().await?;
        let parent = match opt_str(params, "agent") {
            Some(q) if !q.trim().is_empty() => rt.agents.resolve_agent(q)?,
            _ => rt.agents.active(),
        };
        let _ = rt.agents.seed_default_specialists(&parent);
        let prompt = opt_str(params, "prompt")
            .or_else(|| opt_str(params, "task"))
            .ok_or_else(|| Error::Config("agents.route requires 'prompt'".to_string()))?;
        let route = parent.route_recursive(prompt);
        Ok(json!({
            "path_names": route.path_names,
            "path_uris": route.path_uris.iter().map(|u| u.canonical_string()).collect::<Vec<_>>(),
            "target_name": route.target.name(),
            "target_uri": route.target.uri().canonical_string(),
            "domain": route.domain.as_str(),
            "confidence": route.confidence,
            "depth": route.depth,
        }))
    }

    async fn rpc_agents_delegate(&self, params: &Value) -> Result<Value> {
        let rt = self.ensure_runtime().await?;
        let parent = match opt_str(params, "agent") {
            Some(q) if !q.trim().is_empty() => rt.agents.resolve_agent(q)?,
            _ => rt.agents.active(),
        };
        let task = opt_str(params, "task")
            .or_else(|| opt_str(params, "prompt"))
            .ok_or_else(|| Error::Config("agents.delegate requires 'task'".to_string()))?;
        let res = rt.agents.delegate_a2a(&parent, task).await?;
        Ok(serde_json::to_value(res)?)
    }

    async fn rpc_agents_optimize(&self, params: &Value) -> Result<Value> {
        let rt = self.ensure_runtime().await?;
        let parent = match opt_str(params, "agent") {
            Some(q) if !q.trim().is_empty() => rt.agents.resolve_agent(q)?,
            _ => rt.agents.active(),
        };
        let rep = parent.optimize_hierarchy();
        Ok(serde_json::to_value(rep)?)
    }

    async fn rpc_agents_history(&self, params: &Value) -> Result<Value> {
        let rt = self.ensure_runtime().await?;
        let agent = match opt_str(params, "agent") {
            Some(q) if !q.trim().is_empty() => rt.agents.resolve_agent(q)?,
            _ => rt.agents.active(),
        };
        let mut hist = agent.history().await;
        if let Some(lim) = opt_usize(params, "limit") {
            if hist.len() > lim {
                hist = hist.split_off(hist.len() - lim);
            }
        }
        Ok(json!({
            "agent": agent.name(),
            "count": hist.len(),
            "messages": hist,
        }))
    }

    async fn rpc_agents_undo(&self, params: &Value) -> Result<Value> {
        let rt = self.ensure_runtime().await?;
        let agent = match opt_str(params, "agent") {
            Some(q) if !q.trim().is_empty() => rt.agents.resolve_agent(q)?,
            _ => rt.agents.active(),
        };
        let popped = agent.pop_last_turn().await;
        Ok(json!({
            "agent": agent.name(),
            "undone_prompt": popped,
            "remaining_messages": agent.history().await.len(),
        }))
    }

    async fn rpc_agents_clear(&self, params: &Value) -> Result<Value> {
        let rt = self.ensure_runtime().await?;
        let agent = match opt_str(params, "agent") {
            Some(q) if !q.trim().is_empty() => rt.agents.resolve_agent(q)?,
            _ => rt.agents.active(),
        };
        agent.clear_history().await;
        Ok(json!({
            "agent": agent.name(),
            "cleared": true,
        }))
    }

    async fn rpc_agents_consolidate(&self, params: &Value) -> Result<Value> {
        let rt = self.ensure_runtime().await?;
        let agent = match opt_str(params, "agent") {
            Some(q) if !q.trim().is_empty() => rt.agents.resolve_agent(q)?,
            _ => rt.agents.active(),
        };
        let default_base = agent.context().await.model_id;
        let base_model = opt_str(params, "base_model").unwrap_or(&default_base);
        let ref_cfg = self.current_config().refinement;
        let rep = rt
            .agents
            .consolidate_to_model(&agent, base_model, &ref_cfg)
            .await?;
        Ok(serde_json::to_value(rep)?)
    }

    async fn rpc_agents_reflections(&self, params: &Value) -> Result<Value> {
        let rt = self.ensure_runtime().await?;
        let limit = opt_usize(params, "limit").unwrap_or(50);
        let events = rt.hub.recent(limit);
        Ok(json!({
            "count": events.len(),
            "stats": rt.hub.stats(),
            "events": events,
        }))
    }

    async fn rpc_agents_moe(&self, params: &Value) -> Result<Value> {
        if let Some(rt) = self.try_runtime().await {
            let snapshots = rt.moe.snapshots();
            if let Some(prompt) = opt_str(params, "prompt").filter(|s| !s.trim().is_empty()) {
                let fallback = rt.agents.active().context().await.model_id;
                let avail_ram = self.supervisor.topology().host_ram_available_bytes();
                let aws_ready = self.current_config().aws.is_ready();
                let decision = rt
                    .moe
                    .route(
                        prompt,
                        &fallback,
                        &rt.registry,
                        avail_ram,
                        aws_ready,
                        Some(&rt.memory),
                        Some(&rt.dram),
                    )
                    .await;
                return Ok(json!({
                    "experts": snapshots,
                    "decision": {
                        "category": decision.category.as_str(),
                        "expert": decision.expert,
                        "selected_model_id": decision.selected_model_id,
                        "recalled_count": decision.recalled_memories.len(),
                    }
                }));
            }
            return Ok(json!({ "experts": snapshots }));
        }

        let moe = MoeRouter::with_defaults();
        Ok(json!({ "experts": moe.snapshots() }))
    }

    async fn rpc_agents_chat(&self, params: &Value) -> Result<Value> {
        let nop: StreamCallback = Arc::new(|_| {});
        self.execute_chat_stream(params, nop).await
    }

    // =========================================================================
    // 5. Universal Data I/O (`data.*`) — Sub-25ms Fast-Path
    // =========================================================================

    async fn rpc_data_read(&self, params: &Value) -> Result<Value> {
        let uri_str = required_str(params, "uri")?;
        let projection = opt_string_vec(params, "select")
            .or_else(|| opt_string_vec(params, "columns"));
        let filter = match opt_str(params, "where").or_else(|| opt_str(params, "filter")) {
            Some(w) if !w.trim().is_empty() => Some(Expression::parse(w)?),
            _ => None,
        };
        let limit = opt_usize(params, "limit");
        let offset = opt_usize(params, "offset").unwrap_or(0);
        let dedup_flag = opt_bool(params, "deduplicate").unwrap_or(false);
        let by = parse_rpc_by_selector(params, true, dedup_flag)?;
        let style = opt_str(params, "style")
            .and_then(|s| s.parse::<DisplayStyle>().ok())
            .unwrap_or(DisplayStyle::Box);

        let fetch_limit = limit.map(|l| l.saturating_add(offset));
        let mut ropts = TableReadOptions {
            projection,
            filter,
            by,
            limit: fetch_limit,
            collect_stats: true,
            ..Default::default()
        };
        ropts.format.iceberg_branch = opt_str(params, "branch").map(ToString::to_string);
        ropts.format.excel_sheet = opt_str(params, "sheet").map(ToString::to_string);

        let mut batches = if let Some(fmt_str) = opt_str(params, "format") {
            let fmt = parse_table_format(fmt_str)?;
            let tbl = Table::open_with_format(URI::parse(uri_str)?, fmt)?;
            tbl.read_batches(&ropts).await?
        } else {
            GenericArrowReader::read_uri_batches(uri_str, &ropts).await?
        };

        if offset > 0 && !batches.is_empty() {
            batches = slice_batches_offset_limit(&batches, offset, limit);
        }

        let row_count: usize = batches.iter().map(|b| b.num_rows()).sum();
        let schema_opt = batches.first().map(|b| b.schema());
        let resolved_schema = match schema_opt {
            Some(s) => Some(s),
            None => GenericArrowReader::try_infer_uri_schema(uri_str)
                .await
                .ok()
                .flatten(),
        };

        let columns: Vec<Value> = resolved_schema
            .as_ref()
            .map(|sch| arrow_schema_fields_json(sch))
            .unwrap_or_default();

        let rows_val = batches_to_json_array(&batches, limit);
        let max_disp_rows = limit.unwrap_or(50).max(1);
        let rendered_table = ArrowDisplay::render_batches(
            &batches,
            &DisplayOptions::default()
                .with_style(style)
                .with_max_rows(max_disp_rows),
        );

        Ok(json!({
            "uri": uri_str,
            "schema": { "fields": columns },
            "columns": columns,
            "rows": rows_val,
            "row_count": row_count,
            "rendered_table": rendered_table,
        }))
    }

    async fn rpc_data_write(&self, params: &Value) -> Result<Value> {
        let uri_str = required_str(params, "uri")?;
        let rows_arr = params
            .get("rows")
            .and_then(|v| v.as_array())
            .ok_or_else(|| Error::Config("data.write requires 'rows' JSON array".to_string()))?;

        let mut ndjson = Vec::with_capacity(rows_arr.len() * 64);
        for item in rows_arr {
            serde_json::to_writer(&mut ndjson, item)?;
            ndjson.push(b'\n');
        }
        let staging_uri = URI::parse(&format!(
            "mem://daemon_staging/{}.jsonl",
            uuid_v7_now().simple()
        ))?;
        staging_uri.write_bytes(&ndjson).await?;
        let stream = match GenericArrowReader::read_uri_stream(
            staging_uri.clone(),
            &TableReadOptions::default(),
        )
        .await
        {
            Ok(s) => s,
            Err(e) => {
                let _ = staging_uri.delete().await;
                return Err(e);
            }
        };

        let tbl = if let Some(fmt_str) = opt_str(params, "format") {
            Table::open_with_format(URI::parse(uri_str)?, parse_table_format(fmt_str)?)?
        } else {
            Table::open(uri_str).await?
        };

        let wopts = build_table_write_options(params, WriteMode::Append)?;
        let write_res = tbl.write_arrow_stream(stream, &wopts).await;
        let _ = staging_uri.delete().await;
        let rep = write_res?;
        if let Some(parts) = opt_string_vec(params, "partition_by") {
            maybe_apply_iceberg_partition_by(&tbl, &parts).await?;
        }

        Ok(json!({
            "uri": uri_str,
            "format": tbl.format().to_string(),
            "mode": wopts.mode.to_string(),
            "rows_written": rep.rows_written,
            "rows_inserted": rep.rows_inserted,
            "rows_updated": rep.rows_updated,
            "rows_deleted": rep.rows_deleted,
            "rows_skipped": rep.rows_skipped,
            "files_written": rep.files_written,
            "batches_written": rep.batches_written,
            "created_table": rep.created_table,
            "added_columns": rep.added_columns,
            "casted_columns": rep.casted_columns,
        }))
    }

    async fn rpc_data_convert(&self, params: &Value) -> Result<Value> {
        let src_uri = opt_str(params, "src_uri")
            .or_else(|| opt_str(params, "source_uri"))
            .or_else(|| opt_str(params, "sourceUri"))
            .or_else(|| opt_str(params, "source"))
            .or_else(|| opt_str(params, "from"))
            .ok_or_else(|| Error::Config("data.convert requires 'src_uri'".to_string()))?;
        let dst_uri = opt_str(params, "dst_uri")
            .or_else(|| opt_str(params, "target_uri"))
            .or_else(|| opt_str(params, "targetUri"))
            .or_else(|| opt_str(params, "target"))
            .or_else(|| opt_str(params, "to"))
            .ok_or_else(|| Error::Config("data.convert requires 'dst_uri'".to_string()))?;

        let filter = match opt_str(params, "where").or_else(|| opt_str(params, "filter")) {
            Some(w) if !w.trim().is_empty() => Some(Expression::parse(w)?),
            _ => None,
        };
        let projection = opt_string_vec(params, "select")
            .or_else(|| opt_string_vec(params, "columns"));
        let mut ropts = TableReadOptions {
            projection,
            filter,
            limit: opt_usize(params, "limit"),
            ..Default::default()
        };
        ropts.format.excel_sheet = opt_str(params, "source_sheet")
            .or_else(|| opt_str(params, "sourceSheet"))
            .or_else(|| opt_str(params, "sheet"))
            .map(ToString::to_string);

        let in_stream =
            if let Some(sfmt) = opt_str(params, "src_format").or_else(|| opt_str(params, "source_format"))
            {
                let src_tbl =
                    Table::open_with_format(URI::parse(src_uri)?, parse_table_format(sfmt)?)?;
                src_tbl.read_arrow_stream(&ropts).await?
            } else {
                GenericArrowReader::read_uri_stream(src_uri, &ropts).await?
            };

        let dst_tbl =
            if let Some(dfmt) = opt_str(params, "dst_format").or_else(|| opt_str(params, "target_format"))
            {
                Table::open_with_format(URI::parse(dst_uri)?, parse_table_format(dfmt)?)?
            } else {
                Table::open(dst_uri).await?
            };

        let mut wopts = build_table_write_options(params, WriteMode::Overwrite)?;
        if let Some(ts) = opt_str(params, "target_sheet").or_else(|| opt_str(params, "targetSheet")) {
            wopts.format.excel_sheet = Some(ts.to_string());
        }
        let rep = dst_tbl.write_arrow_stream(in_stream, &wopts).await?;
        if let Some(parts) = opt_string_vec(params, "partition_by") {
            maybe_apply_iceberg_partition_by(&dst_tbl, &parts).await?;
        }

        Ok(json!({
            "src_uri": src_uri,
            "dst_uri": dst_uri,
            "dst_format": dst_tbl.format().to_string(),
            "mode": wopts.mode.to_string(),
            "rows_written": rep.rows_written,
            "rows_inserted": rep.rows_inserted,
            "rows_updated": rep.rows_updated,
            "rows_deleted": rep.rows_deleted,
            "rows_skipped": rep.rows_skipped,
            "files_written": rep.files_written,
            "batches_written": rep.batches_written,
            "created_table": rep.created_table,
            "added_columns": rep.added_columns,
            "casted_columns": rep.casted_columns,
        }))
    }

    async fn rpc_data_schema(&self, params: &Value) -> Result<Value> {
        let uri_str = required_str(params, "uri")?;
        let sch = if let Some(fmt) = opt_str(params, "format") {
            let tbl = Table::open_with_format(URI::parse(uri_str)?, parse_table_format(fmt)?)?;
            tbl.schema().await?
        } else {
            GenericArrowReader::infer_uri_schema(uri_str).await?
        };
        let fields = arrow_schema_fields_json(&sch);
        let schema_meta: BTreeMap<String, String> = sch
            .metadata()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        Ok(json!({
            "uri": uri_str,
            "fields": fields,
            "metadata": schema_meta,
            "rendered_schema": ArrowDisplay::render_schema(&sch),
        }))
    }

    async fn rpc_data_stats(&self, params: &Value) -> Result<Value> {
        let uri_str = required_str(params, "uri")?;
        let tbl = if let Some(fmt) = opt_str(params, "format") {
            Table::open_with_format(URI::parse(uri_str)?, parse_table_format(fmt)?)?
        } else {
            Table::open(uri_str).await?
        };
        let st = tbl.stats().await?;
        Ok(json!({
            "uri": uri_str,
            "format": st.format.to_string(),
            "is_folder": st.is_folder,
            "row_count": st.row_count,
            "column_count": st.column_count,
            "total_bytes": st.total_bytes,
            "file_count": st.file_count,
        }))
    }

    async fn rpc_table_compact(&self, params: &Value) -> Result<Value> {
        let uri_str = required_str(params, "uri")?;
        let chunk_rows = opt_usize(params, "target_chunk_rows")
            .or_else(|| opt_usize(params, "chunk_rows"))
            .or_else(|| opt_usize(params, "chunkRows"))
            .unwrap_or(65_536);
        let tbl = if let Some(fmt) = opt_str(params, "format") {
            Table::open_with_format(URI::parse(uri_str)?, parse_table_format(fmt)?)?
        } else {
            Table::open(uri_str).await?
        };
        let files_written = tbl.compact(chunk_rows).await?;
        Ok(json!({
            "uri": uri_str,
            "format": tbl.format().to_string(),
            "target_chunk_rows": chunk_rows,
            "files_written": files_written,
        }))
    }

    async fn rpc_fs_cat(&self, params: &Value) -> Result<Value> {
        let uri_str = required_str(params, "uri")?;
        let parsed = URI::parse(uri_str)?;
        let mut bytes = parsed.read_decoded_bytes().await?;
        if let Some(max_b) =
            opt_usize(params, "max_bytes").or_else(|| opt_usize(params, "maxBytes"))
        {
            if bytes.len() > max_b {
                bytes.truncate(max_b);
            }
        }
        let byte_length = bytes.len();
        let hash = format!("{:016x}", yggdryl::xxhash::xxh3_64(&bytes));
        let hint = opt_str(params, "encoding")
            .map(ToString::to_string)
            .or_else(|| parsed.media_type().charset);
        let text = yggdryl::media::decode_bytes_to_utf8_string(bytes, hint.as_deref());
        Ok(json!({
            "uri": uri_str,
            "text": text,
            "byte_length": byte_length,
            "media_type": parsed.media_type().to_string(),
            "xxh3_64": hash,
        }))
    }

    async fn rpc_fs_put(&self, params: &Value) -> Result<Value> {
        let uri_str = required_str(params, "uri")?;
        let dst = URI::parse(uri_str)?;
        let payload: Vec<u8> =
            if let Some(inp) = opt_str(params, "input_uri").or_else(|| opt_str(params, "inputUri"))
            {
                URI::parse(inp)?.read_bytes().await?
            } else if let Some(c) = opt_str(params, "content") {
                c.as_bytes().to_vec()
            } else {
                Vec::new()
            };
        let hash = format!("{:016x}", yggdryl::xxhash::xxh3_64(&payload));
        dst.write_bytes(&payload).await?;
        Ok(json!({
            "uri": uri_str,
            "bytes_written": payload.len(),
            "xxh3_64": hash,
        }))
    }

    async fn rpc_fs_cp(&self, params: &Value) -> Result<Value> {
        let src_str = required_str(params, "source")?;
        let dst_str = required_str(params, "target")?;
        let recursive = opt_bool(params, "recursive").unwrap_or(false);
        let src = URI::parse(src_str)?;
        let dst = URI::parse(dst_str)?;
        let mut files_copied = 0usize;
        let mut bytes_copied = 0u64;
        if recursive && src.is_dir_like() {
            let mut st = src.ls(true).await?;
            let base_p = src.effective_target_path();
            let base_clean = base_p.trim_end_matches('/');
            while let Some(item) = st.next().await {
                let leaf = item?;
                let eff = leaf.effective_target_path();
                if eff.ends_with('/') {
                    continue;
                }
                let rel = eff
                    .strip_prefix(&format!("{base_clean}/"))
                    .unwrap_or_else(|| eff.rsplit('/').next().unwrap_or(&eff));
                let target_leaf = dst.join(rel)?;
                let data = leaf.read_bytes().await?;
                bytes_copied += data.len() as u64;
                target_leaf.write_bytes(&data).await?;
                files_copied += 1;
            }
        } else {
            let data = src.read_bytes().await?;
            bytes_copied = data.len() as u64;
            dst.write_bytes(&data).await?;
            files_copied = 1;
        }
        Ok(json!({
            "source": src_str,
            "target": dst_str,
            "files_copied": files_copied,
            "bytes_copied": bytes_copied,
        }))
    }

    async fn rpc_fs_mv(&self, params: &Value) -> Result<Value> {
        let src_str = required_str(params, "source")?;
        let dst_str = required_str(params, "target")?;
        let cp = self
            .rpc_fs_cp(&json!({
                "source": src_str,
                "target": dst_str,
                "recursive": true,
            }))
            .await?;
        let src = URI::parse(src_str)?;
        let _ = src.delete().await;
        Ok(json!({
            "source": src_str,
            "target": dst_str,
            "moved": true,
            "copy": cp,
        }))
    }

    async fn rpc_fs_rm(&self, params: &Value) -> Result<Value> {
        let uri_str = required_str(params, "uri")?;
        let u = URI::parse(uri_str)?;
        let deleted = u.delete().await?;
        Ok(json!({
            "uri": uri_str,
            "deleted": deleted,
        }))
    }

    async fn rpc_fs_stat(&self, params: &Value) -> Result<Value> {
        let uri_str = required_str(params, "uri")?;
        let u = URI::parse(uri_str)?;
        let hdrs = u.headers().await.unwrap_or_default();
        let bytes_opt = u.read_bytes().await.ok();
        let exists = bytes_opt.is_some();
        let byte_length = bytes_opt.as_ref().map(|b| b.len());
        let xxh3 = bytes_opt
            .as_ref()
            .map(|b| format!("{:016x}", yggdryl::xxhash::xxh3_64(b)));
        let hdr_map: BTreeMap<String, String> = hdrs
            .to_arrow_metadata_bounded(yggdryl::http::MAX_METADATA_BYTES)
            .into_iter()
            .collect();
        Ok(json!({
            "uri": uri_str,
            "exists": exists,
            "byte_length": byte_length,
            "media_type": u.media_type().to_string(),
            "xxh3_64": xxh3,
            "headers": hdr_map,
        }))
    }

    async fn rpc_fs_hash(&self, params: &Value) -> Result<Value> {
        let uri_str = required_str(params, "uri")?;
        let seed = params
            .get("seed")
            .and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
            })
            .unwrap_or(0);
        let u = URI::parse(uri_str)?;
        let st = u
            .read_stream(&yggdryl::uri::StreamBatchConfig::default())
            .await?;
        let (h64, h128, total_bytes) = yggdryl::xxhash::hash_byte_stream_xxh3(st, seed).await?;
        Ok(json!({
            "uri": uri_str,
            "seed": seed,
            "bytes": total_bytes,
            "xxh3_64": format!("{h64:016x}"),
            "xxh3_128": format!("{h128:032x}"),
        }))
    }

    async fn rpc_data_ls(&self, params: &Value) -> Result<Value> {
        let uri_str = required_str(params, "uri")?;
        let recursive = opt_bool(params, "recursive").unwrap_or(false);
        let parsed = URI::parse(uri_str)?;
        let mut st = parsed.ls(recursive).await?;
        let mut entries = Vec::new();
        while let Some(item) = st.next().await {
            let u = item?;
            entries.push(u.to_string());
        }
        Ok(json!({
            "uri": uri_str,
            "recursive": recursive,
            "count": entries.len(),
            "entries": entries,
        }))
    }

    async fn rpc_data_glob(&self, params: &Value) -> Result<Value> {
        let pattern = required_str(params, "pattern")?;
        let mut st = if let Some(base_raw) = opt_str(params, "uri") {
            let base = URI::parse(base_raw)?;
            base.glob(pattern).await?
        } else {
            glob_uri_pattern(pattern).await?
        };
        let mut matches = Vec::new();
        while let Some(item) = st.next().await {
            matches.push(item?.to_string());
        }
        Ok(json!({
            "pattern": pattern,
            "count": matches.len(),
            "matches": matches,
        }))
    }

    async fn rpc_data_compress(&self, params: &Value) -> Result<Value> {
        let src_str = opt_str(params, "src_uri")
            .or_else(|| opt_str(params, "source_uri"))
            .or_else(|| opt_str(params, "source"))
            .or_else(|| opt_str(params, "uri"))
            .ok_or_else(|| Error::Config("data.compress requires 'src_uri' or 'source'".to_string()))?;
        let codec = opt_str(params, "codec")
            .unwrap_or("auto")
            .parse::<CompressionCodec>()?;
        let level = match opt_str(params, "level")
            .unwrap_or("default")
            .to_ascii_lowercase()
            .as_str()
        {
            "fast" | "fastest" => CompressionLevel::Fastest,
            "best" | "max" => CompressionLevel::Best,
            "default" | "normal" => CompressionLevel::Default,
            num => CompressionLevel::Custom(num.parse::<u32>().unwrap_or(6)),
        };

        let src_uri = URI::parse(src_str)?;
        let raw = src_uri.read_bytes().await?;
        let (compressed, rep) = compress_with_report(
            &raw,
            &CompressionOptions {
                codec,
                level,
                ..Default::default()
            },
        )?;
        let dst_str = match opt_str(params, "dst_uri")
            .or_else(|| opt_str(params, "target_uri"))
            .or_else(|| opt_str(params, "target"))
            .or_else(|| opt_str(params, "output"))
        {
            Some(d) => d.to_string(),
            None => {
                let ext = rep.codec.file_extension().unwrap_or("gz");
                format!("{src_str}.{ext}")
            }
        };
        let dst_uri = URI::parse(&dst_str)?;
        dst_uri.write_bytes(&compressed).await?;

        Ok(json!({
            "src_uri": src_str,
            "dst_uri": dst_str,
            "codec": rep.codec.to_string(),
            "input_bytes": rep.input_bytes,
            "output_bytes": rep.output_bytes,
            "ratio": rep.ratio(),
            "elapsed_ns": rep.elapsed_ns,
        }))
    }

    async fn rpc_data_decompress(&self, params: &Value) -> Result<Value> {
        let src_str = opt_str(params, "src_uri")
            .or_else(|| opt_str(params, "source_uri"))
            .or_else(|| opt_str(params, "source"))
            .or_else(|| opt_str(params, "uri"))
            .ok_or_else(|| Error::Config("data.decompress requires 'src_uri' or 'source'".to_string()))?;
        let dst_str = match opt_str(params, "dst_uri")
            .or_else(|| opt_str(params, "target_uri"))
            .or_else(|| opt_str(params, "target"))
            .or_else(|| opt_str(params, "output"))
        {
            Some(d) => d.to_string(),
            None => {
                let (stripped, codec_opt) = strip_compression_extension(src_str);
                if codec_opt.is_some() {
                    stripped.to_string()
                } else {
                    format!("{src_str}.out")
                }
            }
        };
        let src_uri = URI::parse(src_str)?;
        let decoded = src_uri.read_decoded_bytes().await?;
        let dst_uri = URI::parse(&dst_str)?;
        dst_uri.write_bytes(&decoded).await?;
        Ok(json!({
            "src_uri": src_str,
            "dst_uri": dst_str,
            "output_bytes": decoded.len(),
        }))
    }

    async fn rpc_data_zip(&self, params: &Value) -> Result<Value> {
        let action = opt_str(params, "action")
            .unwrap_or("list")
            .to_ascii_lowercase();
        let archive_raw = opt_str(params, "archive_uri")
            .or_else(|| opt_str(params, "archive"))
            .or_else(|| opt_str(params, "uri"))
            .ok_or_else(|| Error::Config("data.zip requires 'archive_uri' or 'archive'".to_string()))?;

        match action.as_str() {
            "list" | "ls" => {
                let parsed = URI::parse(archive_raw)?;
                let spec = ZipUriSpec::parse_from_uri(&parsed)?
                    .or(ZipUriSpec::from_archive_root(&parsed)?)
                    .ok_or_else(|| {
                        Error::Config(format!("'{archive_raw}' is not a .zip archive URI"))
                    })?;
                let mut entries = Vec::new();
                let mut st = zip_list_entries(&spec, true).await?;
                while let Some(item) = st.next().await {
                    entries.push(item?.to_string());
                }
                Ok(json!({
                    "action": "list",
                    "archive_uri": archive_raw,
                    "count": entries.len(),
                    "entries": entries,
                }))
            }
            "pack" | "create" => {
                let sources = opt_string_vec(params, "sources").ok_or_else(|| {
                    Error::Config("data.zip 'pack' requires 'sources' array".to_string())
                })?;
                let mut base_archive_uri = URI::parse(archive_raw)?;
                let prefix = if let Some(spec) = ZipUriSpec::parse_from_uri(&base_archive_uri)? {
                    base_archive_uri = spec.archive_uri;
                    spec.entry_path.trim_matches('/').to_string()
                } else {
                    String::new()
                };
                if let Some(comp) = opt_str(params, "compression") {
                    base_archive_uri.set_query_param("compression", comp)?;
                }

                let mut files_packed = 0usize;
                let mut total_bytes = 0u64;
                for src in &sources {
                    let src_uri = URI::parse(src)?;
                    let mut st = src_uri.ls(true).await?;
                    let base_root = src_uri.effective_target_path();
                    let base_clean = base_root.trim_end_matches('/');
                    let root_name = base_clean.rsplit('/').next().unwrap_or("entry").to_string();

                    while let Some(item) = st.next().await {
                        let leaf = item?;
                        let eff = leaf.effective_target_path();
                        if eff.ends_with('/') {
                            continue;
                        }
                        let rel = if eff == base_clean {
                            root_name.clone()
                        } else if let Some(sub) = eff.strip_prefix(&format!("{base_clean}/")) {
                            format!("{root_name}/{sub}")
                        } else {
                            eff.rsplit('/').next().unwrap_or(&eff).to_string()
                        };
                        let entry_name = if prefix.is_empty() {
                            rel
                        } else {
                            format!("{prefix}/{rel}")
                        };
                        let mut target = base_archive_uri.clone();
                        target.set_fragment(Some(&entry_name))?;
                        let bytes = leaf.read_bytes().await?;
                        total_bytes += bytes.len() as u64;
                        target.write_bytes(&bytes).await?;
                        files_packed += 1;
                    }
                }
                Ok(json!({
                    "action": "pack",
                    "archive_uri": base_archive_uri.to_string(),
                    "files_packed": files_packed,
                    "total_bytes": total_bytes,
                }))
            }
            "unpack" | "extract" | "unzip" => {
                let dst_raw = opt_str(params, "dst_uri")
                    .or_else(|| opt_str(params, "target_dir"))
                    .or_else(|| opt_str(params, "targetDir"))
                    .or_else(|| opt_str(params, "target"))
                    .ok_or_else(|| {
                        Error::Config("data.zip 'unpack' requires 'dst_uri' or 'target_dir'".to_string())
                    })?;
                let mut src_uri = URI::parse(archive_raw)?;
                if let Some(entry) = opt_str(params, "entry") {
                    src_uri.set_fragment(Some(entry))?;
                }
                let dst_uri = URI::parse(dst_raw)?;
                let spec = ZipUriSpec::parse_from_uri(&src_uri)?
                    .or(ZipUriSpec::from_archive_root(&src_uri)?)
                    .ok_or_else(|| {
                        Error::Config(format!("'{archive_raw}' is not a .zip archive URI"))
                    })?;

                let mut extracted = 0usize;
                let mut total_bytes = 0u64;
                if !spec.entry_path.is_empty() && !spec.entry_path.ends_with('/') {
                    let bytes = src_uri.read_bytes().await?;
                    total_bytes += bytes.len() as u64;
                    dst_uri.write_bytes(&bytes).await?;
                    extracted = 1;
                } else {
                    let mut st = zip_list_entries(&spec, true).await?;
                    while let Some(item) = st.next().await {
                        let entry_uri = item?;
                        if let Some(espec) = ZipUriSpec::parse_from_uri(&entry_uri)? {
                            if espec.entry_path.ends_with('/') {
                                continue;
                            }
                            let target = dst_uri.join(espec.entry_path.trim_start_matches('/'))?;
                            let bytes = entry_uri.read_bytes().await?;
                            total_bytes += bytes.len() as u64;
                            target.write_bytes(&bytes).await?;
                            extracted += 1;
                        }
                    }
                }
                Ok(json!({
                    "action": "unpack",
                    "archive_uri": archive_raw,
                    "dst_uri": dst_raw,
                    "files_extracted": extracted,
                    "total_bytes": total_bytes,
                }))
            }
            other => Err(Error::Config(format!(
                "unknown data.zip action '{other}' (expected list|pack|unpack)"
            ))),
        }
    }

    // =========================================================================
    // 6. DuckDB 2.0 SQL (`sql.query`)
    // =========================================================================

    async fn rpc_sql_query(&self, params: &Value) -> Result<Value> {
        let raw_sql = opt_str(params, "query")
            .or_else(|| opt_str(params, "sql"))
            .ok_or_else(|| Error::Config("sql.query requires 'query'".to_string()))?;
        let sql = apply_sql_bindings(raw_sql, params.get("bindings"))?;
        let limit = opt_usize(params, "limit");
        let style = opt_str(params, "style")
            .and_then(|s| s.parse::<DisplayStyle>().ok())
            .unwrap_or(DisplayStyle::Box);
        let out_opt = opt_str(params, "output_uri").or_else(|| opt_str(params, "out"));
        let bound_uri = opt_str(params, "uri");

        let mut write_report = Value::Null;
        let mut is_dml = false;
        let mut dml_target_uri: Option<String> = None;
        let mut dml_rows_affected: u64 = 0;

        let batches = if let (None, Some(out_uri)) = (bound_uri, out_opt) {
            let out_tbl = Table::open(out_uri).await?;
            let wopts = build_table_write_options(params, WriteMode::Overwrite)?;
            let rep = YggdrylDuckDb::global()?
                .stream_sql_to_table(&sql, &out_tbl, &wopts)
                .await?;
            write_report = json!({
                "output_uri": out_uri,
                "format": out_tbl.format().to_string(),
                "mode": wopts.mode.to_string(),
                "rows_written": rep.rows_written,
                "rows_inserted": rep.rows_inserted,
                "rows_updated": rep.rows_updated,
                "rows_deleted": rep.rows_deleted,
                "rows_skipped": rep.rows_skipped,
                "files_written": rep.files_written,
            });
            out_tbl
                .read_batches(&TableReadOptions {
                    limit: limit.or(Some(50)),
                    ..Default::default()
                })
                .await?
        } else if bound_uri.is_none() && out_opt.is_none() {
            let outcome = YggdrylDuckDb::global()?.execute_sql_smart(&sql).await?;
            if outcome.write_report.is_some() || outcome.target_uri.is_some() {
                is_dml = true;
                dml_target_uri = outcome.target_uri.clone();
                dml_rows_affected = outcome
                    .write_report
                    .as_ref()
                    .map(|r| r.rows_written.max(r.rows_inserted + r.rows_updated))
                    .unwrap_or(0)
                    + outcome.rows_deleted;
                write_report = serde_json::to_value(&outcome.write_report)?;
            }
            let mut queried = outcome.batches;
            if let Some(lim) = limit {
                queried = slice_batches_offset_limit(&queried, 0, Some(lim));
            }
            queried
        } else {
            let mut queried = if let Some(u) = bound_uri {
                Table::open(u).await?.query_sql_batches(&sql).await?
            } else {
                let sql_owned = sql.clone();
                tokio::task::spawn_blocking(move || {
                    YggdrylDuckDb::global()?.query_batches(&sql_owned)
                })
                .await
                .map_err(|e| Error::Engine(format!("DuckDB task join error: {e}")))??
            };
            if let Some(out_uri) = out_opt {
                let out_tbl = Table::open(out_uri).await?;
                let wopts = build_table_write_options(params, WriteMode::Overwrite)?;
                let rep = out_tbl.write_batches(queried.clone(), &wopts).await?;
                write_report = json!({
                    "output_uri": out_uri,
                    "format": out_tbl.format().to_string(),
                    "mode": wopts.mode.to_string(),
                    "rows_written": rep.rows_written,
                    "rows_inserted": rep.rows_inserted,
                    "rows_updated": rep.rows_updated,
                    "rows_deleted": rep.rows_deleted,
                    "rows_skipped": rep.rows_skipped,
                    "files_written": rep.files_written,
                });
            }
            if let Some(lim) = limit {
                queried = slice_batches_offset_limit(&queried, 0, Some(lim));
            }
            queried
        };

        let row_count: usize = batches.iter().map(|b| b.num_rows()).sum();
        let columns: Vec<Value> = batches
            .first()
            .map(|b| arrow_schema_fields_json(&b.schema()))
            .unwrap_or_default();
        let rows = batches_to_json_array(&batches, limit);
        let rendered_table = ArrowDisplay::render_batches(
            &batches,
            &DisplayOptions::default()
                .with_style(style)
                .with_max_rows(limit.unwrap_or(50).max(1)),
        );

        let mut resp = json!({
            "row_count": row_count,
            "columns": columns,
            "rows": rows,
            "rendered_table": rendered_table,
            "write_report": write_report,
        });
        if is_dml {
            if let Some(obj) = resp.as_object_mut() {
                obj.insert("dml".to_string(), Value::Bool(true));
                obj.insert(
                    "target_uri".to_string(),
                    dml_target_uri
                        .map(Value::String)
                        .unwrap_or(Value::Null),
                );
                obj.insert(
                    "rows_affected".to_string(),
                    Value::from(dml_rows_affected),
                );
            }
        }
        Ok(resp)
    }

    fn rpc_sql_duckdb_ext_info(&self) -> Result<Value> {
        Ok(json!({
            "extension_name": "yggdryl",
            "embedded_cli": "Zero-install active inside yggdryl sql, yggdryld, and @yggdryl/wasm",
            "standalone_install_sql": [
                "INSTALL yggdryl FROM community;",
                "LOAD yggdryl;"
            ],
            "table_functions": [
                "yggdryl_scan(uri [, branch := '...'])",
                "read_table(uri)",
                "yggdryl_iceberg(uri [, branch := 'main', snapshot_id := ..., as_of_ns := ...])",
                "yggdryl_ls(uri [, recursive := false])",
                "yggdryl_glob(uri, pattern)",
                "yggdryl_arrow(...)"
            ],
            "scalar_functions": [
                "xxh3_64(val [, seed])",
                "xxh3_128(val [, seed])",
                "xxh64(val [, seed])",
                "uuid_v7()",
                "uuid_event(ts_ns, domain, payload)",
                "uuid_ts_ns(uuid_str)",
                "yggdryl_uri_canonical(uri)",
                "yggdryl_uri_scheme(uri)",
                "yggdryl_uri_ext(uri)",
                "yggdryl_media_type(uri)",
                "yggdryl_variant_get(json_or_variant, path)",
                "yggdryl_now_ns()"
            ],
        }))
    }

    // =========================================================================
    // 7. Apache Iceberg v3 (`iceberg.*`)
    // =========================================================================

    async fn resolve_iceberg_table(
        &self,
        uri_opt: Option<&str>,
    ) -> Result<(Arc<IcebergTable>, String, String)> {
        if let Some(raw_uri) = uri_opt.filter(|s| !s.trim().is_empty()) {
            let parsed = URI::parse(raw_uri)?;
            let (root_url, branch) = match &parsed {
                URI::Url(URL::Iceberg(ice)) => (ice.resolve_storage_url()?, ice.branch()),
                URI::Url(u) => (u.clone(), MAIN_BRANCH.to_string()),
                other => (other.to_url()?, MAIN_BRANCH.to_string()),
            };
            let tbl = IcebergTable::open_existing(root_url, IcebergConfig::default()).await?;
            return Ok((Arc::new(tbl), branch, raw_uri.to_string()));
        }
        let store = self.resolve_ai_memory_store(None).await?;
        let branch = store.active_branch();
        let loc = store.iceberg_table().stats().location;
        Ok((Arc::clone(store.iceberg_table()), branch, loc))
    }

    async fn rpc_iceberg_inspect(&self, params: &Value) -> Result<Value> {
        let uri_opt = opt_str(params, "uri");
        let action = opt_str(params, "action")
            .unwrap_or("stats")
            .to_ascii_lowercase();
        let (tbl, default_branch, resolved_uri) = self.resolve_iceberg_table(uri_opt).await?;
        let branch = opt_str(params, "branch").unwrap_or(&default_branch);

        match action.as_str() {
            "stats" | "status" | "info" => {
                let st = tbl.stats();
                let eff = tbl.effective_properties();
                let plan = tbl
                    .explain_query_on_branch(&Expression::Wildcard, branch)
                    .await?;
                Ok(json!({
                    "uri": resolved_uri,
                    "table_uuid": st.table_uuid,
                    "format_version": st.format_version,
                    "version_number": st.version_number,
                    "snapshot_count": st.snapshot_count,
                    "current_snapshot_id": tbl.metadata().current_snapshot_id,
                    "last_sequence_number": st.last_sequence_number,
                    "next_row_id": st.next_row_id,
                    "active_data_files": plan.files_total,
                    "buffered_realtime_rows": st.buffered_realtime_rows,
                    "branches": st.branches,
                    "tags": st.tags,
                    "isolation_level": eff.isolation_level.as_str(),
                    "partition_spec": tbl.partition_spec(),
                }))
            }
            "schema" => Ok(json!({
                "uri": resolved_uri,
                "fields": arrow_schema_fields_json(tbl.arrow_schema()),
                "iceberg_schema": tbl.metadata().active_iceberg_schema(),
            })),
            "properties" => {
                let eff = tbl.effective_properties();
                Ok(json!({
                    "uri": resolved_uri,
                    "raw_properties": tbl.properties(),
                    "effective": {
                        "isolation_level": eff.isolation_level.as_str(),
                        "commit_num_retries": eff.commit_num_retries,
                        "read_num_retries": eff.read_num_retries,
                        "write_target_file_size_bytes": eff.write_target_file_size_bytes,
                    }
                }))
            }
            "partition_spec" => Ok(json!({
                "uri": resolved_uri,
                "default_spec_id": tbl.metadata().default_spec_id,
                "active_spec": tbl.partition_spec(),
                "all_specs": tbl.metadata().partition_specs,
            })),
            "branches" => {
                let st = tbl.stats();
                Ok(json!({
                    "uri": resolved_uri,
                    "default_branch": branch,
                    "branches": st.branches,
                    "tags": st.tags,
                }))
            }
            "snapshots" => Ok(json!({
                "uri": resolved_uri,
                "current_snapshot_id": tbl.metadata().current_snapshot_id,
                "snapshots": tbl.metadata().snapshots,
            })),
            "explain" | "plan" => {
                let expr = build_iceberg_expression(params)?;
                let plan = tbl.explain_query_on_branch(&expr, branch).await?;
                Ok(json!({
                    "uri": resolved_uri,
                    "canonical_sql": expr.to_sql(),
                    "plan": plan,
                }))
            }
            other => Err(Error::Config(format!(
                "unknown iceberg.inspect action '{other}' (expected stats|schema|properties|partition_spec|branches|snapshots|explain)"
            ))),
        }
    }

    async fn rpc_iceberg_query(&self, params: &Value) -> Result<Value> {
        let uri_opt = opt_str(params, "uri");
        let (tbl, default_branch, resolved_uri) = self.resolve_iceberg_table(uri_opt).await?;
        let branch = opt_str(params, "branch").unwrap_or(&default_branch);
        let expr = build_iceberg_expression(params)?;
        let style = opt_str(params, "style")
            .and_then(|s| s.parse::<DisplayStyle>().ok())
            .unwrap_or(DisplayStyle::Box);
        let limit = opt_usize(params, "limit");

        let t0 = Instant::now();
        let mut stream = tbl.query_stream_on_branch(&expr, branch).await?;
        let mut batches = Vec::new();
        while let Some(item) = stream.next().await {
            batches.push(item?);
        }
        let elapsed_ns = t0.elapsed().as_nanos() as u64;

        let row_count: usize = batches.iter().map(|b| b.num_rows()).sum();
        let columns: Vec<Value> = batches
            .first()
            .map(|b| arrow_schema_fields_json(&b.schema()))
            .unwrap_or_else(|| arrow_schema_fields_json(tbl.arrow_schema()));
        let rows = batches_to_json_array(&batches, limit);
        let rendered_table = ArrowDisplay::render_batches(
            &batches,
            &DisplayOptions::default()
                .with_style(style)
                .with_max_rows(limit.unwrap_or(50).max(1)),
        );

        Ok(json!({
            "uri": resolved_uri,
            "branch": branch,
            "canonical_sql": expr.to_sql(),
            "elapsed_ns": elapsed_ns,
            "row_count": row_count,
            "columns": columns,
            "rows": rows,
            "rendered_table": rendered_table,
        }))
    }

    async fn rpc_iceberg_mutate(&self, params: &Value) -> Result<Value> {
        let action = required_str(params, "action")?.to_ascii_lowercase();
        let uri_opt = opt_str(params, "uri");
        let (tbl, default_branch, resolved_uri) = self.resolve_iceberg_table(uri_opt).await?;

        match action.as_str() {
            "create_branch" => {
                let branch = opt_str(params, "branch")
                    .or_else(|| opt_str(params, "name"))
                    .ok_or_else(|| {
                        Error::Config("create_branch requires 'branch' or 'name'".to_string())
                    })?;
                let from_b = opt_str(params, "from_branch").or_else(|| opt_str(params, "from"));
                let snap = tbl.create_branch(branch, from_b).await?;
                Ok(json!({ "uri": resolved_uri, "branch": branch, "snapshot_id": snap }))
            }
            "create_tag" => {
                let tag = opt_str(params, "tag")
                    .or_else(|| opt_str(params, "name"))
                    .ok_or_else(|| {
                        Error::Config("create_tag requires 'tag' or 'name'".to_string())
                    })?;
                let snap_opt = params
                    .get("snapshot_id")
                    .or_else(|| params.get("snapshotId"))
                    .and_then(|v| {
                        v.as_i64()
                            .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
                    });
                let snap = tbl.create_tag(tag, snap_opt).await?;
                Ok(json!({ "uri": resolved_uri, "tag": tag, "snapshot_id": snap }))
            }
            "merge_branch" => {
                let src = opt_str(params, "source_branch")
                    .or_else(|| opt_str(params, "source"))
                    .ok_or_else(|| {
                        Error::Config("merge_branch requires 'source_branch' or 'source'".to_string())
                    })?;
                let dst = opt_str(params, "target_branch")
                    .or_else(|| opt_str(params, "target"))
                    .unwrap_or(&default_branch);
                let snap = tbl.merge_branch(src, dst).await?;
                Ok(json!({ "uri": resolved_uri, "source_branch": src, "target_branch": dst, "snapshot_id": snap }))
            }
            "compact" => {
                let branch = opt_str(params, "branch").unwrap_or(&default_branch);
                let rep = tbl.compact_branch(branch).await?;
                Ok(json!({ "uri": resolved_uri, "compaction": rep }))
            }
            "expire" | "expire_snapshots" => {
                let rep = tbl.expire_snapshots_default().await?;
                Ok(json!({ "uri": resolved_uri, "cleanup": rep }))
            }
            "delete_where" => {
                let filter_raw = opt_str(params, "where")
                    .or_else(|| opt_str(params, "filter"))
                    .ok_or_else(|| {
                        Error::Config("iceberg.mutate 'delete_where' requires 'where'".to_string())
                    })?;
                let expr = Expression::parse(filter_raw)?;
                let parsed_uri = URI::parse(&resolved_uri)?;
                let unified = Table::open_with_format(parsed_uri, TableFormat::Iceberg)?;
                let deleted = unified.delete_where(&expr).await?;
                Ok(json!({ "uri": resolved_uri, "deleted_rows": deleted }))
            }
            "set_property" | "set_properties" => {
                let mut updates = BTreeMap::new();
                if let Some(obj) = params.get("properties").and_then(|v| v.as_object()) {
                    for (k, v) in obj {
                        let s = v
                            .as_str()
                            .map(ToString::to_string)
                            .unwrap_or_else(|| v.to_string());
                        updates.insert(k.clone(), s);
                    }
                } else if let Some(k) = opt_str(params, "key") {
                    let v_val = params.get("value").ok_or_else(|| {
                        Error::Config("set_property requires 'value' alongside 'key'".to_string())
                    })?;
                    let s = v_val
                        .as_str()
                        .map(ToString::to_string)
                        .unwrap_or_else(|| v_val.to_string());
                    updates.insert(k.to_string(), s);
                } else {
                    return Err(Error::Config(
                        "iceberg.mutate 'set_properties' requires 'properties' object or 'key'/'value'"
                            .to_string(),
                    ));
                }
                tbl.set_properties(updates).await?;
                Ok(json!({ "uri": resolved_uri, "properties": tbl.properties() }))
            }
            "remove_property" | "remove_properties" => {
                let mut keys = opt_string_vec(params, "keys").unwrap_or_default();
                if let Some(single) = opt_str(params, "key") {
                    keys.push(single.to_string());
                }
                tbl.remove_properties(&keys).await?;
                Ok(json!({ "uri": resolved_uri, "properties": tbl.properties() }))
            }
            "update_partition_spec" => {
                let arr = params
                    .get("partitions")
                    .or_else(|| params.get("spec"))
                    .or_else(|| params.get("transforms"))
                    .and_then(|v| v.as_array())
                    .ok_or_else(|| {
                        Error::Config(
                            "update_partition_spec requires 'partitions' or 'spec' array"
                                .to_string(),
                        )
                    })?;
                let mut cols = Vec::with_capacity(arr.len());
                for item in arr {
                    if let Some(raw_spec) = item.as_str() {
                        cols.push(parse_partition_spec_entry(raw_spec)?);
                    } else {
                        let col = required_str(item, "column")?.to_string();
                        let tf = opt_str(item, "transform")
                            .unwrap_or("identity")
                            .parse::<PartitionTransform>()?;
                        cols.push((col, tf));
                    }
                }
                let spec_id = tbl.update_partition_spec(cols).await?;
                Ok(json!({
                    "uri": resolved_uri,
                    "new_spec_id": spec_id,
                    "active_spec": tbl.partition_spec(),
                }))
            }
            other => Err(Error::Config(format!(
                "unknown iceberg.mutate action '{other}' (expected create_branch|create_tag|merge_branch|compact|expire|expire_snapshots|delete_where|set_property|set_properties|remove_properties|update_partition_spec)"
            ))),
        }
    }

    // =========================================================================
    // 8. AI Memory (`ai_memory.*`) & DRAM (`dram.*`)
    // =========================================================================

    async fn resolve_ai_memory_store(
        &self,
        custom_uri: Option<&str>,
    ) -> Result<Arc<ArrowMemoryStore>> {
        let cfg = self.current_config();
        if let Some(u_str) = custom_uri.filter(|s| !s.trim().is_empty()) {
            let u = URI::parse(u_str)?;
            return Ok(Arc::new(ArrowMemoryStore::open_sync(u, cfg.memory, None)?));
        }
        if let Some(rt) = self.try_runtime().await {
            return Ok(Arc::clone(&rt.memory));
        }
        let default_path = self.cache_root().join("ai").join("memory.arrow");
        let u = URI::from(Lrl::from_path(&default_path));
        Ok(Arc::new(ArrowMemoryStore::open_sync(u, cfg.memory, None)?))
    }

    async fn resolve_dram_pool(&self) -> Result<Arc<DramPool>> {
        if let Some(rt) = self.try_runtime().await {
            return Ok(Arc::clone(&rt.dram));
        }
        if let Ok(pool) = global_spill_dram_pool() {
            return Ok(pool);
        }
        let cfg = self.current_config();
        let probe: Arc<dyn BaseHardwareProbe> = Arc::new(SystemProbe::new());
        Ok(Arc::new(DramPool::open(cfg.dram, probe)?))
    }

    async fn rpc_ai_memory_stats(&self, params: &Value) -> Result<Value> {
        let mem = self.resolve_ai_memory_store(opt_str(params, "uri")).await?;
        Ok(serde_json::to_value(mem.stats())?)
    }

    async fn rpc_ai_memory_remember(&self, params: &Value) -> Result<Value> {
        let mem = self.resolve_ai_memory_store(opt_str(params, "uri")).await?;
        let content = required_str(params, "content")?;
        let category = opt_str(params, "category")
            .and_then(|s| s.parse::<ContextCategory>().ok());
        let importance = opt_f64(params, "importance").unwrap_or(0.8) as f32;
        let rec = mem.remember(content, category, importance, None).await?;
        let _ = mem.flush().await;
        Ok(json!({
            "id": rec.id,
            "branch": rec.branch,
            "category": rec.category.as_str(),
            "importance": rec.importance,
            "created_at_ns": rec.created_at_ns,
            "summary": rec.summary,
            "content": rec.content,
        }))
    }

    async fn rpc_ai_memory_recall(&self, params: &Value) -> Result<Value> {
        let mem = self.resolve_ai_memory_store(opt_str(params, "uri")).await?;
        let query = opt_str(params, "query").unwrap_or("");
        let category = opt_str(params, "category")
            .and_then(|s| s.parse::<ContextCategory>().ok());
        let top_k = opt_usize(params, "top_k")
            .or_else(|| opt_usize(params, "limit"))
            .unwrap_or(8);
        let hits = mem.recall(query, category, top_k);
        let records: Vec<Value> = hits
            .into_iter()
            .map(|r| {
                json!({
                    "id": r.id,
                    "branch": r.branch,
                    "category": r.category.as_str(),
                    "importance": r.importance,
                    "created_at_ns": r.created_at_ns,
                    "access_count": r.access_count,
                    "summary": r.summary,
                    "content": r.content,
                })
            })
            .collect();
        Ok(json!({
            "count": records.len(),
            "records": records,
        }))
    }

    async fn rpc_ai_memory_audit(&self, params: &Value) -> Result<Value> {
        let mem = self.resolve_ai_memory_store(opt_str(params, "uri")).await?;
        let branch = opt_str(params, "branch");
        let limit = opt_usize(params, "limit").unwrap_or(50);
        let mut st = mem.stream_history_audit(branch, None, None).await?;
        let mut rows = Vec::new();
        while let Some(item) = st.next().await {
            let rec = item?;
            rows.push(json!({
                "id": rec.id,
                "record_kind": rec.record_kind,
                "category": rec.category.as_str(),
                "agent_uri": rec.agent_uri,
                "model_id": rec.model_id,
                "turn_id": rec.turn_id,
                "quality_score": rec.quality_score,
                "latency_ms": rec.latency_ms,
                "created_at_ns": rec.created_at_ns,
                "summary": rec.summary,
            }));
            if rows.len() >= limit {
                break;
            }
        }
        Ok(json!({
            "count": rows.len(),
            "audit_records": rows,
        }))
    }

    async fn rpc_ai_memory_training(&self, params: &Value) -> Result<Value> {
        let mem = self.resolve_ai_memory_store(opt_str(params, "uri")).await?;
        let branch = opt_str(params, "branch");
        let batch_rows = opt_usize(params, "batch_rows").unwrap_or(32).max(1);
        let limit = opt_usize(params, "limit").unwrap_or(100);
        let mut st = mem
            .stream_training_batches(branch, None, batch_rows)
            .await?;
        let mut batches = Vec::new();
        let mut total = 0usize;
        while let Some(b) = st.next().await {
            let batch = b?;
            total += batch.num_rows();
            batches.push(batch);
            if total >= limit {
                break;
            }
        }
        let rows = batches_to_json_array(&batches, Some(limit));
        Ok(json!({
            "row_count": total.min(limit),
            "rows": rows,
        }))
    }

    async fn rpc_ai_memory_branches(&self, params: &Value) -> Result<Value> {
        let mem = self.resolve_ai_memory_store(opt_str(params, "uri")).await?;
        let action = opt_str(params, "action")
            .unwrap_or("list")
            .to_ascii_lowercase();
        match action.as_str() {
            "list" => Ok(json!({
                "active_branch": mem.active_branch(),
                "branches": mem.list_branches(),
            })),
            "create" => {
                let b = required_str(params, "branch")?;
                let from_b = opt_str(params, "from_branch");
                let snap = mem.create_branch(b, from_b).await?;
                Ok(json!({
                    "branch": b,
                    "snapshot_id": snap,
                    "active_branch": mem.active_branch(),
                }))
            }
            "checkout" => {
                let b = required_str(params, "branch")?;
                let switched = mem.checkout_branch(b).await?;
                Ok(json!({ "active_branch": switched }))
            }
            "merge" => {
                let src = required_str(params, "source_branch")?;
                let dst = opt_str(params, "target_branch")
                    .map(ToString::to_string)
                    .unwrap_or_else(|| mem.active_branch());
                let snap = mem.merge_branch(src, &dst).await?;
                Ok(json!({
                    "source_branch": src,
                    "target_branch": dst,
                    "snapshot_id": snap,
                }))
            }
            other => Err(Error::Config(format!(
                "unknown ai_memory.branches action '{other}' (expected list|create|checkout|merge)"
            ))),
        }
    }

    async fn rpc_ai_memory_compact(&self, params: &Value) -> Result<Value> {
        let mem = self.resolve_ai_memory_store(opt_str(params, "uri")).await?;
        let rep = mem.compact_async().await?;
        Ok(serde_json::to_value(rep)?)
    }

    async fn rpc_dram_status(&self) -> Result<Value> {
        let dram = self.resolve_dram_pool().await?;
        Ok(json!({
            "stats": dram.stats(),
            "live_gpu_budget_bytes": dram.live_gpu_budget_bytes(),
        }))
    }

    async fn rpc_dram_gc(&self) -> Result<Value> {
        let dram = self.resolve_dram_pool().await?;
        let rep = dram.gc().await?;
        Ok(serde_json::to_value(rep)?)
    }

    async fn rpc_dram_defragment(&self) -> Result<Value> {
        let dram = self.resolve_dram_pool().await?;
        let rep = dram.defragment_and_rebalance().await?;
        Ok(serde_json::to_value(rep)?)
    }

    // =========================================================================
    // 9. URI & MediaType (`uri.inspect`), Cloud, Config, MCP
    // =========================================================================

    async fn rpc_uri_inspect(&self, params: &Value) -> Result<Value> {
        let raw = required_str(params, "uri")?;
        let parsed = URI::parse(raw)?;
        let mt = parsed.media_type();
        let compressions: Vec<String> = parsed
            .compression_mime_types()
            .into_iter()
            .map(|c| c.as_str().to_string())
            .collect();

        let do_ls = opt_bool(params, "ls").unwrap_or(false);
        let recursive = opt_bool(params, "recursive").unwrap_or(false);
        let inspect_table = opt_bool(params, "inspect_table").unwrap_or(true);

        let mut entries = Vec::new();
        if let Some(pat) = opt_str(params, "glob") {
            if let Ok(mut st) = parsed.glob(pat).await {
                while let Some(Ok(u)) = st.next().await {
                    entries.push(u.to_string());
                }
            }
        } else if do_ls {
            if let Ok(mut st) = parsed.ls(recursive).await {
                while let Some(Ok(u)) = st.next().await {
                    entries.push(u.to_string());
                }
            }
        }

        let mut schema_fields = Value::Null;
        let mut table_detected = false;
        if inspect_table {
            if let Ok(Some(sch)) = GenericArrowReader::try_infer_uri_schema(parsed.clone()).await {
                table_detected = true;
                schema_fields = Value::Array(arrow_schema_fields_json(&sch));
            }
        }

        Ok(json!({
            "input": raw,
            "canonical": parsed.canonical_string(),
            "display": parsed.to_string(),
            "scheme": parsed.scheme(),
            "scheme_kind": format!("{:?}", parsed.scheme_kind()),
            "effective_target_path": parsed.effective_target_path(),
            "file_name": parsed.file_name(),
            "file_stem": parsed.file_stem(),
            "extension": parsed.extension(),
            "full_extensions": parsed.full_extensions(),
            "media_type": mt.to_string(),
            "encoding_mime": mt.encoding().as_str(),
            "compression_mimes": compressions,
            "is_compressed": mt.is_compressed(),
            "is_tabular": mt.encoding.is_tabular(),
            "hash_short": parsed.hash_short(),
            "hash_u64": format!("{:#018x}", parsed.hash_u64()),
            "table_detected": table_detected,
            "schema_fields": schema_fields,
            "entries": entries,
        }))
    }

    fn build_aws_context_from_params(
        &self,
        params: &Value,
    ) -> Result<(yggdryl::aws::AwsConfig, Arc<yggdryl::aws::AwsContext>)> {
        let mut aws_cfg = self.current_config().aws;
        aws_cfg.enabled = true;
        if let Some(prof) = opt_str(params, "profile").filter(|s| !s.trim().is_empty()) {
            aws_cfg.profile = Some(prof.trim().to_string());
        }
        if let Some(reg) = opt_str(params, "region").filter(|s| !s.trim().is_empty()) {
            aws_cfg.region = reg.trim().to_string();
        }
        let ctx = Arc::new(yggdryl::aws::AwsContext::new(aws_cfg.clone())?);
        Ok((aws_cfg, ctx))
    }

    fn rpc_aws_status(&self, params: &Value) -> Result<Value> {
        let mut aws_cfg = self.current_config().aws;
        if aws_cfg.has_credential_source() {
            aws_cfg.enabled = true;
        }
        if let Some(prof) = opt_str(params, "profile").filter(|s| !s.trim().is_empty()) {
            aws_cfg.enabled = true;
            aws_cfg.profile = Some(prof.trim().to_string());
        }
        let ctx = if opt_str(params, "profile").is_some() || !global_aws_context().config().enabled
        {
            Arc::new(yggdryl::aws::AwsContext::new(aws_cfg.clone())?)
        } else {
            global_aws_context()
        };
        let resolved_cred = ctx.resolve_credentials_sync();
        let region = resolved_cred
            .as_ref()
            .map(|c| c.region.clone())
            .filter(|r| !r.trim().is_empty())
            .unwrap_or_else(|| aws_cfg.region.clone());
        let expiration_ns = resolved_cred.as_ref().and_then(|c| c.expiration_ns);
        let cred_source = resolved_cred.map(|c| c.source);
        Ok(json!({
            "enabled": aws_cfg.enabled || cred_source.is_some(),
            "ready": aws_cfg.is_ready() || cred_source.is_some(),
            "region": region,
            "backend": aws_cfg.backend,
            "s3_bucket": aws_cfg.s3_bucket,
            "default_remote_model": aws_cfg.default_remote_model,
            "credential_source": cred_source,
            "expiration_ns": expiration_ns,
            "supported_scopes": ["s3", "s3tables", "iam", "sso", "bedrock", "sagemaker", "sts"],
            "cache_stats": ctx.stats(),
        }))
    }

    async fn rpc_aws_validate(&self, params: &Value) -> Result<Value> {
        let mut aws_cfg = self.current_config().aws;
        aws_cfg.enabled = true;
        if let Some(prof) = opt_str(params, "profile").filter(|s| !s.trim().is_empty()) {
            aws_cfg.profile = Some(prof.trim().to_string());
        }
        if let Some(reg) = opt_str(params, "region").filter(|s| !s.trim().is_empty()) {
            aws_cfg.region = reg.trim().to_string();
        }
        yggdryl::aws::configure_global_aws(aws_cfg);
        let ctx = global_aws_context();

        let s3_bucket = opt_str(params, "s3_bucket")
            .or_else(|| opt_str(params, "bucket"))
            .map(ToString::to_string)
            .or_else(|| ctx.config().s3_bucket.clone())
            .ok_or_else(|| Error::Config("missing required 's3_bucket' parameter".to_string()))?;

        let opts = yggdryl::aws::AwsStorageValidationOptions {
            s3_bucket,
            s3_prefix: opt_str(params, "s3_prefix")
                .unwrap_or("yggdryl-validation")
                .to_string(),
            s3_table_bucket: opt_str(params, "s3_table_bucket")
                .or_else(|| opt_str(params, "table_bucket"))
                .map(ToString::to_string),
            multipart_payload_bytes: opt_usize(params, "multipart_payload_bytes")
                .unwrap_or(10 * 1024 * 1024 + 321_000),
            cleanup: opt_bool(params, "cleanup").unwrap_or(true),
        };

        let report = yggdryl::aws::validate_aws_storage(&ctx, &opts).await?;
        Ok(serde_json::to_value(report)?)
    }

    async fn rpc_aws_s3tables(&self, params: &Value) -> Result<Value> {
        let (_aws_cfg, ctx) = self.build_aws_context_from_params(params)?;
        let client = yggdryl::aws::S3TablesClient::new(ctx);
        let action = opt_str(params, "action")
            .unwrap_or("list-buckets")
            .to_ascii_lowercase();

        match action.as_str() {
            "list-buckets" | "list_buckets" => {
                let buckets = client.list_table_buckets(opt_str(params, "prefix")).await?;
                Ok(json!({
                    "region": client.effective_region(),
                    "iceberg_rest_endpoint": client.iceberg_rest_endpoint(),
                    "table_buckets": buckets,
                }))
            }
            "create-bucket" | "create_bucket" => {
                let name = required_str(params, "table_bucket")?;
                let arn = client.create_table_bucket(name).await?;
                Ok(json!({ "name": name, "table_bucket_arn": arn }))
            }
            "list-namespaces" | "list_namespaces" => {
                let tb = required_str(params, "table_bucket")?;
                let namespaces = client.list_namespaces(tb).await?;
                Ok(json!({ "table_bucket_arn": tb, "namespaces": namespaces }))
            }
            "list-tables" | "list_tables" => {
                let tb = required_str(params, "table_bucket")?;
                let tables = client.list_tables(tb, opt_str(params, "namespace")).await?;
                Ok(json!({ "table_bucket_arn": tb, "tables": tables }))
            }
            other => Err(Error::Config(format!(
                "unknown aws.s3tables action '{other}' (expected list-buckets|create-bucket|list-namespaces|list-tables)"
            ))),
        }
    }

    async fn rpc_aws_iam(&self, params: &Value) -> Result<Value> {
        let (_aws_cfg, ctx) = self.build_aws_context_from_params(params)?;
        let client = yggdryl::aws::IamClient::new(Arc::clone(&ctx));
        let action = opt_str(params, "action")
            .unwrap_or("whoami")
            .to_ascii_lowercase();

        match action.as_str() {
            "whoami" => {
                let caller = yggdryl::aws::sts_get_caller_identity(&ctx).await?;
                let (target_type, principal_name) = parse_iam_principal_from_arn(&caller.arn);
                let iam_user = if target_type == "user" {
                    client.get_current_user().await.ok()
                } else {
                    None
                };
                Ok(json!({
                    "arn": caller.arn,
                    "account_id": caller.account_id,
                    "user_id": caller.user_id,
                    "target_type": target_type,
                    "principal_name": principal_name,
                    "iam_user": iam_user,
                }))
            }
            "list-users" | "list_users" => {
                let users = client.list_users(opt_str(params, "path_prefix")).await?;
                Ok(json!({ "users": users }))
            }
            "create-user" | "create_user" => {
                let name = required_str(params, "user_name")?;
                let user = client.create_user(name, opt_str(params, "path")).await?;
                Ok(serde_json::to_value(user)?)
            }
            "get-user" | "get_user" => {
                let user = if let Some(name) =
                    opt_str(params, "user_name").filter(|s| !s.trim().is_empty())
                {
                    client.get_user(name).await?
                } else {
                    client.get_current_user().await?
                };
                Ok(serde_json::to_value(user)?)
            }
            "update-user" | "update_user" => {
                let name = required_str(params, "user_name")?;
                client
                    .update_user(
                        name,
                        opt_str(params, "new_user_name"),
                        opt_str(params, "new_path"),
                    )
                    .await?;
                Ok(json!({
                    "updated": true,
                    "user_name": name,
                    "new_user_name": opt_str(params, "new_user_name"),
                }))
            }
            "delete-user" | "delete_user" => {
                let name = required_str(params, "user_name")?;
                client.delete_user(name).await?;
                Ok(json!({ "deleted": true, "user_name": name }))
            }
            "list-roles" | "list_roles" => {
                let roles = client.list_roles(opt_str(params, "path_prefix")).await?;
                Ok(json!({ "roles": roles }))
            }
            "create-role" | "create_role" => {
                let name = required_str(params, "role_name")?;
                let trust = required_str(params, "assume_role_policy")?;
                let role = client
                    .create_role(
                        name,
                        trust,
                        opt_str(params, "description"),
                        opt_str(params, "path"),
                    )
                    .await?;
                Ok(serde_json::to_value(role)?)
            }
            "get-role" | "get_role" => {
                let name = required_str(params, "role_name")?;
                let role = client.get_role(name).await?;
                Ok(serde_json::to_value(role)?)
            }
            "update-role" | "update_role" => {
                let name = required_str(params, "role_name")?;
                if let Some(trust) =
                    opt_str(params, "assume_role_policy").filter(|s| !s.trim().is_empty())
                {
                    client.update_assume_role_policy(name, trust).await?;
                }
                if params.get("description").is_some()
                    || params.get("max_session_duration_secs").is_some()
                {
                    client
                        .update_role(
                            name,
                            opt_str(params, "description"),
                            opt_u64(params, "max_session_duration_secs"),
                        )
                        .await?;
                }
                Ok(json!({ "updated": true, "role_name": name }))
            }
            "delete-role" | "delete_role" => {
                let name = required_str(params, "role_name")?;
                client.delete_role(name).await?;
                Ok(json!({ "deleted": true, "role_name": name }))
            }
            "list-policies" | "list_policies" => {
                let mut policies = Vec::new();
                if let Some(role_name) =
                    opt_str(params, "role_name").filter(|s| !s.trim().is_empty())
                {
                    for p in client.list_role_policies(role_name).await? {
                        policies.push(json!({
                            "policy_name": p,
                            "kind": "inline",
                            "scope": format!("role:{role_name}"),
                        }));
                    }
                    for ap in client.list_attached_role_policies(role_name).await? {
                        policies.push(json!({
                            "policy_name": ap.policy_name,
                            "kind": "managed",
                            "arn": ap.policy_arn,
                        }));
                    }
                } else {
                    let user_name = match opt_str(params, "user_name")
                        .filter(|s| !s.trim().is_empty())
                    {
                        Some(u) => u.to_string(),
                        None => {
                            let caller = yggdryl::aws::sts_get_caller_identity(&ctx).await?;
                            let (_, pname) = parse_iam_principal_from_arn(&caller.arn);
                            pname
                        }
                    };
                    for p in client.list_user_policies(&user_name).await? {
                        policies.push(json!({
                            "policy_name": p,
                            "kind": "inline",
                            "scope": format!("user:{user_name}"),
                        }));
                    }
                    for ap in client.list_attached_user_policies(&user_name).await? {
                        policies.push(json!({
                            "policy_name": ap.policy_name,
                            "kind": "managed",
                            "arn": ap.policy_arn,
                        }));
                    }
                }
                Ok(json!({ "policies": policies }))
            }
            "get-policy" | "get_policy" => {
                if let Some(arn) = opt_str(params, "policy_arn").filter(|s| !s.trim().is_empty()) {
                    let pol = client.get_policy(arn).await?;
                    Ok(serde_json::to_value(pol)?)
                } else if let Some(r_name) =
                    opt_str(params, "role_name").filter(|s| !s.trim().is_empty())
                {
                    let p_name = required_str(params, "policy_name")?;
                    let doc = client.get_role_policy(r_name, p_name).await?;
                    Ok(json!({
                        "role_name": r_name,
                        "policy_name": p_name,
                        "policy_document": doc,
                    }))
                } else {
                    let u_name = match opt_str(params, "user_name")
                        .filter(|s| !s.trim().is_empty())
                    {
                        Some(u) => u.to_string(),
                        None => {
                            let caller = yggdryl::aws::sts_get_caller_identity(&ctx).await?;
                            parse_iam_principal_from_arn(&caller.arn).1
                        }
                    };
                    let p_name = required_str(params, "policy_name")?;
                    let doc = client.get_user_policy(&u_name, p_name).await?;
                    Ok(json!({
                        "user_name": u_name,
                        "policy_name": p_name,
                        "policy_document": doc,
                    }))
                }
            }
            "put-policy" | "put_policy" => {
                if let Some(r_name) = opt_str(params, "role_name").filter(|s| !s.trim().is_empty())
                {
                    if let Some(arn) =
                        opt_str(params, "policy_arn").filter(|s| !s.trim().is_empty())
                    {
                        client.attach_role_policy(r_name, arn).await?;
                        Ok(json!({ "attached": true, "role_name": r_name, "policy_arn": arn }))
                    } else {
                        let p_name = required_str(params, "policy_name")?;
                        let doc = required_str(params, "policy_document")?;
                        client.put_role_policy(r_name, p_name, doc).await?;
                        Ok(json!({ "updated": true, "role_name": r_name, "policy_name": p_name }))
                    }
                } else if let Some(u_name) =
                    opt_str(params, "user_name").filter(|s| !s.trim().is_empty())
                {
                    if let Some(arn) =
                        opt_str(params, "policy_arn").filter(|s| !s.trim().is_empty())
                    {
                        client.attach_user_policy(u_name, arn).await?;
                        Ok(json!({ "attached": true, "user_name": u_name, "policy_arn": arn }))
                    } else {
                        let p_name = required_str(params, "policy_name")?;
                        let doc = required_str(params, "policy_document")?;
                        client.put_user_policy(u_name, p_name, doc).await?;
                        Ok(json!({ "updated": true, "user_name": u_name, "policy_name": p_name }))
                    }
                } else {
                    let p_name = required_str(params, "policy_name")?;
                    let doc = required_str(params, "policy_document")?;
                    let created = client
                        .create_policy(p_name, doc, opt_str(params, "description"))
                        .await?;
                    Ok(serde_json::to_value(created)?)
                }
            }
            "delete-policy" | "delete_policy" => {
                if let Some(r_name) = opt_str(params, "role_name").filter(|s| !s.trim().is_empty())
                {
                    if let Some(arn) =
                        opt_str(params, "policy_arn").filter(|s| !s.trim().is_empty())
                    {
                        client.detach_role_policy(r_name, arn).await?;
                        Ok(json!({ "detached": true, "role_name": r_name, "policy_arn": arn }))
                    } else {
                        let p_name = required_str(params, "policy_name")?;
                        client.delete_role_policy(r_name, p_name).await?;
                        Ok(json!({ "deleted": true, "role_name": r_name, "policy_name": p_name }))
                    }
                } else if let Some(u_name) =
                    opt_str(params, "user_name").filter(|s| !s.trim().is_empty())
                {
                    if let Some(arn) =
                        opt_str(params, "policy_arn").filter(|s| !s.trim().is_empty())
                    {
                        client.detach_user_policy(u_name, arn).await?;
                        Ok(json!({ "detached": true, "user_name": u_name, "policy_arn": arn }))
                    } else {
                        let p_name = required_str(params, "policy_name")?;
                        client.delete_user_policy(u_name, p_name).await?;
                        Ok(json!({ "deleted": true, "user_name": u_name, "policy_name": p_name }))
                    }
                } else {
                    let arn = required_str(params, "policy_arn")?;
                    client.delete_policy(arn).await?;
                    Ok(json!({ "deleted": true, "policy_arn": arn }))
                }
            }
            "ensure-permissions" | "ensure_permissions" => {
                let caller = yggdryl::aws::sts_get_caller_identity(&ctx).await?;
                let (inferred_type, inferred_principal) =
                    parse_iam_principal_from_arn(&caller.arn);
                let target_type = opt_str(params, "target_type")
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| s.to_ascii_lowercase())
                    .unwrap_or_else(|| {
                        if opt_str(params, "role_name").is_some() {
                            "role".to_string()
                        } else if opt_str(params, "user_name").is_some() {
                            "user".to_string()
                        } else {
                            inferred_type
                        }
                    });
                let apply = opt_bool(params, "apply").unwrap_or(false);
                let extra_buckets = opt_string_vec(params, "extra_buckets").unwrap_or_default();

                if target_type == "role" {
                    let role_name = opt_str(params, "role_name")
                        .filter(|s| !s.trim().is_empty())
                        .map(ToString::to_string)
                        .unwrap_or(inferred_principal);
                    let policy_name = opt_str(params, "policy_name")
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or(yggdryl::aws::DEFAULT_YGGDRYL_INLINE_POLICY_NAME);
                    let existing_doc = client.get_role_policy(&role_name, policy_name).await.ok();
                    let desired = yggdryl::aws::build_yggdryl_least_privilege_policy(
                        &caller.account_id,
                        &extra_buckets,
                        true,
                        true,
                    );
                    let (merged, added_actions, preserved_denies) =
                        yggdryl::aws::merge_yggdryl_policy_non_destructive(
                            existing_doc.as_ref(),
                            &desired,
                        );
                    if apply {
                        let serialized = serde_json::to_string_pretty(&merged)?;
                        client
                            .put_role_policy(&role_name, policy_name, &serialized)
                            .await?;
                    }
                    Ok(json!({
                        "target_type": "role",
                        "principal": role_name,
                        "role_name": role_name,
                        "policy_name": policy_name,
                        "account_id": caller.account_id,
                        "applied": apply,
                        "up_to_date": added_actions.is_empty(),
                        "needs_apply": !added_actions.is_empty(),
                        "added_actions": added_actions,
                        "missing_actions": added_actions,
                        "preserved_deny_statement_count": preserved_denies,
                        "proposed_policy": merged,
                        "policy_document": merged,
                    }))
                } else {
                    let user_name = opt_str(params, "user_name")
                        .filter(|s| !s.trim().is_empty())
                        .map(ToString::to_string)
                        .unwrap_or(inferred_principal);
                    let policy_name = match opt_str(params, "policy_name")
                        .filter(|s| !s.trim().is_empty())
                    {
                        Some(p) => p.to_string(),
                        None => {
                            let existing_names =
                                client.list_user_policies(&user_name).await.unwrap_or_default();
                            if existing_names.iter().any(|n| n == "yggdryl-dev-scope") {
                                "yggdryl-dev-scope".to_string()
                            } else {
                                yggdryl::aws::DEFAULT_YGGDRYL_INLINE_POLICY_NAME.to_string()
                            }
                        }
                    };
                    let rep = client
                        .preview_or_apply_yggdryl_user_permissions(
                            &user_name,
                            &policy_name,
                            &caller.account_id,
                            &extra_buckets,
                            apply,
                        )
                        .await?;
                    let up_to_date = rep.added_actions.is_empty();
                    Ok(json!({
                        "target_type": "user",
                        "principal": rep.user_name,
                        "user_name": rep.user_name,
                        "policy_name": rep.policy_name,
                        "account_id": rep.account_id,
                        "applied": rep.applied,
                        "up_to_date": up_to_date,
                        "needs_apply": !up_to_date,
                        "had_existing_policy": rep.had_existing_policy,
                        "preserved_deny_statement_count": rep.preserved_deny_statement_count,
                        "added_actions": rep.added_actions,
                        "missing_actions": rep.added_actions,
                        "proposed_policy": rep.merged_policy,
                        "policy_document": rep.merged_policy,
                    }))
                }
            }
            other => Err(Error::Config(format!(
                "unknown aws.iam action '{other}' (expected whoami|list-users|create-user|get-user|update-user|delete-user|list-roles|create-role|get-role|update-role|delete-role|list-policies|get-policy|put-policy|delete-policy|ensure-permissions)"
            ))),
        }
    }

    async fn rpc_aws_sso(&self, params: &Value) -> Result<Value> {
        let (aws_cfg, ctx) = self.build_aws_context_from_params(params)?;
        let prof_name = aws_cfg.effective_profile().to_string();
        let prof_settings = yggdryl::aws::load_aws_profile_settings(
            &prof_name,
            aws_cfg.resolved_credentials_file().as_deref(),
            aws_cfg.resolved_config_file().as_deref(),
        );
        let start_url = opt_str(params, "start_url")
            .filter(|s| !s.trim().is_empty())
            .map(ToString::to_string)
            .or_else(|| aws_cfg.sso_start_url.clone())
            .or_else(|| prof_settings.as_ref().and_then(|p| p.sso_start_url.clone()));
        let sso_region = opt_str(params, "sso_region")
            .filter(|s| !s.trim().is_empty())
            .map(ToString::to_string)
            .or_else(|| aws_cfg.sso_region.clone())
            .or_else(|| prof_settings.as_ref().and_then(|p| p.sso_region.clone()))
            .unwrap_or_else(|| aws_cfg.region.clone());
        let sso_session = opt_str(params, "sso_session")
            .filter(|s| !s.trim().is_empty())
            .map(ToString::to_string)
            .or_else(|| aws_cfg.sso_session.clone())
            .or_else(|| prof_settings.as_ref().and_then(|p| p.sso_session.clone()));
        let account_id = opt_str(params, "account_id")
            .filter(|s| !s.trim().is_empty())
            .map(ToString::to_string)
            .or_else(|| aws_cfg.sso_account_id.clone())
            .or_else(|| prof_settings.as_ref().and_then(|p| p.sso_account_id.clone()));
        let role_name = opt_str(params, "role_name")
            .filter(|s| !s.trim().is_empty())
            .map(ToString::to_string)
            .or_else(|| aws_cfg.sso_role_name.clone())
            .or_else(|| prof_settings.as_ref().and_then(|p| p.sso_role_name.clone()));

        let action = opt_str(params, "action")
            .unwrap_or("status")
            .to_ascii_lowercase();

        match action.as_str() {
            "status" => {
                let tok_opt = yggdryl::aws::find_fresh_sso_cached_token_sync(
                    &aws_cfg,
                    start_url.as_deref(),
                    sso_session.as_deref(),
                );
                Ok(json!({
                    "authenticated": tok_opt.is_some(),
                    "profile": prof_name,
                    "start_url": tok_opt.as_ref().map(|t| t.start_url.clone()).or(start_url),
                    "sso_region": tok_opt.as_ref().map(|t| t.region.clone()).unwrap_or(sso_region),
                    "sso_session": sso_session,
                    "account_id": account_id,
                    "role_name": role_name,
                    "expiration_ns": tok_opt.as_ref().and_then(|t| t.expiration_ns()),
                    "expires_at": tok_opt.as_ref().map(|t| t.expires_at.clone()),
                }))
            }
            "login" => {
                let s_url = start_url.ok_or_else(|| {
                    Error::Config(
                        "AWS SSO login requires 'start_url' (or sso_start_url in ~/.aws/config)"
                            .to_string(),
                    )
                })?;
                let open_browser = opt_bool(params, "open_browser").unwrap_or(true);
                let use_device = opt_bool(params, "device_code").unwrap_or(false);

                if use_device {
                    let dev =
                        yggdryl::aws::sso_start_device_authorization(&aws_cfg, &s_url, &sso_region)
                            .await?;
                    let auth_url = dev
                        .verification_uri_complete
                        .clone()
                        .unwrap_or_else(|| dev.verification_uri.clone());
                    let browser_opened = if open_browser {
                        try_open_system_browser(&auth_url)
                    } else {
                        false
                    };
                    let tok = yggdryl::aws::sso_poll_device_token(
                        &aws_cfg,
                        &dev,
                        sso_session.as_deref(),
                        std::time::Duration::from_secs(180),
                    )
                    .await?;
                    Ok(json!({
                        "authenticated": true,
                        "flow": "device_code",
                        "authorize_url": auth_url,
                        "user_code": dev.user_code,
                        "browser_opened": browser_opened,
                        "start_url": tok.start_url,
                        "sso_region": tok.region,
                        "expiration_ns": tok.expiration_ns(),
                    }))
                } else {
                    let flow = yggdryl::aws::SsoPkceLoginFlow::start(
                        &aws_cfg,
                        &s_url,
                        &sso_region,
                        sso_session.as_deref(),
                    )
                    .await?;
                    let auth_url = flow.authorize_url().to_string();
                    let redirect_uri = flow.redirect_uri().to_string();
                    let browser_opened = if open_browser {
                        try_open_system_browser(&auth_url)
                    } else {
                        false
                    };
                    let tok = flow
                        .wait_for_callback_and_exchange(std::time::Duration::from_secs(180))
                        .await?;
                    Ok(json!({
                        "authenticated": true,
                        "flow": "pkce_loopback",
                        "authorize_url": auth_url,
                        "redirect_uri": redirect_uri,
                        "browser_opened": browser_opened,
                        "start_url": tok.start_url,
                        "sso_region": tok.region,
                        "expiration_ns": tok.expiration_ns(),
                    }))
                }
            }
            "accounts" => {
                let tok = yggdryl::aws::load_or_refresh_sso_token(
                    &aws_cfg,
                    start_url.as_deref(),
                    &sso_region,
                    sso_session.as_deref(),
                )
                .await?
                .ok_or_else(|| {
                    Error::Config(
                        "no active AWS SSO token found — run 'yggdryl aws sso login' first"
                            .to_string(),
                    )
                })?;
                let eff_reg = if !tok.region.trim().is_empty() {
                    &tok.region
                } else {
                    &sso_region
                };
                let accounts = yggdryl::aws::sso_list_accounts_with_config(
                    &aws_cfg,
                    eff_reg,
                    &tok.access_token,
                )
                .await?;
                Ok(json!({ "accounts": accounts }))
            }
            "roles" => {
                let acct = account_id.ok_or_else(|| {
                    Error::Config(
                        "aws.sso 'roles' requires 'account_id' (or sso_account_id in profile)"
                            .to_string(),
                    )
                })?;
                let tok = yggdryl::aws::load_or_refresh_sso_token(
                    &aws_cfg,
                    start_url.as_deref(),
                    &sso_region,
                    sso_session.as_deref(),
                )
                .await?
                .ok_or_else(|| {
                    Error::Config(
                        "no active AWS SSO token found — run 'yggdryl aws sso login' first"
                            .to_string(),
                    )
                })?;
                let eff_reg = if !tok.region.trim().is_empty() {
                    &tok.region
                } else {
                    &sso_region
                };
                let roles = yggdryl::aws::sso_list_account_roles_with_config(
                    &aws_cfg,
                    eff_reg,
                    &tok.access_token,
                    &acct,
                )
                .await?;
                Ok(json!({ "account_id": acct, "roles": roles }))
            }
            "assume-role" | "assume_role" => {
                let target_role_arn = required_str(params, "role_arn")?;
                let base_creds = ctx.resolve_credentials().await?.ok_or_else(|| {
                    Error::Config(
                        "no base AWS credentials available to call STS AssumeRole".to_string(),
                    )
                })?;
                let assumed = yggdryl::aws::sts_assume_role(
                    &aws_cfg,
                    &base_creds,
                    target_role_arn,
                    opt_str(params, "role_session_name"),
                    opt_str(params, "external_id"),
                    opt_u64(params, "duration_secs").map(|d| d as u32),
                )
                .await?;
                if let Ok(mut guard) = self.config.write() {
                    guard.aws.enabled = true;
                    guard.aws.role_arn = Some(target_role_arn.to_string());
                    configure_global_aws(guard.aws.clone());
                }
                Ok(json!({
                    "assumed": true,
                    "role_arn": target_role_arn,
                    "region": assumed.region,
                    "expiration_ns": assumed.expiration_ns,
                    "cached_until_ns": assumed.cached_until_ns,
                    "credential_source": assumed.source,
                }))
            }
            other => Err(Error::Config(format!(
                "unknown aws.sso action '{other}' (expected status|login|accounts|roles|assume-role)"
            ))),
        }
    }

    async fn rpc_aws_bedrock(&self, params: &Value) -> Result<Value> {
        let (aws_cfg, ctx) = self.build_aws_context_from_params(params)?;
        let action = opt_str(params, "action")
            .unwrap_or("models")
            .to_ascii_lowercase();

        match action.as_str() {
            "models" => {
                let primary = yggdryl::aws::BedrockClient::new(Arc::clone(&ctx));
                let primary_reg = primary.effective_region();
                let (used_region, models) = match primary.list_foundation_models().await {
                    Ok(m) => (primary_reg, m),
                    Err(e) => {
                        let fb = yggdryl::aws::fallback_bedrock_region_for(&primary_reg);
                        if fb != primary_reg && aws_cfg.endpoint_for(&yggdryl::aws::AwsService::Bedrock).is_none() {
                            let fb_client =
                                yggdryl::aws::BedrockClient::new(Arc::clone(&ctx)).with_region(fb);
                            (fb.to_string(), fb_client.list_foundation_models().await?)
                        } else {
                            return Err(e);
                        }
                    }
                };
                Ok(json!({
                    "region": used_region,
                    "count": models.len(),
                    "models": models,
                }))
            }
            "profiles" => {
                let primary = yggdryl::aws::BedrockClient::new(Arc::clone(&ctx));
                let primary_reg = primary.effective_region();
                let (used_region, profiles) = match primary.list_inference_profiles().await {
                    Ok(p) => (primary_reg, p),
                    Err(e) => {
                        let fb = yggdryl::aws::fallback_bedrock_region_for(&primary_reg);
                        if fb != primary_reg && aws_cfg.endpoint_for(&yggdryl::aws::AwsService::Bedrock).is_none() {
                            let fb_client =
                                yggdryl::aws::BedrockClient::new(Arc::clone(&ctx)).with_region(fb);
                            (fb.to_string(), fb_client.list_inference_profiles().await?)
                        } else {
                            return Err(e);
                        }
                    }
                };
                Ok(json!({
                    "region": used_region,
                    "count": profiles.len(),
                    "profiles": profiles,
                }))
            }
            "sagemaker-endpoints" | "sagemaker_endpoints" | "endpoints" => {
                let client = yggdryl::aws::BedrockClient::new(Arc::clone(&ctx));
                let endpoints = client.list_sagemaker_endpoints().await?;
                Ok(json!({
                    "region": client.effective_region(),
                    "count": endpoints.len(),
                    "endpoints": endpoints,
                }))
            }
            "test" => {
                let discovered = yggdryl::aws::discover_aws_llm_models(&ctx)
                    .await
                    .unwrap_or_default();
                let requested_id = opt_str(params, "model_id")
                    .or_else(|| opt_str(params, "model"))
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| s.trim_start_matches("bedrock:").to_string());
                let spec = if let Some(ref req_id) = requested_id {
                    discovered
                        .iter()
                        .find(|s| {
                            s.id == *req_id
                                || s.id.trim_start_matches("bedrock:") == req_id
                                || matches!(&s.location, ModelLocation::AwsBedrock { model_id, .. } if model_id == req_id)
                        })
                        .cloned()
                        .unwrap_or_else(|| ModelSpec {
                            id: format!("bedrock:{req_id}"),
                            display_name: req_id.clone(),
                            family: infer_family_from_name(req_id),
                            precision: ModelPrecision::CloudManaged,
                            params_millions: 1_000,
                            location: ModelLocation::AwsBedrock {
                                model_id: req_id.clone(),
                            },
                            cloud_fallback_id: None,
                            capabilities: ModelCapabilities {
                                chat: true,
                                streaming: true,
                                tool_calling: true,
                                context_length: 128_000,
                            },
                        })
                } else if let Some(cheapest) =
                    yggdryl::aws::pick_cheapest_bedrock_model(&discovered)
                {
                    cheapest.clone()
                } else {
                    let fallback_id = "eu.amazon.nova-micro-v1:0".to_string();
                    ModelSpec {
                        id: format!("bedrock:{fallback_id}"),
                        display_name: "Amazon Nova Micro (EU Cross-Region)".to_string(),
                        family: ModelFamily::AmazonNova,
                        precision: ModelPrecision::CloudManaged,
                        params_millions: 1_000,
                        location: ModelLocation::AwsBedrock {
                            model_id: fallback_id,
                        },
                        cloud_fallback_id: None,
                        capabilities: ModelCapabilities {
                            chat: true,
                            streaming: true,
                            tool_calling: true,
                            context_length: 128_000,
                        },
                    }
                };

                let prompt = opt_str(params, "prompt")
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("Reply with a single word: READY");
                let max_tokens = opt_usize(params, "max_tokens").unwrap_or(24).max(1);
                let gcfg = GenerationConfig {
                    max_tokens,
                    temperature: 0.0,
                    ..Default::default()
                };
                let req = GenerationRequest::new(vec![ChatMessage::user(prompt)])
                    .with_config(gcfg.sanitized());

                let engine = yggdryl::aws::AwsEngine::new(aws_cfg)?;
                let t0 = monotonic_now_ns();
                let resp = engine.generate(&spec, &req, None).await?;
                let elapsed_ms = ((monotonic_now_ns().saturating_sub(t0)) as f64) / 1_000_000.0;

                Ok(json!({
                    "model_id": resp.model_id,
                    "spec_id": spec.id,
                    "output": resp.content,
                    "latency_ms": elapsed_ms,
                    "input_tokens": resp.usage.prompt_tokens,
                    "output_tokens": resp.usage.completion_tokens,
                    "total_tokens": resp.usage.total_tokens,
                }))
            }
            other => Err(Error::Config(format!(
                "unknown aws.bedrock action '{other}' (expected models|profiles|sagemaker-endpoints|test)"
            ))),
        }
    }

    fn rpc_hf_status(&self) -> Result<Value> {
        let cfg = self.current_config();
        Ok(json!({
            "endpoint": cfg.hf.endpoint,
            "token_configured": cfg.hf.token.as_ref().is_some_and(|t| !t.trim().is_empty()),
            "request_timeout_secs": cfg.hf.request_timeout_secs,
        }))
    }

    async fn rpc_hf_configure(&self, params: &Value) -> Result<Value> {
        {
            let mut guard = self
                .config
                .write()
                .map_err(|_| Error::Config("config lock poisoned".to_string()))?;
            if let Some(ep) = opt_str(params, "endpoint").filter(|s| !s.trim().is_empty()) {
                guard.hf.endpoint = ep.trim().to_string();
            }
            if params.get("clear_token").and_then(|v| v.as_bool()) == Some(true) {
                guard.hf.token = None;
            } else if let Some(tok) = opt_str(params, "token") {
                if tok.trim().is_empty() {
                    guard.hf.token = None;
                } else {
                    guard.hf.token = Some(tok.trim().to_string());
                }
            }
            if let Some(timeout) = opt_u64(params, "request_timeout_secs") {
                guard.hf.request_timeout_secs = timeout.max(5);
            }
        }
        if opt_bool(params, "save").unwrap_or(false) {
            let cfg = self.current_config();
            let _ = cfg.save_default().await?;
        }
        self.rpc_hf_status()
    }

    fn rpc_config_show(&self) -> Result<Value> {
        let mut cfg = self.current_config();
        // Redact raw secrets while preserving boolean presence indicators
        let has_hf_token = cfg.hf.token.is_some();
        let has_aws_secret = cfg.aws.secret_access_key.is_some();
        if has_hf_token {
            cfg.hf.token = Some("***redacted***".to_string());
        }
        if has_aws_secret {
            cfg.aws.secret_access_key = Some("***redacted***".to_string());
        }
        Ok(json!({
            "config_url": Config::default_url().to_string(),
            "supported_keys": CONFIG_KEYS,
            "has_hf_token": has_hf_token,
            "has_aws_secret": has_aws_secret,
            "config": cfg,
        }))
    }

    fn rpc_config_set(&self, params: &Value) -> Result<Value> {
        let key = required_str(params, "key")?;
        let val_raw = params
            .get("value")
            .ok_or_else(|| Error::Config("config.set requires 'value'".to_string()))?;
        let val_str = match val_raw {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        let summary = {
            let mut guard = self
                .config
                .write()
                .map_err(|_| Error::Config("config lock poisoned".to_string()))?;
            let s = guard.set_field(key, &val_str)?;
            configure_global_aws(guard.aws.clone());
            s
        };
        Ok(json!({
            "updated": true,
            "key": key,
            "summary": summary,
        }))
    }

    async fn rpc_config_save(&self, params: &Value) -> Result<Value> {
        let cfg = self.current_config();
        let saved_url = if let Some(u_str) = opt_str(params, "uri") {
            let url = URI::parse(u_str)?.to_url()?;
            cfg.save_to_url(&url).await?;
            url
        } else {
            cfg.save_default().await?
        };
        Ok(json!({
            "saved": true,
            "url": saved_url.to_string(),
        }))
    }

    async fn rpc_config_reset(&self) -> Result<Value> {
        let fresh = Config::default();
        if let Ok(mut guard) = self.config.write() {
            *guard = fresh.clone();
        }
        configure_global_aws(fresh.aws.clone());
        Ok(json!({
            "reset": true,
            "config": fresh,
        }))
    }

    async fn rpc_mcp_inspect(&self) -> Result<Value> {
        let mcp = self.mcp_server().await;
        Ok(json!({
            "server_info": mcp.server_info(),
            "capabilities": McpCapabilities::default(),
            "tools": mcp.list_tools(),
            "resources": mcp.list_resources(),
            "resource_templates": mcp.list_resource_templates(),
            "prompts": mcp.list_prompts(),
            "client_config": YggdrylMcpServer::client_config_json("yggdryl", None),
        }))
    }
}

// =============================================================================
// Helper Functions
// =============================================================================

fn effective_cache_root(config: &Config) -> PathBuf {
    let default_cfg_root = Config::default().cache.root_dir;
    if config.cache.root_dir != default_cfg_root {
        config.cache.root_dir.clone()
    } else {
        yggdryl_home_cache_root()
    }
}

fn load_overrides(cache_root: &Path) -> ModelOverrides {
    let path = cache_root.join("model_overrides.json");
    std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice::<ModelOverrides>(&b).ok())
        .unwrap_or_default()
}

fn opt_str<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(|x| x.as_str())
}

fn required_str<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    opt_str(v, key)
        .ok_or_else(|| Error::Config(format!("missing required string parameter '{key}'")))
}

fn opt_bool(v: &Value, key: &str) -> Option<bool> {
    v.get(key).and_then(|x| x.as_bool())
}

fn opt_u64(v: &Value, key: &str) -> Option<u64> {
    v.get(key).and_then(|x| x.as_u64())
}

fn opt_usize(v: &Value, key: &str) -> Option<usize> {
    v.get(key).and_then(|x| x.as_u64()).map(|n| n as usize)
}

fn opt_f64(v: &Value, key: &str) -> Option<f64> {
    v.get(key).and_then(|x| x.as_f64())
}

fn opt_string_vec(v: &Value, key: &str) -> Option<Vec<String>> {
    let field = v.get(key)?;
    if let Some(arr) = field.as_array() {
        let out: Vec<String> = arr
            .iter()
            .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
            .filter(|s| !s.is_empty())
            .collect();
        return if out.is_empty() { None } else { Some(out) };
    }
    if let Some(s) = field.as_str() {
        let out: Vec<String> = s
            .split(',')
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty())
            .collect();
        return if out.is_empty() { None } else { Some(out) };
    }
    None
}

fn parse_agent_kind(raw: Option<&str>) -> AgentKind {
    match raw.unwrap_or("custom").trim().to_ascii_lowercase().as_str() {
        "template" => AgentKind::Template,
        "specialist" => AgentKind::Specialist,
        "model_default" | "default" => AgentKind::ModelDefault,
        _ => AgentKind::Custom,
    }
}

fn parse_model_family(raw: &str) -> ModelFamily {
    match raw.trim().to_ascii_lowercase().replace('-', "_").as_str() {
        "llama" | "llama3" => ModelFamily::Llama,
        "smollm" | "smollm2" => ModelFamily::SmolLm,
        "qwen2" | "qwen2.5" => ModelFamily::Qwen2,
        "qwen3" => ModelFamily::Qwen3,
        "qwen3_moe" | "qwen3moe" => ModelFamily::Qwen3Moe,
        "deepseek" => ModelFamily::DeepSeek,
        "mistral" => ModelFamily::Mistral,
        "mixtral" => ModelFamily::Mixtral,
        "gemma" | "gemma2" | "gemma3" => ModelFamily::Gemma,
        "glm" | "glm4" => ModelFamily::Glm,
        "nemotron" => ModelFamily::Nemotron,
        "claude" => ModelFamily::Claude,
        "amazon_nova" | "nova" => ModelFamily::AmazonNova,
        other => ModelFamily::Custom(other.to_string()),
    }
}

fn infer_family_from_name(name: &str) -> ModelFamily {
    let lower = name.to_ascii_lowercase();
    if lower.contains("qwen3") && (lower.contains("a3b") || lower.contains("a10b") || lower.contains("a22b") || lower.contains("moe")) {
        ModelFamily::Qwen3Moe
    } else if lower.contains("qwen3") {
        ModelFamily::Qwen3
    } else if lower.contains("qwen") {
        ModelFamily::Qwen2
    } else if lower.contains("smollm") {
        ModelFamily::SmolLm
    } else if lower.contains("deepseek") {
        ModelFamily::DeepSeek
    } else if lower.contains("mixtral") {
        ModelFamily::Mixtral
    } else if lower.contains("mistral") {
        ModelFamily::Mistral
    } else if lower.contains("gemma") {
        ModelFamily::Gemma
    } else if lower.contains("nemotron") {
        ModelFamily::Nemotron
    } else if lower.contains("glm") {
        ModelFamily::Glm
    } else {
        ModelFamily::Llama
    }
}

fn parse_model_precision(raw: &str) -> ModelPrecision {
    match raw.trim().to_ascii_lowercase().replace(['-', '_'], "").as_str() {
        "fp32" | "f32" => ModelPrecision::Fp32,
        "fp16" | "f16" => ModelPrecision::Fp16,
        "bf16" => ModelPrecision::Bf16,
        "q8" | "q80" => ModelPrecision::Q8_0,
        "q6" | "q6k" => ModelPrecision::Q6K,
        "q5" | "q5km" => ModelPrecision::Q5KM,
        "q4km" | "q4k" => ModelPrecision::Q4KM,
        "q40" | "q4" => ModelPrecision::Q4_0,
        "q3k" | "q3" => ModelPrecision::Q3K,
        "q2k" | "q2" => ModelPrecision::Q2K,
        "cloud" | "cloudmanaged" => ModelPrecision::CloudManaged,
        _ => ModelPrecision::Q4KM,
    }
}

fn infer_precision_from_name(name: &str) -> ModelPrecision {
    let lower = name.to_ascii_lowercase();
    if lower.contains("bf16") {
        ModelPrecision::Bf16
    } else if lower.contains("fp16") || lower.contains("f16") {
        ModelPrecision::Fp16
    } else if lower.contains("q8") {
        ModelPrecision::Q8_0
    } else if lower.contains("q6") {
        ModelPrecision::Q6K
    } else if lower.contains("q5") {
        ModelPrecision::Q5KM
    } else if lower.contains("q4_0") {
        ModelPrecision::Q4_0
    } else if lower.contains("q3") {
        ModelPrecision::Q3K
    } else if lower.contains("q2") {
        ModelPrecision::Q2K
    } else {
        ModelPrecision::Q4KM
    }
}

fn synthesize_local_file_spec(path: &Path, params_millions_override: Option<u64>) -> ModelSpec {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("local-model");
    let id = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>();
    let precision = infer_precision_from_name(stem);
    let family = infer_family_from_name(stem);
    let file_bytes = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let est_params_m = params_millions_override.unwrap_or_else(|| {
        if file_bytes == 0 {
            135
        } else {
            ((file_bytes as f64) / precision.bytes_per_param().max(0.5) / 1_000_000.0).ceil() as u64
        }
    });
    let sibling_tok = path.parent().map(|d| d.join("tokenizer.json")).filter(|p| p.is_file());

    ModelSpec {
        id: id.clone(),
        display_name: stem.to_string(),
        family,
        precision,
        params_millions: est_params_m.max(1),
        location: ModelLocation::Local {
            weights_path: path.to_path_buf(),
            tokenizer_path: sibling_tok,
        },
        cloud_fallback_id: None,
        capabilities: ModelCapabilities {
            chat: true,
            streaming: true,
            tool_calling: true,
            context_length: 8192,
        },
    }
}

fn synthesize_hf_repo_spec(shorthand: &str) -> Result<ModelSpec> {
    let (repo_part, quant_opt) = match shorthand.split_once(':') {
        Some((r, q)) => (r.trim(), Some(q.trim())),
        None => (shorthand.trim(), None),
    };
    let Some((owner, repo)) = repo_part.split_once('/') else {
        return Err(Error::Config(format!(
            "invalid HuggingFace repo shorthand '{shorthand}' (expected owner/repo[:quant])"
        )));
    };
    if owner.is_empty() || repo.is_empty() {
        return Err(Error::Config(format!(
            "invalid HuggingFace repo shorthand '{shorthand}'"
        )));
    }
    let quant_tag = quant_opt.unwrap_or("Q4_K_M");
    let precision = infer_precision_from_name(quant_tag);
    let family = infer_family_from_name(repo);
    let base_repo_stem = repo.trim_end_matches("-GGUF").trim_end_matches("-gguf");
    let filename = if quant_tag.ends_with(".gguf") {
        quant_tag.to_string()
    } else {
        format!("{base_repo_stem}-{quant_tag}.gguf")
    };
    let id = format!(
        "{}-{}",
        base_repo_stem.to_ascii_lowercase(),
        quant_tag.to_ascii_lowercase().trim_end_matches(".gguf")
    );
    let est_params_m = infer_params_millions_from_repo_name(base_repo_stem);

    Ok(ModelSpec {
        id,
        display_name: format!("{owner}/{base_repo_stem} ({quant_tag})"),
        family,
        precision,
        params_millions: est_params_m,
        location: ModelLocation::Hf {
            repo_id: format!("{owner}/{repo}"),
            filename,
            revision: "main".to_string(),
            tokenizer_repo_id: None,
            tokenizer_filename: None,
        },
        cloud_fallback_id: None,
        capabilities: ModelCapabilities {
            chat: true,
            streaming: true,
            tool_calling: true,
            context_length: 32_768,
        },
    })
}

fn infer_params_millions_from_repo_name(name: &str) -> u64 {
    let lower = name.to_ascii_lowercase();
    for token in lower.split(|c: char| !c.is_ascii_alphanumeric() && c != '.') {
        if let Some(num_str) = token.strip_suffix('b') {
            if let Ok(b) = num_str.parse::<f64>() {
                if b > 0.0 && b < 2000.0 {
                    return (b * 1000.0).round() as u64;
                }
            }
        }
        if let Some(num_str) = token.strip_suffix('m') {
            if let Ok(m) = num_str.parse::<u64>() {
                if (10..=50_000).contains(&m) {
                    return m;
                }
            }
        }
    }
    7_000
}

fn parse_iam_principal_from_arn(arn: &str) -> (String, String) {
    if let Some((_, tail)) = arn.split_once(":user/") {
        let user_name = tail.rsplit('/').next().unwrap_or(tail).to_string();
        return ("user".to_string(), user_name);
    }
    if let Some((_, tail)) = arn.split_once(":assumed-role/") {
        let role_name = tail.split('/').next().unwrap_or(tail).to_string();
        return ("role".to_string(), role_name);
    }
    if let Some((_, tail)) = arn.split_once(":role/") {
        let role_name = tail.rsplit('/').next().unwrap_or(tail).to_string();
        return ("role".to_string(), role_name);
    }
    ("user".to_string(), arn.to_string())
}

fn try_open_system_browser(url: &str) -> bool {
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .is_ok()
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(url)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .is_ok()
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open")
            .arg(url)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .is_ok()
    }
}

fn parse_table_format(raw: &str) -> Result<TableFormat> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "parquet" | "pq" => Ok(TableFormat::Parquet),
        "arrow" | "ipc" | "arrow_ipc" | "feather" => Ok(TableFormat::ArrowIpc),
        "avro" => Ok(TableFormat::Avro),
        "iceberg" => Ok(TableFormat::Iceberg),
        "dram" | "mem" => Ok(TableFormat::Dram),
        "csv" => Ok(TableFormat::Csv),
        "tsv" => Ok(TableFormat::Tsv),
        "json" => Ok(TableFormat::Json),
        "jsonl" | "ndjson" | "jsonlines" => Ok(TableFormat::JsonLines),
        "excel" | "xlsx" | "xlsm" => Ok(TableFormat::Excel),
        other => Err(Error::Config(format!("unsupported table format '{other}'"))),
    }
}

fn parse_write_mode(raw: &str) -> Result<WriteMode> {
    raw.trim().parse::<WriteMode>()
}

fn parse_table_compression(raw: Option<&str>) -> TableCompression {
    match raw.unwrap_or("auto").trim().to_ascii_lowercase().as_str() {
        "none" | "uncompressed" => TableCompression::None,
        "gzip" | "gz" => TableCompression::Gzip,
        "zstd" | "zst" => TableCompression::Zstd,
        "lz4" => TableCompression::Lz4,
        "snappy" => TableCompression::Snappy,
        "deflate" => TableCompression::Deflate,
        _ => TableCompression::Auto,
    }
}

fn parse_rpc_by_selector(
    params: &Value,
    for_read: bool,
    force_dedup: bool,
) -> Result<Option<BySelector>> {
    let Some(by_val) = params.get("by") else {
        return Ok(None);
    };
    if by_val.is_null() {
        return Ok(None);
    }
    let mut sel = if let Some(s) = by_val.as_str() {
        if s.trim().is_empty() {
            return Ok(None);
        }
        BySelector::parse(s)?
    } else if let Some(arr) = by_val.as_array() {
        let cols: Vec<String> = arr
            .iter()
            .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
            .filter(|s| !s.is_empty())
            .collect();
        if cols.is_empty() {
            return Ok(None);
        }
        BySelector::columns(cols)
    } else {
        return Err(Error::Config(
            "'by' parameter must be a column/predicate string or array of column names"
                .to_string(),
        ));
    };

    if let Some(ord) = opt_str(params, "order_by").filter(|s| !s.trim().is_empty()) {
        sel = sel.with_order_by(ord);
    }
    if let Some(keep_raw) = opt_str(params, "keep").filter(|s| !s.trim().is_empty()) {
        sel = sel.with_keep(keep_raw.parse::<ByKeepStrategy>()?);
    }
    if let Some(explicit_dedup) = opt_bool(params, "deduplicate") {
        sel.deduplicate_on_read = explicit_dedup;
    } else if (for_read || force_dedup)
        && !sel.columns.is_empty()
        && sel.predicate.is_none()
        && sel.range_min.is_none()
        && sel.range_max.is_none()
    {
        sel.deduplicate_on_read = true;
    }
    Ok(Some(sel))
}

fn parse_partition_spec_entry(raw: &str) -> Result<(String, PartitionTransform)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(Error::Config("partition spec entry cannot be empty".to_string()));
    }
    if trimmed.ends_with(')') {
        if let Some(open_idx) = trimmed.rfind('(') {
            if open_idx > 0 {
                let fn_part = trimmed[..open_idx].trim();
                let col_part = trimmed[open_idx + 1..trimmed.len() - 1].trim();
                if !col_part.is_empty() {
                    if let Ok(tf) = fn_part.parse::<PartitionTransform>() {
                        return Ok((col_part.to_string(), tf));
                    }
                }
            }
        }
    }
    if let Some((col, tf_str)) = trimmed.split_once(':') {
        let col_clean = col.trim();
        let tf_clean = tf_str.trim();
        if !col_clean.is_empty() && !tf_clean.is_empty() {
            let tf = tf_clean.parse::<PartitionTransform>()?;
            return Ok((col_clean.to_string(), tf));
        }
    }
    Ok((trimmed.to_string(), PartitionTransform::Identity))
}

async fn maybe_apply_iceberg_partition_by(tbl: &Table, cols: &[String]) -> Result<()> {
    if cols.is_empty() || tbl.format() != TableFormat::Iceberg {
        return Ok(());
    }
    let root_url = match tbl.uri() {
        URI::Url(URL::Iceberg(ice)) => ice.resolve_storage_url()?,
        URI::Url(u) => u.clone(),
        other => other.to_url()?,
    };
    if let Ok(ice_tbl) = IcebergTable::open_existing(root_url, IcebergConfig::default()).await {
        let mut specs = Vec::with_capacity(cols.len());
        for c in cols {
            specs.push(parse_partition_spec_entry(c)?);
        }
        let _ = ice_tbl.update_partition_spec(specs).await?;
    }
    Ok(())
}

fn build_table_write_options(params: &Value, default_mode: WriteMode) -> Result<TableWriteOptions> {
    let mode = match opt_str(params, "mode").or_else(|| opt_str(params, "write_mode")) {
        Some(m) if !m.trim().is_empty() => parse_write_mode(m)?,
        _ => default_mode,
    };
    let by = parse_rpc_by_selector(params, false, false)?;
    let mut wopts = TableWriteOptions {
        mode,
        by,
        merge_preserve_unmentioned_columns: opt_bool(params, "preserve_unmentioned_columns")
            .unwrap_or(true),
        auto_cast: opt_bool(params, "auto_cast").unwrap_or(true),
        auto_add_columns: opt_bool(params, "auto_add_columns").unwrap_or(true),
        ..Default::default()
    };
    wopts.format.compression = parse_table_compression(opt_str(params, "compression"));
    wopts.format.iceberg_branch = opt_str(params, "branch").map(ToString::to_string);
    wopts.format.excel_sheet = opt_str(params, "sheet")
        .or_else(|| opt_str(params, "target_sheet"))
        .or_else(|| opt_str(params, "targetSheet"))
        .map(ToString::to_string);
    Ok(wopts)
}

fn arrow_schema_fields_json(schema: &arrow_schema::Schema) -> Vec<Value> {
    schema
        .fields()
        .iter()
        .map(|f| {
            let meta: BTreeMap<String, String> = f
                .metadata()
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            json!({
                "name": f.name(),
                "type": format!("{}", f.data_type()),
                "nullable": f.is_nullable(),
                "metadata": meta,
            })
        })
        .collect()
}

fn batches_to_json_array(batches: &[arrow_array::RecordBatch], limit: Option<usize>) -> Value {
    let total: usize = batches.iter().map(|b| b.num_rows()).sum();
    if total == 0 {
        return json!([]);
    }
    let max_rows = limit.unwrap_or(total).max(1);
    let raw = ArrowDisplay::render_batches(
        batches,
        &DisplayOptions {
            style: DisplayStyle::Json,
            max_rows,
            show_footer: false,
            show_stats: false,
            ..Default::default()
        },
    );
    serde_json::from_str(&raw).unwrap_or_else(|_| json!([]))
}

fn slice_batches_offset_limit(
    batches: &[arrow_array::RecordBatch],
    offset: usize,
    limit: Option<usize>,
) -> Vec<arrow_array::RecordBatch> {
    let mut skipped = 0usize;
    let mut remaining = limit.unwrap_or(usize::MAX);
    let mut out = Vec::new();

    for b in batches {
        if remaining == 0 {
            break;
        }
        let n = b.num_rows();
        if skipped + n <= offset {
            skipped += n;
            continue;
        }
        let start = offset.saturating_sub(skipped);
        skipped = offset;
        let avail = n - start;
        let take = avail.min(remaining);
        if take > 0 {
            out.push(b.slice(start, take));
            remaining -= take;
        }
    }
    out
}

fn apply_sql_bindings(sql: &str, bindings_opt: Option<&Value>) -> Result<String> {
    let Some(bindings_val) = bindings_opt else {
        return Ok(sql.to_string());
    };
    let mut pairs: Vec<(String, String)> = Vec::new();
    if let Some(obj) = bindings_val.as_object() {
        for (name, uri_val) in obj {
            if let Some(u) = uri_val.as_str() {
                pairs.push((name.clone(), u.to_string()));
            }
        }
    } else if let Some(arr) = bindings_val.as_array() {
        for item in arr {
            let name = required_str(item, "name")?.to_string();
            let uri = required_str(item, "uri")?.to_string();
            pairs.push((name, uri));
        }
    }
    if pairs.is_empty() {
        return Ok(sql.to_string());
    }

    let ctes: Vec<String> = pairs
        .into_iter()
        .map(|(alias, uri)| {
            let safe_alias = alias.replace('"', "\"\"");
            let safe_uri = uri.replace('\\', "/").replace('\'', "''");
            format!("\"{safe_alias}\" AS (SELECT * FROM '{safe_uri}')")
        })
        .collect();

    let trimmed = sql.trim();
    let upper = trimmed.to_ascii_uppercase();
    if upper.starts_with("WITH ") && !upper.starts_with("WITH RECURSIVE ") {
        let rest = &trimmed[5..];
        Ok(format!("WITH {}, {rest}", ctes.join(", ")))
    } else {
        Ok(format!("WITH {} {trimmed}", ctes.join(", ")))
    }
}

fn build_iceberg_expression(params: &Value) -> Result<Expression> {
    if let Some(q) = opt_str(params, "query").or_else(|| opt_str(params, "sql")) {
        if !q.trim().is_empty() {
            return Expression::parse(q.trim());
        }
    }
    let select_cols = opt_string_vec(params, "select")
        .or_else(|| opt_string_vec(params, "columns"));
    let proj_sql = select_cols
        .map(|v| v.join(", "))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "*".to_string());
    let mut sql = format!("SELECT {proj_sql} FROM iceberg_table");
    if let Some(w) = opt_str(params, "where")
        .or_else(|| opt_str(params, "filter"))
        .filter(|s| !s.trim().is_empty())
    {
        sql.push_str(&format!(" WHERE {w}"));
    }
    if let Some(ord) = opt_str(params, "order_by").filter(|s| !s.trim().is_empty()) {
        sql.push_str(&format!(" ORDER BY {ord}"));
    }
    if let Some(lim) = opt_usize(params, "limit") {
        sql.push_str(&format!(" LIMIT {lim}"));
    }
    if let Some(off) = opt_usize(params, "offset").filter(|&o| o > 0) {
        sql.push_str(&format!(" OFFSET {off}"));
    }
    if sql == "SELECT * FROM iceberg_table" {
        return Ok(Expression::Select(Box::new(SelectExpr {
            projections: vec![Expression::Wildcard],
            ..Default::default()
        })));
    }
    Expression::parse_sql(&sql)
}

fn parse_openai_messages(body: &Value) -> Result<Vec<ChatMessage>> {
    let arr = body
        .get("messages")
        .and_then(|v| v.as_array())
        .ok_or_else(|| Error::Config("OpenAI chat request requires 'messages' array".to_string()))?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let role_str = opt_str(item, "role").unwrap_or("user");
        let content = match item.get("content") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(parts)) => parts
                .iter()
                .filter_map(|p| {
                    p.get("text")
                        .and_then(|t| t.as_str())
                        .or_else(|| p.as_str())
                })
                .collect::<Vec<_>>()
                .join("\n"),
            _ => String::new(),
        };
        let msg = match role_str.to_ascii_lowercase().as_str() {
            "system" | "developer" => ChatMessage::system(content),
            "assistant" => ChatMessage::assistant(content),
            "tool" => {
                let name = opt_str(item, "name")
                    .or_else(|| opt_str(item, "tool_call_id"))
                    .unwrap_or("tool");
                ChatMessage::tool(name, content)
            }
            _ => ChatMessage::user(content),
        };
        out.push(msg);
    }
    Ok(out)
}

fn build_openai_completion_json(
    id: &str,
    created: i64,
    model: &str,
    content: &str,
    finish_reason: &str,
    prompt_tokens: usize,
    completion_tokens: usize,
) -> Value {
    json!({
        "id": id,
        "object": "chat.completion",
        "created": created,
        "model": model,
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": content,
            },
            "finish_reason": finish_reason,
        }],
        "usage": {
            "prompt_tokens": prompt_tokens,
            "completion_tokens": completion_tokens,
            "total_tokens": prompt_tokens + completion_tokens,
        }
    })
}
