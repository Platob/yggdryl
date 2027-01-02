//! Unified `AgentManager` — centralizes ALL agents (default per-model agents, custom/session
//! agents with prebuilt Arrow/Iceberg v3 memory, templates, and recursive nested inner specialist
//! agents), using generic `URI` as unique ID & storage location (`file:///.../.cache/yggdryl/agents/<name>`),
//! with non-blocking periodic async auto-saving and best-effort crash-resumable sessions.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use chrono::Utc;
use serde::{Deserialize, Serialize};

use crate::agent::{
    A2AMessage, A2AOp, Agent, AgentKind, AgentManifest, AgentMode, AgentProfile, BaseAgent,
    BaseTool, MoeRouter, PROJECT_MODEL_ID, ReflectionHub, ReflectionKind, RefinementConfig,
    RefinementReport, SelfCritic, SelfImprover, sanitize_agent_segment,
};
use crate::engine::BaseEngine;
use crate::error::{Error, Result};
use crate::hardware::BaseHardwareProbe;
use crate::iceberg::monotonic_now_ns;
use crate::llm::{BaseLlm, GenerationConfig, Llm};
use crate::memory::{
    ArrowMemoryConfig, ArrowMemoryStore, ContextCategory, DramPool, MemoryRecordKind, VariantValue,
    yggdryl_agents_dir,
};
use crate::model::{ModelRegistry, ModelSpec};
use crate::source::SourceRouter;
use crate::uri::{BaseURI, Lrl, URI};

/// Default idle TTL before unused custom agents are garbage collected (14 days).
pub const DEFAULT_AGENT_IDLE_TTL_SECS: u64 = 14 * 24 * 3600;
/// Default maximum custom agents retained before oldest idle custom agents are swept.
pub const DEFAULT_MAX_CUSTOM_AGENTS: usize = 32;
/// Default periodic background auto-save interval in milliseconds (`1500ms`).
pub const DEFAULT_AUTOSAVE_INTERVAL_MS: u64 = 1_500;

/// Best-effort resumable session checkpoint persisted asynchronously at `<root_uri>/session_checkpoint.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionCheckpoint {
    pub active_agent_uri: String,
    pub active_agent_name: String,
    pub active_branch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_flight_prompt: Option<String>,
    #[serde(default, alias = "updated_at_us")]
    pub updated_at_ns: i64,
    pub autosave_ticks: u64,
}

/// Summary row for `/agents` listing across default model agents, custom agents, and templates.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentSummary {
    #[serde(default = "crate::uuid_ext::uuid_v7_now")]
    pub uuid: uuid::Uuid,
    pub uri: String,
    pub name: String,
    pub kind: AgentKind,
    pub model_id: String,
    pub active_branch: String,
    pub is_active: bool,
    pub is_project_tuned: bool,
    pub is_remote_cloud: bool,
    pub message_count: usize,
    pub memory_records: usize,
    pub child_count: usize,
    pub total_tokens: u64,
    pub saved_vs_haiku_usd: f64,
    pub updated_at_ms: i64,
}

/// Output of an `@A2A`-delegated recursive specialist execution.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DelegationResult {
    pub worker_uri: String,
    pub worker_name: String,
    pub route_path: Vec<String>,
    pub model_id: String,
    pub request_wire: String,
    pub response_wire: String,
    pub a2a_tokens_saved: u64,
    pub content: String,
    pub quality_score: f32,
    pub latency_ms: u64,
}

/// Summary returned by `AgentManager::consolidate_to_model()`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConsolidationReport {
    pub refinement: RefinementReport,
    pub records_before: usize,
    pub records_after: usize,
    pub memory_bytes_after: u64,
    pub corrections_absorbed: usize,
}

/// Summary returned by `AgentManager::gc_agents()`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AgentGcReport {
    pub dead_empty_removed: usize,
    pub expired_removed: usize,
    pub capped_removed: usize,
    pub remaining_agents: usize,
}

/// Unified centralized `AgentManager` bridging `Engine`, `ModelRegistry`, and URI-addressed `Agent`s,
/// with periodic non-blocking async saves and best-effort crash-resumable session recovery.
pub struct AgentManager {
    root_uri: URI,
    engine: Arc<dyn BaseEngine>,
    registry: Arc<ModelRegistry>,
    probe: Arc<dyn BaseHardwareProbe>,
    dram: Arc<DramPool>,
    moe: Arc<MoeRouter>,
    improver: Arc<SelfImprover>,
    source: Arc<SourceRouter>,
    hub: Arc<ReflectionHub>,
    memory_config: ArrowMemoryConfig,
    default_generation: GenerationConfig,
    default_system_prompt: String,
    default_max_context: usize,
    default_tools: Vec<Arc<dyn BaseTool>>,
    agents: RwLock<BTreeMap<String, Arc<Agent>>>,
    active_uri: RwLock<String>,
    msg_seq: AtomicU64,
    default_mode: RwLock<AgentMode>,
    save_notify: Arc<tokio::sync::Notify>,
    stop_autosave: Arc<tokio::sync::Notify>,
    autosave_running: AtomicBool,
    autosave_ticks: AtomicU64,
}

impl AgentManager {
    /// Creates a new `AgentManager` rooted at `$HOME/.cache/yggdryl/agents` (or custom `root_uri`),
    /// loads persisted agents on disk (self-healing from Arrow/Iceberg WAL & audit tables if needed),
    /// provisions a default `Agent` for every registered `Model`, and selects the initial active agent.
    #[allow(clippy::too_many_arguments)]
    pub fn open(
        root_uri: URI,
        engine: Arc<dyn BaseEngine>,
        registry: Arc<ModelRegistry>,
        probe: Arc<dyn BaseHardwareProbe>,
        dram: Arc<DramPool>,
        moe: Arc<MoeRouter>,
        improver: Arc<SelfImprover>,
        source: Arc<SourceRouter>,
        hub: Arc<ReflectionHub>,
        memory_config: ArrowMemoryConfig,
        default_generation: GenerationConfig,
        default_system_prompt: String,
        default_max_context: usize,
        default_tools: Vec<Arc<dyn BaseTool>>,
        preferred_model_id: &str,
    ) -> Result<Self> {
        if let Some(lrl) = root_uri.as_url().and_then(|u| u.as_lrl()) {
            if let Ok(path) = lrl.to_path() {
                std::fs::create_dir_all(&path)?;
            }
        }

        let mgr = Self {
            root_uri,
            engine,
            registry,
            probe,
            dram,
            moe,
            improver,
            source,
            hub,
            memory_config,
            default_generation,
            default_system_prompt,
            default_max_context: default_max_context.max(512),
            default_tools,
            agents: RwLock::new(BTreeMap::new()),
            active_uri: RwLock::new(String::new()),
            msg_seq: AtomicU64::new(1),
            default_mode: RwLock::new(AgentMode::Guided),
            save_notify: Arc::new(tokio::sync::Notify::new()),
            stop_autosave: Arc::new(tokio::sync::Notify::new()),
            autosave_running: AtomicBool::new(false),
            autosave_ticks: AtomicU64::new(0),
        };

        // 1. Provision a default Agent for every registered binary Model (raw or rewritten).
        mgr.ensure_default_model_agents()?;

        // 2. Discover & hydrate persisted custom/template/modified agents from disk folders (best-effort!).
        mgr.discover_persisted_agents_sync();

        // 3. Pick initial active agent: preferred model's default agent (shell calls recover_last_or_default).
        let initial = mgr
            .resolve_agent(preferred_model_id)
            .or_else(|_| mgr.resolve_agent(PROJECT_MODEL_ID))
            .or_else(|_| mgr.resolve_agent("smollm2-135m-q4"))?;
        mgr.seed_default_specialists(&initial)?;
        if let Ok(mut guard) = mgr.active_uri.write() {
            *guard = initial.uri().canonical_string();
        }
        Ok(mgr)
    }

    /// Default agents root URI (`file:///.../.cache/yggdryl/agents`).
    pub fn default_root_uri() -> URI {
        URI::from(Lrl::from_path(&yggdryl_agents_dir()))
    }

    /// Returns the root `URI` folder storing all agents.
    pub fn root_uri(&self) -> &URI {
        &self.root_uri
    }

    /// URI of the best-effort resumable session checkpoint (`<root_uri>/session_checkpoint.json`).
    pub fn checkpoint_uri(&self) -> Result<URI> {
        self.root_uri.join("session_checkpoint.json")
    }

    /// Returns the shared centralized `ReflectionHub`.
    pub fn hub(&self) -> Arc<ReflectionHub> {
        Arc::clone(&self.hub)
    }

    /// Returns the currently active `Agent`.
    pub fn active(&self) -> Arc<Agent> {
        let key = self
            .active_uri
            .read()
            .map(|g| g.clone())
            .unwrap_or_default();
        if let Ok(map) = self.agents.read() {
            if let Some(a) = map.get(&key) {
                return Arc::clone(a);
            }
            if let Some(first) = map.values().next() {
                return Arc::clone(first);
            }
        }
        panic!("AgentManager initialized with zero agents")
    }

    /// Switches the active `Agent` by URI, folder path, name, 1-based `#`, or unique prefix,
    /// and signals the async background auto-saver.
    pub fn set_active(&self, query: &str) -> Result<Arc<Agent>> {
        let target = self.resolve_agent(query)?;
        let _ = self.seed_default_specialists(&target);
        if let Ok(mut guard) = self.active_uri.write() {
            *guard = target.uri().canonical_string();
        }
        self.hub.set_stats(target.stats());
        self.save_notify.notify_one();
        Ok(target)
    }

    // =========================================================================
    // Best-Effort Session Recovery & Async Background Auto-Saver
    // =========================================================================

    /// Launches the non-blocking background periodic + event-driven session auto-saver task
    /// (idempotent — safe to call multiple times).
    ///
    /// Saves dirty agents, commits pending Iceberg v3 hourly chunks, and updates
    /// `<root_uri>/session_checkpoint.json` asynchronously off the user's critical path!
    pub fn start_background_autosave(self: &Arc<Self>, interval_ms: u64) {
        if self.autosave_running.swap(true, Ordering::AcqRel) {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            self.autosave_running.store(false, Ordering::Release);
            return;
        };

        let weak_mgr = Arc::downgrade(self);
        let save_notify = Arc::clone(&self.save_notify);
        let stop_notify = Arc::clone(&self.stop_autosave);
        let period = Duration::from_millis(interval_ms.clamp(100, 60_000));

        handle.spawn(async move {
            loop {
                tokio::select! {
                    _ = stop_notify.notified() => {
                        if let Some(mgr) = weak_mgr.upgrade() {
                            let _ = mgr.flush_dirty_best_effort().await;
                            mgr.autosave_running.store(false, Ordering::Release);
                        }
                        break;
                    }
                    _ = save_notify.notified() => {
                        // Brief 60ms coalescing debounce so rapid multi-step turns coalesce into one smooth write
                        tokio::time::sleep(Duration::from_millis(60)).await;
                    }
                    _ = tokio::time::sleep(period) => {}
                }

                let Some(mgr) = weak_mgr.upgrade() else {
                    break;
                };
                let _ = mgr.flush_dirty_best_effort().await;
            }
        });
    }

    /// Stops the background auto-saver loop and performs one final best-effort flush of all dirty state.
    pub async fn stop_and_flush_autosave(&self) -> usize {
        self.stop_autosave.notify_waiters();
        self.autosave_running.store(false, Ordering::Release);
        self.flush_dirty_best_effort().await
    }

    /// Flushes all dirty agents + pending Iceberg v3 chunks + `session_checkpoint.json` best-effort.
    /// Returns the number of dirty agent nodes saved.
    pub async fn flush_dirty_best_effort(&self) -> usize {
        let agents_snapshot: Vec<Arc<Agent>> = self
            .agents
            .read()
            .map(|m| m.values().cloned().collect())
            .unwrap_or_default();

        let mut saved_count = 0usize;
        for ag in agents_snapshot {
            saved_count += ag.save_dirty_best_effort().await;
        }

        let active = self.active();
        if saved_count > 0 || self.autosave_ticks.load(Ordering::Relaxed) == 0 {
            let ticks = self.autosave_ticks.fetch_add(1, Ordering::Relaxed) + 1;
            let cp = SessionCheckpoint {
                active_agent_uri: active.uri().canonical_string(),
                active_agent_name: active.name().to_string(),
                active_branch: active.active_memory_branch(),
                in_flight_prompt: active.in_flight_prompt(),
                updated_at_ns: monotonic_now_ns(),
                autosave_ticks: ticks,
            };
            if let Ok(cp_uri) = self.checkpoint_uri() {
                if let Ok(bytes) = serde_json::to_vec_pretty(&cp) {
                    let _ = cp_uri.write_bytes(&bytes).await;
                }
            }
            if saved_count > 0 {
                self.hub.emit(
                    active.name(),
                    ReflectionKind::SessionSaved,
                    format!(
                        "async autosave #{ticks} ({saved_count} node(s), branch={})",
                        cp.active_branch
                    ),
                    0,
                );
            }
        }
        saved_count
    }

    /// Number of completed async background auto-save checkpoints.
    pub fn autosave_ticks(&self) -> u64 {
        self.autosave_ticks.load(Ordering::Relaxed)
    }

    /// Loads `<root_uri>/session_checkpoint.json` synchronously on local/RAM storage (best-effort).
    pub fn load_checkpoint_sync(&self) -> Option<SessionCheckpoint> {
        let cp_uri = self.checkpoint_uri().ok()?;
        if let Some(lrl) = cp_uri.as_url().and_then(|u| u.as_lrl()) {
            let raw = std::fs::read(lrl.to_path().ok()?).ok()?;
            return serde_json::from_slice(&raw).ok();
        }
        if let Some(mrl) = cp_uri.as_url().and_then(|u| u.as_mrl()) {
            let shared = mrl.read_shared()?;
            return serde_json::from_slice(&shared).ok();
        }
        None
    }

    /// Best-effort startup session recovery:
    /// 1. Checks `session_checkpoint.json` for exact last active agent & memory branch (even if interrupted!).
    /// 2. Falls back to the most recently active persisted agent with turns, in-flight prompt, or Arrow audit rows.
    /// 3. Otherwise uses `preferred_model_id`'s default agent.
    ///
    /// Never fails on partial/corrupted files; returns `(agent, was_resumed)`.
    pub fn recover_last_or_default(&self, preferred_model_id: &str) -> Result<(Arc<Agent>, bool)> {
        // 1. Best-effort exact checkpoint recovery
        if let Some(cp) = self.load_checkpoint_sync() {
            let found = self
                .resolve_agent(&cp.active_agent_uri)
                .or_else(|_| self.resolve_agent(&cp.active_agent_name))
                .ok();
            if let Some(agent) = found {
                let has_meaningful_state = agent.profile().invocations > 0
                    || agent.stats().turns > 0
                    || cp.in_flight_prompt.is_some()
                    || agent
                        .memory_store()
                        .map(|m| !m.is_empty())
                        .unwrap_or(false)
                    || agent.kind() == AgentKind::Custom;
                if has_meaningful_state {
                    if cp.in_flight_prompt.is_some() && agent.in_flight_prompt().is_none() {
                        agent.set_in_flight_prompt(cp.in_flight_prompt);
                    }
                    let _ = self.seed_default_specialists(&agent);
                    if let Ok(mut guard) = self.active_uri.write() {
                        *guard = agent.uri().canonical_string();
                    }
                    self.hub.set_stats(agent.stats());
                    return Ok((agent, true));
                }
            }
        }

        // 2. Fallback scan across hydrated agents by `updated_at_ms` + audit/memory activity
        let mut candidates: Vec<(i64, Arc<Agent>)> = Vec::new();
        if let Ok(map) = self.agents.read() {
            for agent in map.values() {
                let p = agent.profile();
                let mem_has_rows = agent
                    .memory_store()
                    .map(|m| !m.is_empty())
                    .unwrap_or(false);
                let has_activity = p.invocations > 0
                    || agent.stats().turns > 0
                    || agent.in_flight_prompt().is_some()
                    || mem_has_rows;
                if has_activity {
                    candidates.push((p.updated_at_ms, Arc::clone(agent)));
                }
            }
        }
        candidates.sort_by_key(|a| std::cmp::Reverse(a.0));
        if let Some((_, latest)) = candidates.into_iter().next() {
            let _ = self.seed_default_specialists(&latest);
            if let Ok(mut guard) = self.active_uri.write() {
                *guard = latest.uri().canonical_string();
            }
            self.hub.set_stats(latest.stats());
            return Ok((latest, true));
        }

        let fallback = self
            .resolve_agent(preferred_model_id)
            .unwrap_or_else(|_| self.active());
        let _ = self.seed_default_specialists(&fallback);
        if let Ok(mut guard) = self.active_uri.write() {
            *guard = fallback.uri().canonical_string();
        }
        self.hub.set_stats(fallback.stats());
        Ok((fallback, false))
    }

    /// Returns the global default autonomy mode (`Guided` vs `Autonomous`).
    pub fn mode(&self) -> AgentMode {
        self.default_mode
            .read()
            .map(|m| *m)
            .unwrap_or(AgentMode::Guided)
    }

    /// Sets autonomy mode across the manager, active agent, and all loaded agents recursively.
    pub fn set_mode(&self, mode: AgentMode) {
        if let Ok(mut g) = self.default_mode.write() {
            *g = mode;
        }
        if let Ok(map) = self.agents.read() {
            for a in map.values() {
                a.set_mode_recursive(mode);
            }
        }
        self.hub
            .emit("manager", ReflectionKind::Critique, format!("mode={mode}"), 0);
    }

    /// Ensures every registered binary `Model` in `ModelRegistry` has a default `Agent`
    /// located at `<root_uri>/<model_id>`.
    pub fn ensure_default_model_agents(&self) -> Result<()> {
        for spec in self.registry.list() {
            let uri = self.root_uri.join(&sanitize_agent_segment(&spec.id))?;
            let key = uri.canonical_string();
            let exists = self
                .agents
                .read()
                .map(|m| m.contains_key(&key))
                .unwrap_or(false);
            if exists {
                continue;
            }
            let agent = self.build_agent_instance(uri, &spec, AgentKind::ModelDefault, None)?;
            if let Ok(mut map) = self.agents.write() {
                map.insert(key, agent);
            }
        }
        Ok(())
    }

    fn build_agent_instance(
        &self,
        uri: URI,
        spec: &ModelSpec,
        kind: AgentKind,
        custom_prompt: Option<String>,
    ) -> Result<Arc<Agent>> {
        let llm = Arc::new(Llm::new(
            Arc::clone(&self.engine),
            Arc::clone(&self.registry),
            &spec.id,
        )?);
        let prompt = custom_prompt.unwrap_or_else(|| {
            SelfImprover::load_manifest(&spec.id)
                .and_then(|m| m.project_system_prompt)
                .unwrap_or_else(|| self.default_system_prompt.clone())
        });

        let mem_uri = uri.join("memory.arrow")?;
        let mem = Arc::new(ArrowMemoryStore::open_sync(
            mem_uri,
            self.memory_config.clone(),
            Some(Arc::clone(&self.dram)),
        )?);

        let profile = AgentProfile {
            kind,
            topic: spec.display_name.clone(),
            ..Default::default()
        };

        let mut agent =
            Agent::at_uri(uri, llm as Arc<dyn BaseLlm>, prompt, self.default_max_context)
                .with_profile(profile)
                .with_generation_config(self.default_generation.clone())
                .with_memory(mem)
                .with_dram(Arc::clone(&self.dram))
                .with_moe(Arc::clone(&self.moe))
                .with_hub(Arc::clone(&self.hub))
                .with_save_notify(Arc::clone(&self.save_notify))
                .with_mode(self.mode());

        for tool in &self.default_tools {
            agent = agent.with_tool(Arc::clone(tool));
        }

        Ok(Arc::new(agent))
    }

    /// Best-effort synchronous scan of `<root_uri>` on disk:
    /// - Hydrates valid `agent.json` manifests (and nested children).
    /// - Self-heals agents whose `agent.json` was missing/corrupted if `memory.iceberg` or `memory.arrow` exists!
    fn discover_persisted_agents_sync(&self) {
        let Some(lrl) = self.root_uri.as_url().and_then(|u| u.as_lrl()) else {
            return;
        };
        let Ok(root_path) = lrl.to_path() else {
            return;
        };
        let Ok(entries) = std::fs::read_dir(&root_path) else {
            return;
        };

        for entry in entries.flatten() {
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            let manifest_path = dir.join("agent.json");
            let has_iceberg = dir.join("memory.iceberg").is_dir();
            let has_arrow = dir.join("memory.arrow").exists();

            let manifest_opt: Option<AgentManifest> = std::fs::read(&manifest_path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<AgentManifest>(&bytes).ok());

            let manifest = match manifest_opt {
                Some(m) => m,
                None if has_iceberg || has_arrow => {
                    // Self-heal from Arrow/Iceberg storage when agent.json was interrupted/missing!
                    let folder_name = dir
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("recovered-agent");
                    let kind = if self.registry.get(folder_name).is_ok() {
                        AgentKind::ModelDefault
                    } else {
                        AgentKind::Custom
                    };
                    let model_id = if self.registry.get(folder_name).is_ok() {
                        folder_name.to_string()
                    } else if self.registry.get(PROJECT_MODEL_ID).is_ok() {
                        PROJECT_MODEL_ID.to_string()
                    } else {
                        "smollm2-135m-q4".to_string()
                    };
                    AgentManifest {
                        model_id,
                        profile: AgentProfile {
                            kind,
                            ..Default::default()
                        },
                        ..Default::default()
                    }
                }
                None => continue,
            };

            let agent_uri = URI::from(Lrl::from_path(&dir));
            let on_disk = manifest_path.exists();
            if let Ok(agent) =
                self.hydrate_agent_from_manifest_sync(agent_uri, &manifest, &dir, on_disk)
            {
                let key = agent.uri().canonical_string();
                if let Ok(mut map) = self.agents.write() {
                    map.insert(key, agent);
                }
            }
        }
    }

    fn hydrate_agent_from_manifest_sync(
        &self,
        uri: URI,
        manifest: &AgentManifest,
        dir: &Path,
        manifest_on_disk: bool,
    ) -> Result<Arc<Agent>> {
        let spec = self
            .registry
            .get(&manifest.model_id)
            .or_else(|_| self.registry.get("smollm2-135m-q4"))?
            .spec()
            .clone();

        let custom_sys = if manifest.system_prompt.trim().is_empty() {
            None
        } else {
            Some(manifest.system_prompt.clone())
        };
        let agent =
            self.build_agent_instance(uri, &spec, manifest.profile.kind, custom_sys)?;
        agent.set_uuid(manifest.uuid);

        // Restore history from manifest, or self-heal directly from Arrow/Iceberg history audit table!
        let restored_history = if !manifest.history.is_empty() {
            manifest.history.clone()
        } else {
            agent.reconstruct_history_from_audit_store(Some(&manifest.active_branch))
        };

        let mut profile = manifest.profile.clone();
        if profile.invocations == 0 && !restored_history.is_empty() {
            profile.invocations = (restored_history.len() / 2).max(1) as u64;
        }

        if let Ok(mut hist) = agent.history_write_sync() {
            *hist = restored_history;
        }
        agent.apply_sync_fields(
            &profile,
            &manifest.stats,
            manifest.mode,
            manifest.in_flight_prompt.clone(),
            manifest_on_disk,
        );

        let children_dir = dir.join("agents");
        if children_dir.is_dir() {
            if let Ok(entries) = std::fs::read_dir(&children_dir) {
                for entry in entries.flatten() {
                    let cdir = entry.path();
                    let cm_path = cdir.join("agent.json");
                    if cdir.is_dir() && cm_path.exists() {
                        if let Ok(cbytes) = std::fs::read(&cm_path) {
                            if let Ok(cmanifest) =
                                serde_json::from_slice::<AgentManifest>(&cbytes)
                            {
                                let curi = URI::from(Lrl::from_path(&cdir));
                                if let Ok(child) = self.hydrate_agent_from_manifest_sync(
                                    curi, &cmanifest, &cdir, true,
                                ) {
                                    let _ = agent.create_child(child);
                                }
                            }
                        }
                    }
                }
            }
        }

        Ok(agent)
    }

    /// Resolves any agent query: time-ordered `UUIDv7`, exact/canonical `URI`, path, name
    /// (`uri.file_name()`), 1-based `#` index from `list_agents()`, or unique prefix/substring.
    pub fn resolve_agent(&self, query: &str) -> Result<Arc<Agent>> {
        let q = query.trim();
        if q.is_empty() {
            return Ok(self.active());
        }

        // Fast UUID lookup across top-level & nested agents!
        if let Some(target_uuid) = crate::uuid_ext::parse_uuid_flexible(q) {
            let ordered = self.ordered_agents();
            if let Some(found) = ordered.iter().find(|a| a.agent_uuid() == target_uuid) {
                return Ok(Arc::clone(found));
            }
            for root in &ordered {
                for child in root.children() {
                    if child.agent_uuid() == target_uuid {
                        return Ok(child);
                    }
                }
            }
        }

        if let Ok(parsed) = URI::parse(q) {
            let canon = parsed.canonical_string();
            if let Ok(map) = self.agents.read() {
                if let Some(a) = map.get(&canon) {
                    return Ok(Arc::clone(a));
                }
            }
        }

        let ordered = self.ordered_agents();

        if let Some(exact) = ordered.iter().find(|a| a.name().eq_ignore_ascii_case(q)) {
            return Ok(Arc::clone(exact));
        }

        if let Ok(idx) = q.parse::<usize>() {
            if idx >= 1 && idx <= ordered.len() {
                return Ok(Arc::clone(&ordered[idx - 1]));
            }
            return Err(Error::Agent(format!(
                "agent #{idx} out of range (1..={})",
                ordered.len()
            )));
        }

        let lower = q.to_ascii_lowercase();
        let prefixes: Vec<Arc<Agent>> = ordered
            .iter()
            .filter(|a| a.name().to_ascii_lowercase().starts_with(&lower))
            .cloned()
            .collect();
        if prefixes.len() == 1 {
            return Ok(prefixes[0].clone());
        }
        if prefixes.len() > 1 {
            let names: Vec<&str> = prefixes.iter().map(|a| a.name()).collect();
            return Err(Error::Agent(format!(
                "ambiguous agent prefix '{q}' (matches: {})",
                names.join(", ")
            )));
        }

        let substrs: Vec<Arc<Agent>> = ordered
            .iter()
            .filter(|a| a.name().to_ascii_lowercase().contains(&lower))
            .cloned()
            .collect();
        if substrs.len() == 1 {
            return Ok(substrs[0].clone());
        }

        Err(Error::Agent(format!(
            "agent '{q}' not found (run /agents to list available agents)"
        )))
    }

    /// Resolves a destination target (`name` or full generic `URI`/path) into a canonical folder `URI`.
    pub fn resolve_target_uri(&self, name_or_uri: &str) -> Result<URI> {
        let trimmed = name_or_uri.trim();
        if trimmed.is_empty() {
            let short = &uuid::Uuid::new_v4().to_string()[..8];
            return self.root_uri.join(&format!("agent-{short}"));
        }
        if trimmed.contains("://")
            || trimmed.starts_with('/')
            || trimmed.contains('\\')
            || (trimmed.len() >= 2 && trimmed.as_bytes()[1] == b':')
        {
            return URI::parse(trimmed);
        }
        self.root_uri.join(&sanitize_agent_segment(trimmed))
    }

    /// Creates & persists a brand-new isolated `Agent` at `name_or_uri`.
    pub async fn create_agent(
        &self,
        name_or_uri: &str,
        model_id: Option<&str>,
        system_prompt: Option<String>,
        kind: AgentKind,
    ) -> Result<Arc<Agent>> {
        let uri = self.resolve_target_uri(name_or_uri)?;
        let active_model = self.active().context().await.model_id;
        let target_model = model_id.unwrap_or(&active_model);
        let spec = self.registry.get(target_model)?.spec().clone();

        let agent = self.build_agent_instance(uri.clone(), &spec, kind, system_prompt)?;
        self.seed_default_specialists(&agent)?;
        agent.save_recursive().await?;

        let key = uri.canonical_string();
        if let Ok(mut map) = self.agents.write() {
            map.insert(key, Arc::clone(&agent));
        }
        self.hub.emit(
            agent.name(),
            ReflectionKind::AgentSpawned,
            format!("created {} ({}) model={}", agent.uri(), kind, spec.id),
            0,
        );
        Ok(agent)
    }

    /// Copies/forks an existing `Agent` (including its conversation history, system prompt,
    /// **prebuilt Arrow/Iceberg v3 memory & branches**, and nested inner agents) into a new `URI` folder!
    pub async fn fork_agent(
        &self,
        source_query: Option<&str>,
        dest_name_or_uri: &str,
        dest_kind: AgentKind,
    ) -> Result<Arc<Agent>> {
        let source = match source_query {
            Some(q) if !q.trim().is_empty() => self.resolve_agent(q)?,
            _ => self.active(),
        };
        let dest_uri = self.resolve_target_uri(dest_name_or_uri)?;
        if dest_uri.canonical_string() == source.uri().canonical_string() {
            return Err(Error::Agent(
                "destination agent URI must differ from source agent URI".to_string(),
            ));
        }

        let forked = self
            .clone_agent_subtree(&source, dest_uri.clone(), dest_kind)
            .await?;
        forked.save_recursive().await?;

        let key = dest_uri.canonical_string();
        if let Ok(mut map) = self.agents.write() {
            map.insert(key, Arc::clone(&forked));
        }
        self.hub.emit(
            forked.name(),
            ReflectionKind::AgentSpawned,
            format!(
                "forked from={} -> {} (kind={})",
                source.name(),
                forked.uri(),
                dest_kind
            ),
            0,
        );
        Ok(forked)
    }

    fn clone_agent_subtree<'a>(
        &'a self,
        source: &'a Arc<Agent>,
        dest_uri: URI,
        dest_kind: AgentKind,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Arc<Agent>>> + Send + 'a>> {
        Box::pin(async move {
            let mut manifest = source.to_manifest().await;
            manifest.uri = dest_uri.canonical_string();
            manifest.profile.kind = dest_kind;
            let now = Utc::now().timestamp_millis();
            manifest.profile.created_at_ms = now;
            manifest.profile.updated_at_ms = now;

            let spec = self
                .registry
                .get(&manifest.model_id)
                .or_else(|_| self.registry.get("smollm2-135m-q4"))?
                .spec()
                .clone();

            let llm = Arc::new(Llm::new(
                Arc::clone(&self.engine),
                Arc::clone(&self.registry),
                &spec.id,
            )?);

            let dst_mem_uri = dest_uri.join("memory.arrow")?;
            let mem = match source.memory_store() {
                Some(src_mem) => Arc::new(src_mem.copy_to_uri(dst_mem_uri).await?),
                None => Arc::new(ArrowMemoryStore::open_sync(
                    dst_mem_uri,
                    self.memory_config.clone(),
                    Some(Arc::clone(&self.dram)),
                )?),
            };

            let mut cloned = Agent::at_uri(
                dest_uri.clone(),
                llm as Arc<dyn BaseLlm>,
                manifest.system_prompt.clone(),
                self.default_max_context,
            )
            .with_generation_config(source.generation_config())
            .with_memory(mem)
            .with_dram(Arc::clone(&self.dram))
            .with_moe(Arc::clone(&self.moe))
            .with_hub(Arc::clone(&self.hub))
            .with_save_notify(Arc::clone(&self.save_notify));

            for tool in &self.default_tools {
                cloned = cloned.with_tool(Arc::clone(tool));
            }
            cloned.apply_manifest(&manifest).await;
            let cloned = Arc::new(cloned);

            let children_root = dest_uri.join("agents")?;
            for child in source.children() {
                let child_dest = children_root.join(child.name())?;
                let child_clone = self
                    .clone_agent_subtree(&child, child_dest, AgentKind::Specialist)
                    .await?;
                let _ = cloned.create_child(child_clone);
            }

            Ok(cloned)
        })
    }

    /// Creates and attaches a nested inner specialist `Agent` inside `parent` (CRUD: Create).
    #[allow(clippy::too_many_arguments)]
    pub async fn create_nested_child(
        &self,
        parent: &Arc<Agent>,
        child_name: &str,
        topic: impl Into<String>,
        domain: ContextCategory,
        model_id: Option<&str>,
        keywords: Vec<String>,
        compact_directive: impl Into<String>,
    ) -> Result<Arc<Agent>> {
        let slug = sanitize_agent_segment(child_name);
        let child_uri = parent.children_root_uri()?.join(&slug)?;
        let parent_model = parent.context().await.model_id;
        let resolved_model = model_id
            .filter(|m| self.registry.get(m).is_ok())
            .unwrap_or(&parent_model);
        let spec = self.registry.get(resolved_model)?.spec().clone();

        let directive = compact_directive.into();
        let sys_prompt = format!(
            "{} {directive}",
            crate::agent::YggdrylProjectProfile::system_prompt()
        );
        let child = self.build_agent_instance(
            child_uri,
            &spec,
            AgentKind::Specialist,
            Some(sys_prompt),
        )?;
        child.set_generation_config(GenerationConfig::deterministic(96));
        child.update_profile(|p| {
            p.kind = AgentKind::Specialist;
            p.topic = topic.into();
            p.domain = domain;
            p.keywords = keywords.into_iter().map(|k| k.to_ascii_lowercase()).collect();
            p.compact_directive = directive;
        });

        parent.create_child(Arc::clone(&child))?;
        let _ = child.save_recursive().await;
        Ok(child)
    }

    /// Seeds the default recursive nested specialist tree inside `parent` if it has no children yet.
    pub fn seed_default_specialists(&self, parent: &Arc<Agent>) -> Result<()> {
        if !parent.children().is_empty() {
            return Ok(());
        }
        let local_model = if self.registry.get(PROJECT_MODEL_ID).is_ok() {
            PROJECT_MODEL_ID
        } else {
            "smollm2-135m-q4"
        };
        let aws_ready = std::env::var("AWS_ACCESS_KEY_ID").is_ok();
        let cloud_or_local = if aws_ready && self.registry.get("aws-claude-haiku").is_ok() {
            "aws-claude-haiku"
        } else {
            local_model
        };

        let make_child = |parent_uri: &URI,
                          name: &str,
                          topic: &str,
                          domain: ContextCategory,
                          model_id: &str,
                          kws: &[&str],
                          directive: &str|
         -> Result<Arc<Agent>> {
            let curi = parent_uri.join("agents")?.join(name)?;
            let spec = self
                .registry
                .get(model_id)
                .or_else(|_| self.registry.get(local_model))
                .or_else(|_| self.registry.get("smollm2-135m-q4"))?
                .spec()
                .clone();
            let sys = format!(
                "{} {directive}",
                crate::agent::YggdrylProjectProfile::system_prompt()
            );
            let child =
                self.build_agent_instance(curi, &spec, AgentKind::Specialist, Some(sys))?;
            child.set_generation_config(GenerationConfig::deterministic(96));
            child.update_profile(|p| {
                p.kind = AgentKind::Specialist;
                p.topic = topic.to_string();
                p.domain = domain;
                p.keywords = kws.iter().map(|s| s.to_string()).collect();
                p.compact_directive = directive.to_string();
            });
            // Mark clean after seeding so clean untouched specialists don't trigger disk churn
            let p_snap = child.profile();
            let st_snap = child.stats();
            let m_snap = child.mode();
            child.apply_sync_fields(&p_snap, &st_snap, m_snap, None, false);
            Ok(child)
        };

        let p_uri = parent.uri();

        // 1. coding -> {rust_uri, ml_gguf}
        let coding = make_child(
            p_uri,
            "coding",
            "Software Engineering & Rust",
            ContextCategory::Coding,
            local_model,
            &[
                "rust", "code", "fn ", "trait", "impl", "cargo", "compile", "bug", "refactor",
                "test", "api",
            ],
            "Minimal idiomatic code, exact file paths & symbols, zero boilerplate.",
        )?;
        let rust_uri = make_child(
            coding.uri(),
            "rust_uri",
            "Yggdryl URI / URL / URN / ARN & Iceberg IO",
            ContextCategory::Coding,
            local_model,
            &[
                "uri", "url", "urn", "arn", "lrl", "mrl", "arl", "iceberg", "scheme", "hash",
                "merge", "join", "baseuri",
            ],
            "Reuse BaseURI/URI/URL/URN, Lrl/Mrl/Arl/IcebergUri, and ops::normalize_slash_path.",
        )?;
        let ml_gguf = make_child(
            coding.uri(),
            "ml_gguf",
            "GGUF Quantization, Candle & Arrow/Iceberg IPC",
            ContextCategory::Coding,
            local_model,
            &[
                "gguf", "candle", "quant", "q4", "q3k", "q2k", "tensor", "arrow", "ipc",
                "variant", "shrink", "finetune",
            ],
            "Preserve sensitive norms/embeddings, gate cosine fidelity, write runnable GGUF.",
        )?;
        coding.create_child(rust_uri)?;
        coding.create_child(ml_gguf)?;
        parent.create_child(coding)?;

        // 2. reasoning -> {multi_agent}
        let reasoning = make_child(
            p_uri,
            "reasoning",
            "Architecture, Planning & Analysis",
            ContextCategory::Reasoning,
            local_model,
            &[
                "design",
                "architecture",
                "compare",
                "tradeoff",
                "plan",
                "why",
                "analyze",
                "debug",
                "strategy",
            ],
            "Structured bullet reasoning, clear tradeoffs, actionable decision.",
        )?;
        let multi_agent = make_child(
            reasoning.uri(),
            "multi_agent",
            "Multi-Agent & A2A Orchestration",
            ContextCategory::Reasoning,
            local_model,
            &[
                "spawn",
                "replicate",
                "delegate",
                "a2a",
                "orchestr",
                "autonomous",
                "critic",
                "reflection",
                "fork",
                "branch",
            ],
            "Use compact @A2A wire messages, isolate per-agent URIs & branches, escalate only criticals.",
        )?;
        reasoning.create_child(multi_agent)?;
        parent.create_child(reasoning)?;

        // 3. math
        let math = make_child(
            p_uri,
            "math",
            "Mathematics & Quantitative",
            ContextCategory::Math,
            local_model,
            &[
                "math",
                "calculate",
                "sum",
                "cosine",
                "rmse",
                "matrix",
                "vector",
                "probability",
                "price",
                "cost",
                "token",
            ],
            "Exact formulas, verified numbers, zero fluff.",
        )?;
        parent.create_child(math)?;

        // 4. sysops -> {aws_cloud}
        let sysops = make_child(
            p_uri,
            "sysops",
            "Systems, Storage, Iceberg & Cloud",
            ContextCategory::SystemOps,
            local_model,
            &[
                "shell", "cli", "cache", "dram", "mmap", "disk", "ram", "gpu", "cpu", "gc", "aws",
                "s3", "bedrock", "sigv4", "snapshot",
            ],
            "Exact commands, resource-aware, cross-platform Windows/Linux/macOS.",
        )?;
        let aws_cloud = make_child(
            sysops.uri(),
            "aws_cloud",
            "AWS Cloud & SigV4",
            ContextCategory::SystemOps,
            cloud_or_local,
            &["aws", "s3", "s3a", "bedrock", "sagemaker", "sigv4", "iam"],
            "Use AwsSigV4::sign_uri, Arl/Arn, and AwsSource/AwsEngine.",
        )?;
        sysops.create_child(aws_cloud)?;
        parent.create_child(sysops)?;

        // 5. knowledge
        let knowledge = make_child(
            p_uri,
            "knowledge",
            "Knowledge & Direct QA",
            ContextCategory::Knowledge,
            local_model,
            &["what is", "who is", "capital", "explain", "define", "summary"],
            "Direct factual answer in minimal sentences.",
        )?;
        parent.create_child(knowledge)?;

        // 6. self_improve
        let self_improve = make_child(
            p_uri,
            "self_improve",
            "Self-Improvement & Memory Consolidation",
            ContextCategory::SelfImprovement,
            local_model,
            &[
                "improve",
                "refine",
                "benchmark",
                "consolidate",
                "memory",
                "compact",
                "self",
                "critic",
                "correction",
                "training",
            ],
            "Measure before/after metrics, shrink safely, preserve fidelity.",
        )?;
        parent.create_child(self_improve)?;

        // Reset parent dirty flag from initial seeding if not yet active-dirty
        let pp = parent.profile();
        let pst = parent.stats();
        let pm = parent.mode();
        let pinf = parent.in_flight_prompt();
        parent.apply_sync_fields(&pp, &pst, pm, pinf, false);

        Ok(())
    }

    /// Deletes a custom or template agent and removes its storage folder via generic `URI::delete`.
    pub async fn delete_agent(&self, query: &str) -> Result<URI> {
        let target = self.resolve_agent(query)?;
        let active_canon = self.active().uri().canonical_string();
        let target_canon = target.uri().canonical_string();
        if target_canon == active_canon {
            return Err(Error::Agent(
                "cannot delete the currently active agent — switch to another agent first"
                    .to_string(),
            ));
        }
        if target.kind() == AgentKind::ModelDefault {
            return Err(Error::Agent(format!(
                "cannot delete default model agent '{}' (you can /clear its history instead)",
                target.name()
            )));
        }

        if let Ok(mut map) = self.agents.write() {
            map.remove(&target_canon);
        }
        let _ = target.delete_storage().await?;
        Ok(target.uri().clone())
    }

    /// Garbage-collects dead empty (>5m old, 0 turns) and idle-expired custom agents,
    /// protecting all `ModelDefault`, `Template`, and the active agent.
    pub async fn gc_agents(
        &self,
        idle_ttl_secs: u64,
        max_custom_agents: usize,
    ) -> Result<AgentGcReport> {
        let mut rep = AgentGcReport::default();
        let active_canon = self.active().uri().canonical_string();
        let now_ms = Utc::now().timestamp_millis();
        let ttl_ms = (idle_ttl_secs as i64).saturating_mul(1000);
        let dead_empty_grace_ms = 5 * 60 * 1000i64;

        let mut custom_survivors: Vec<(i64, String, Arc<Agent>)> = Vec::new();
        let mut to_delete: Vec<(String, Arc<Agent>, u8)> = Vec::new();

        let snapshot: Vec<(String, Arc<Agent>)> = self
            .agents
            .read()
            .map(|m| m.iter().map(|(k, v)| (k.clone(), Arc::clone(v))).collect())
            .unwrap_or_default();

        for (key, agent) in snapshot {
            if key == active_canon || agent.kind() != AgentKind::Custom {
                continue;
            }
            let p = agent.profile();
            let age_ms = now_ms.saturating_sub(p.updated_at_ms);
            let hist_len = agent.history().await.len();
            let mem_empty = agent
                .memory_store()
                .map(|m| m.is_empty())
                .unwrap_or(true);

            if hist_len == 0 && mem_empty && age_ms > dead_empty_grace_ms {
                to_delete.push((key, agent, 0));
            } else if ttl_ms > 0 && age_ms > ttl_ms {
                to_delete.push((key, agent, 1));
            } else {
                custom_survivors.push((p.updated_at_ms, key, agent));
            }
        }

        custom_survivors.sort_by_key(|a| std::cmp::Reverse(a.0));
        if max_custom_agents > 0 && custom_survivors.len() > max_custom_agents {
            for (_, key, agent) in custom_survivors.drain(max_custom_agents..) {
                to_delete.push((key, agent, 2));
            }
        }

        for (key, agent, reason) in to_delete {
            if let Ok(mut map) = self.agents.write() {
                map.remove(&key);
            }
            let _ = agent.delete_storage().await;
            match reason {
                0 => rep.dead_empty_removed += 1,
                1 => rep.expired_removed += 1,
                _ => rep.capped_removed += 1,
            }
        }

        rep.remaining_agents = self.agents.read().map(|m| m.len()).unwrap_or(0);
        Ok(rep)
    }

    /// Returns all agents sorted ergonomically.
    pub fn ordered_agents(&self) -> Vec<Arc<Agent>> {
        let active_key = self
            .active_uri
            .read()
            .map(|g| g.clone())
            .unwrap_or_default();
        let mut list: Vec<Arc<Agent>> = self
            .agents
            .read()
            .map(|m| m.values().cloned().collect())
            .unwrap_or_default();

        list.sort_by(|a, b| {
            let rank = |ag: &Arc<Agent>| -> (u8, i64, String) {
                let is_active = ag.uri().canonical_string() == active_key;
                let p = ag.profile();
                let group = if is_active {
                    0
                } else if p.kind == AgentKind::Custom || p.kind == AgentKind::Template {
                    1
                } else if ag.name().starts_with("yggdryl-local") {
                    2
                } else if ag.name().starts_with("aws-") {
                    4
                } else {
                    3
                };
                (group, -p.updated_at_ms, ag.name().to_string())
            };
            rank(a).cmp(&rank(b))
        });
        list
    }

    /// Lists rich summaries for `/agents`.
    pub async fn list_agents(&self) -> Vec<AgentSummary> {
        let active_key = self
            .active_uri
            .read()
            .map(|g| g.clone())
            .unwrap_or_default();
        let ordered = self.ordered_agents();
        let mut out = Vec::with_capacity(ordered.len());
        for ag in ordered {
            let ctx = ag.context().await;
            let st = ag.stats();
            let p = ag.profile();
            let mem_records = ag
                .memory_store()
                .map(|m| m.stats().total_records)
                .unwrap_or(0);
            let is_remote_cloud = self
                .registry
                .get(&ctx.model_id)
                .map(|m| m.spec().location.is_remote_endpoint())
                .unwrap_or(false);
            let is_project_tuned = ctx.model_id.starts_with("yggdryl-local")
                || SelfImprover::load_manifest(&ctx.model_id)
                    .and_then(|m| m.project_system_prompt)
                    .is_some();

            out.push(AgentSummary {
                uuid: ctx.uuid,
                uri: ctx.uri.canonical_string(),
                name: ctx.name,
                kind: ctx.kind,
                model_id: ctx.model_id,
                active_branch: ag.active_memory_branch(),
                is_active: ctx.uri.canonical_string() == active_key,
                is_project_tuned,
                is_remote_cloud,
                message_count: ctx.message_count,
                memory_records: mem_records,
                child_count: ctx.child_count,
                total_tokens: st.total_tokens(),
                saved_vs_haiku_usd: st.saved_vs_haiku_usd(),
                updated_at_ms: p.updated_at_ms,
            });
        }
        out
    }

    /// Routes `task` recursively through `from_agent`'s nested inner agents, encodes/decodes
    /// compact `@A2A` wire messages with active Iceberg branch & microsecond timestamp lineage,
    /// records audit events in Arrow memory, executes the target specialist inner agent,
    /// checks quality with `SelfCritic`, updates telemetry, and streams reflections centrally.
    pub async fn delegate_a2a(
        &self,
        from_agent: &Arc<Agent>,
        task: &str,
    ) -> Result<DelegationResult> {
        let _ = self.seed_default_specialists(from_agent);
        let route = from_agent.route_recursive(task);
        let target = Arc::clone(&route.target);
        let active_branch = from_agent.active_memory_branch();
        let active_snap = from_agent
            .memory_store()
            .and_then(|m| m.iceberg_table().metadata().ref_snapshot_id(&active_branch));

        self.hub.emit(
            from_agent.name(),
            ReflectionKind::FractalRouted,
            format!(
                "path={} target={} conf={:.2} branch={active_branch}",
                route.path_names.join(">"),
                target.name(),
                route.confidence
            ),
            0,
        );

        let seq = self.msg_seq.fetch_add(1, Ordering::Relaxed);
        let msg_id = format!("m{seq}");
        let req_msg = A2AMessage::delegate(
            &msg_id,
            from_agent.name(),
            target.name(),
            route.domain.as_str(),
            96,
            task,
        )
        .with_branch_lineage(&active_branch, active_snap);

        let req_wire = req_msg.encode();
        let req_saved = req_msg.estimated_tokens_saved();
        self.hub.emit(
            from_agent.name(),
            ReflectionKind::A2ATransfer,
            &req_wire,
            req_saved,
        );

        let resp = target.respond(&req_msg.payload).await?;
        let check = SelfCritic::check_result(&req_msg.payload, &resp.content);
        target.record_outcome(
            resp.latency_ms,
            resp.usage.completion_tokens,
            check.quality_score,
        );

        let reply_msg = A2AMessage::reply_ok(
            &msg_id,
            target.name(),
            from_agent.name(),
            route.domain.as_str(),
            check.quality_score,
            &resp.content,
        )
        .with_branch_lineage(&active_branch, active_snap);

        let reply_wire = reply_msg.encode();
        let reply_saved = reply_msg.estimated_tokens_saved();
        self.hub.emit(
            target.name(),
            ReflectionKind::A2ATransfer,
            &reply_wire,
            reply_saved,
        );

        if let Some(mem) = from_agent.memory_store() {
            let wire_side = format!("{req_wire}\n{reply_wire}").into_bytes();
            let _ = mem.record_audit_fast(
                MemoryRecordKind::A2AWire,
                &format!("@A2A {} -> {}: {}", from_agent.name(), target.name(), resp.content),
                Some(route.domain),
                &from_agent.uri().canonical_string(),
                &resp.model_id,
                &msg_id,
                check.quality_score,
                resp.latency_ms,
                resp.usage.prompt_tokens,
                resp.usage.completion_tokens,
                Some(&req_msg.payload),
                Some(&resp.content),
                Some(("application/x-yggdryl-a2a", wire_side)),
                VariantValue::object()
                    .with("worker", target.name())
                    .with("route", route.path_names.join(">"))
                    .with("tokens_saved", req_saved + reply_saved),
            );
        }

        Ok(DelegationResult {
            worker_uri: target.uri().canonical_string(),
            worker_name: target.name().to_string(),
            route_path: route.path_names,
            model_id: resp.model_id,
            request_wire: req_wire,
            response_wire: reply_wire,
            a2a_tokens_saved: req_saved + reply_saved,
            content: resp.content,
            quality_score: check.quality_score,
            latency_ms: resp.latency_ms,
        })
    }

    /// Self-replicates an existing agent into `<name>-r<N>` (preserving its prebuilt memory,
    /// Iceberg branches & inner tree) and broadcasts an `@A2A|1|REP|...` event to `ReflectionHub`.
    pub async fn self_replicate(&self, source_query: Option<&str>) -> Result<Arc<Agent>> {
        let source = match source_query {
            Some(q) if !q.trim().is_empty() => self.resolve_agent(q)?,
            _ => self.active(),
        };
        let mut idx = 1u32;
        let dest_name = loop {
            let candidate = format!("{}-r{idx}", source.name());
            if self.resolve_agent(&candidate).is_err() {
                break candidate;
            }
            idx += 1;
        };

        let replica = self
            .fork_agent(Some(source.name()), &dest_name, AgentKind::Custom)
            .await?;

        let ctx = replica.context().await;
        let wire = A2AMessage {
            id: format!("rep{}", self.msg_seq.fetch_add(1, Ordering::Relaxed)),
            op: A2AOp::Rep,
            from: source.name().to_string(),
            to: replica.name().to_string(),
            domain: ctx.domain.as_str().to_string(),
            confidence: 1.0,
            max_tokens: 0,
            branch: replica.active_memory_branch(),
            timestamp_ns: monotonic_now_ns(),
            snapshot_id: None,
            payload: format!("uri={} model={}", replica.uri(), ctx.model_id),
        };
        self.hub.emit(
            replica.name(),
            ReflectionKind::A2ATransfer,
            wire.encode(),
            wire.estimated_tokens_saved(),
        );
        Ok(replica)
    }

    /// Consolidates `agent`'s Arrow/Iceberg memory & pre-prepared training / `CORRECTION:` records
    /// into a freshly rewritten & shrunk runnable GGUF `Model` via `SelfImprover`, ensures its
    /// default `Agent` exists, promotes the model recursively across `agent` and its nested inner
    /// agents, optimizes categorizations, and compacts/cleans old snapshots.
    pub async fn consolidate_to_model(
        &self,
        agent: &Arc<Agent>,
        base_model_id: &str,
        config: &RefinementConfig,
    ) -> Result<ConsolidationReport> {
        let mem = agent.memory_store().ok_or_else(|| {
            Error::Agent(format!(
                "agent '{}' has no Arrow IPC memory attached",
                agent.name()
            ))
        })?;
        let mem_before = mem.stats();
        let corrections = mem
            .recall("CORRECTION:", None, 32)
            .into_iter()
            .filter(|r| r.content.starts_with("CORRECTION:") || r.record_kind == MemoryRecordKind::Correction)
            .count();

        let base_model = self.registry.get(base_model_id)?;
        let artifact = self.source.resolve_any(base_model.spec(), None).await?;
        let refinement = self
            .improver
            .build_project_local_model_with_memory(&artifact, config, Some(&mem), Some(&self.moe))
            .await?;

        let _ = self.ensure_default_model_agents();
        agent
            .promote_model_recursive(&refinement.refined_model_id)
            .await;
        let _ = agent.optimize_hierarchy();

        let compact_rep = mem.compact_async().await?;
        let _ = mem.expire_snapshots(4, None).await;
        let _ = agent.save_recursive().await;

        self.hub.emit(
            agent.name(),
            ReflectionKind::Consolidated,
            format!(
                "consolidated mem({}->{}) + {} corrections into '{}' ({:.2}x GGUF shrink)",
                mem_before.total_records,
                compact_rep.records_after,
                corrections,
                refinement.refined_model_id,
                refinement.gguf_shrink_ratio
            ),
            0,
        );

        Ok(ConsolidationReport {
            refinement,
            records_before: mem_before.total_records,
            records_after: compact_rep.records_after,
            memory_bytes_after: compact_rep.arrow_bytes_written,
            corrections_absorbed: corrections,
        })
    }

    /// Returns a reference to the underlying hardware probe.
    pub fn probe(&self) -> &Arc<dyn BaseHardwareProbe> {
        &self.probe
    }
}

impl Drop for AgentManager {
    fn drop(&mut self) {
        self.stop_autosave.notify_waiters();
    }
}
