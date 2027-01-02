//! Unified URI-addressed recursive `Agent` middleware implementing `BaseAgent`.
//!
//! Every `Agent` (default model agent, persisted user session/workspace, template, or
//! nested inner specialist) is uniquely identified by its generic `URI` pointing directly
//! to its storage folder (e.g. `file:///.../.cache/yggdryl/agents/<name>` or `mem://agents/<name>`):
//! - Name is derived directly via `uri.file_name()`.
//! - Manifest lives at `uri.join("agent.json")`.
//! - Isolated Arrow IPC / Iceberg v3 memory lives at `uri.join("memory.arrow")` + `memory.iceberg/`
//!   with hourly partitions, named branches, history audit records, and pre-prepared training fields.
//! - Realtime turns write to RAM/MemTable in microseconds and signal async background saves for
//!   zero-stall interactive responsiveness and best-effort crash resumability.
//! - Nested inner agents live recursively at `uri.join("agents/<child>")` with full
//!   Create / Read / Update / Delete (CRUD), recursive routing, and hierarchy optimization.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Instant;

use async_trait::async_trait;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::agent::{
    AgentAction, AgentContext, AgentKind, AgentMode, AgentResponse, AgentState, BaseAgent,
    BaseTool, MoeRouter, PromptOptimizer, ReflectionHub, ReflectionKind, SelfCritic, ToolCall,
    ToolResult,
};
use crate::engine::{ExecutionTarget, StreamCallback};
use crate::error::{Error, Result};
use crate::iceberg::{MAIN_BRANCH, normalize_branch_name};
use crate::llm::{
    BaseLlm, ChatMessage, GenerationConfig, GenerationRequest, Role, SessionStats, TokenUsage,
};
use crate::hardware::{BasePlacementPlanner, DeviceTopology, TieredPlacementPlanner};
use crate::memory::{
    ArrowMemoryStore, ContextCategory, DramPool, MemoryRecordKind, VariantValue, classify_context,
};
use crate::uri::{BaseURI, Mrl, URI};

/// Specialization metadata & live EMA routing telemetry attached to every `Agent`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentProfile {
    pub kind: AgentKind,
    pub topic: String,
    pub domain: ContextCategory,
    pub keywords: Vec<String>,
    pub compact_directive: String,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub invocations: u64,
    pub ema_quality: f32,
    pub ema_latency_ms: f64,
    pub ema_tokens: f32,
}

impl Default for AgentProfile {
    fn default() -> Self {
        let now = Utc::now().timestamp_millis();
        Self {
            kind: AgentKind::Custom,
            topic: "Generalist Coordinator".to_string(),
            domain: ContextCategory::Conversation,
            keywords: Vec::new(),
            compact_directive: "Concise, accurate, verify before answering.".to_string(),
            created_at_ms: now,
            updated_at_ms: now,
            invocations: 0,
            ema_quality: 0.85,
            ema_latency_ms: 0.0,
            ema_tokens: 0.0,
        }
    }
}

fn default_main_branch() -> String {
    MAIN_BRANCH.to_string()
}

/// Serializable persistent manifest written to `<agent_uri>/agent.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentManifest {
    /// Time-ordered RFC 9562 UUIDv7 unique identifier for this agent.
    #[serde(default = "crate::uuid_ext::uuid_v7_now")]
    pub uuid: Uuid,
    pub uri: String,
    pub model_id: String,
    pub system_prompt: String,
    pub mode: AgentMode,
    /// Active Iceberg memory branch checked out by this agent (`"main"` by default).
    #[serde(default = "default_main_branch")]
    pub active_branch: String,
    /// Best-effort in-flight user prompt recorded if the session was interrupted mid-generation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_flight_prompt: Option<String>,
    pub profile: AgentProfile,
    pub history: Vec<ChatMessage>,
    pub stats: SessionStats,
    /// Relative folder names of nested inner child agents (`<uri>/agents/<name>`).
    pub children: Vec<String>,
}

impl Default for AgentManifest {
    fn default() -> Self {
        Self {
            uuid: crate::uuid_ext::uuid_v7_now(),
            uri: String::new(),
            model_id: "smollm2-135m-q4".to_string(),
            system_prompt: String::new(),
            mode: AgentMode::Guided,
            active_branch: MAIN_BRANCH.to_string(),
            in_flight_prompt: None,
            profile: AgentProfile::default(),
            history: Vec::new(),
            stats: SessionStats::default(),
            children: Vec::new(),
        }
    }
}

/// Patch payload for updating a nested inner child agent (`Agent::update_child`).
#[derive(Debug, Clone, Default)]
pub struct AgentChildUpdate {
    pub model_id: Option<String>,
    pub topic: Option<String>,
    pub domain: Option<ContextCategory>,
    pub keywords: Option<Vec<String>>,
    pub compact_directive: Option<String>,
    pub system_prompt: Option<String>,
}

/// Lightweight snapshot of a nested child agent returned after CRUD operations.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentChildSummary {
    #[serde(default = "crate::uuid_ext::uuid_v7_now")]
    pub uuid: Uuid,
    pub uri: String,
    pub name: String,
    pub topic: String,
    pub domain: ContextCategory,
    pub model_id: String,
    pub invocations: u64,
    pub ema_quality: f32,
    pub child_count: usize,
}

/// Result of recursively descending an `Agent`'s nested inner-agent hierarchy for a prompt.
#[derive(Debug, Clone)]
pub struct AgentRoute {
    /// Breadcrumb trail of agent names from parent to selected nested agent.
    pub path_names: Vec<String>,
    /// Breadcrumb trail of agent URIs.
    pub path_uris: Vec<URI>,
    /// Selected target `Agent` (either `self` or a specialized nested descendant).
    pub target: Arc<Agent>,
    /// Domain of the selected agent.
    pub domain: ContextCategory,
    /// Routing confidence (`0.45..=0.99`).
    pub confidence: f32,
    /// Depth reached (`0` = root, `1+` = nested specialist).
    pub depth: usize,
}

/// Summary returned by `Agent::optimize_hierarchy()`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HierarchyOptimizationReport {
    pub total_agents: usize,
    pub max_depth: usize,
    pub keywords_deduplicated: usize,
    pub directives_compacted: usize,
    pub degraded_pruned: usize,
}

/// Unified generic `Agent` middleware coupling:
/// - Time-ordered RFC 9562 UUIDv7 unique identifier (`uuid`),
/// - Unique `URI` pointing directly to its folder (`uri.file_name()` = agent name),
/// - Backing binary `Model` (via `BaseLlm`),
/// - Isolated Arrow IPC / Iceberg v3 `ArrowMemoryStore` (hourly partitions, branches, audit & training),
/// - Conversation history, per-agent `SessionStats`, `SelfCritic`, `PromptOptimizer`, `AgentMode`,
/// - Dirty generation tracking & non-blocking async save notifications for instant user turns,
/// - Autonomous tools (`BaseTool`),
/// - Recursive nested inner `Agent`s with CRUD, routing, and categorization optimization.
pub struct Agent {
    uuid: RwLock<Uuid>,
    uri: URI,
    name: String,
    llm: Arc<dyn BaseLlm>,
    tools: HashMap<String, Arc<dyn BaseTool>>,
    memory: Option<Arc<ArrowMemoryStore>>,
    dram: Option<Arc<DramPool>>,
    moe: Option<Arc<MoeRouter>>,
    hub: Option<Arc<ReflectionHub>>,
    save_notify: Option<Arc<tokio::sync::Notify>>,
    profile: RwLock<AgentProfile>,
    stats: RwLock<SessionStats>,
    mode: RwLock<AgentMode>,
    in_flight_prompt: RwLock<Option<String>>,
    generation_config: RwLock<GenerationConfig>,
    system_prompt: tokio::sync::RwLock<String>,
    history: tokio::sync::RwLock<Vec<ChatMessage>>,
    children: RwLock<BTreeMap<String, Arc<Agent>>>,
    state: RwLock<AgentState>,
    dirty_seq: AtomicU64,
    saved_seq: AtomicU64,
    manifest_exists_on_disk: AtomicBool,
    max_context_tokens: AtomicUsize,
    max_tool_steps: usize,
}

impl fmt::Debug for Agent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Agent")
            .field("uuid", &self.agent_uuid().to_string())
            .field("uri", &self.uri.to_string())
            .field("name", &self.name)
            .field("model_id", &self.llm.active_model().id)
            .finish()
    }
}

impl Agent {
    /// Creates an ephemeral in-memory `Agent` backed by `llm` at `mem://agents/<name>`.
    pub fn new(
        name: impl Into<String>,
        llm: Arc<dyn BaseLlm>,
        system_prompt: impl Into<String>,
        max_context_tokens: usize,
    ) -> Self {
        let raw_name = name.into();
        let slug = sanitize_agent_segment(&raw_name);
        let mrl = Mrl::new("agents", &slug)
            .unwrap_or_else(|_| Mrl::new("agents", "agent").expect("valid default mrl"));
        let uri = URI::from(mrl);
        Self::at_uri(uri, llm, system_prompt, max_context_tokens)
    }

    /// Creates an `Agent` anchored at any generic `URI` pointing to its folder
    /// (e.g. `file:///.../.cache/yggdryl/agents/my-work` or `mem://agents/worker`).
    /// Its name is derived directly via `uri.file_name()`.
    pub fn at_uri(
        uri: URI,
        llm: Arc<dyn BaseLlm>,
        system_prompt: impl Into<String>,
        max_context_tokens: usize,
    ) -> Self {
        let name = uri
            .file_name()
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| format!("agent-{}", uri.hash_short()));
        Self {
            uuid: RwLock::new(crate::uuid_ext::uuid_v7_now()),
            uri,
            name,
            llm,
            tools: HashMap::new(),
            memory: None,
            dram: None,
            moe: None,
            hub: None,
            save_notify: None,
            profile: RwLock::new(AgentProfile::default()),
            stats: RwLock::new(SessionStats::default()),
            mode: RwLock::new(AgentMode::Guided),
            in_flight_prompt: RwLock::new(None),
            generation_config: RwLock::new(GenerationConfig::default()),
            system_prompt: tokio::sync::RwLock::new(system_prompt.into()),
            history: tokio::sync::RwLock::new(Vec::new()),
            children: RwLock::new(BTreeMap::new()),
            state: RwLock::new(AgentState::Idle),
            dirty_seq: AtomicU64::new(0),
            saved_seq: AtomicU64::new(0),
            manifest_exists_on_disk: AtomicBool::new(false),
            max_context_tokens: AtomicUsize::new(max_context_tokens.max(128)),
            max_tool_steps: 3,
        }
    }

    /// Returns this agent's time-ordered RFC 9562 UUIDv7 unique identifier.
    pub fn agent_uuid(&self) -> Uuid {
        self.uuid
            .read()
            .map(|u| *u)
            .unwrap_or_else(|_| crate::uuid_ext::uuid_v7_now())
    }

    /// Sets this agent's UUID (used when hydrating a persisted `AgentManifest`).
    pub fn set_uuid(&self, uuid: Uuid) {
        if let Ok(mut guard) = self.uuid.write() {
            *guard = uuid;
        }
    }

    /// Returns the generic `URI` where this agent's manifest (`agent.json`) resides.
    pub fn manifest_uri(&self) -> Result<URI> {
        self.uri.join("agent.json")
    }

    /// Returns the generic `URI` where this agent's isolated Arrow IPC / Iceberg memory resides.
    pub fn memory_uri(&self) -> Result<URI> {
        self.uri.join("memory.arrow")
    }

    /// Returns the generic `URI` root where nested inner agents reside (`<uri>/agents`).
    pub fn children_root_uri(&self) -> Result<URI> {
        self.uri.join("agents")
    }

    /// Registers a `BaseTool` that the agent may invoke autonomously.
    pub fn with_tool(mut self, tool: Arc<dyn BaseTool>) -> Self {
        self.tools.insert(tool.name().to_string(), tool);
        self
    }

    /// Attaches a persistent Apache Arrow IPC / Iceberg v3 `ArrowMemoryStore`.
    pub fn with_memory(mut self, memory: Arc<ArrowMemoryStore>) -> Self {
        self.memory = Some(memory);
        self
    }

    /// Attaches a scalable auto-spilling `DramPool`.
    pub fn with_dram(mut self, dram: Arc<DramPool>) -> Self {
        self.dram = Some(dram);
        self
    }

    /// Attaches a Mixture-of-Experts `MoeRouter`.
    pub fn with_moe(mut self, moe: Arc<MoeRouter>) -> Self {
        self.moe = Some(moe);
        self
    }

    /// Attaches the centralized streaming `ReflectionHub`.
    pub fn with_hub(mut self, hub: Arc<ReflectionHub>) -> Self {
        self.hub = Some(hub);
        self
    }

    /// Attaches an async background auto-save `Notify` handle so realtime turns trigger non-blocking saves.
    pub fn with_save_notify(mut self, notify: Arc<tokio::sync::Notify>) -> Self {
        self.save_notify = Some(notify);
        self
    }

    /// Sets the agent's `AgentProfile` (kind, topic, domain, keywords, compact directive).
    pub fn with_profile(self, profile: AgentProfile) -> Self {
        if let Ok(mut guard) = self.profile.write() {
            *guard = profile;
        }
        self
    }

    /// Returns a cloned snapshot of this agent's `AgentProfile`.
    pub fn profile(&self) -> AgentProfile {
        self.profile
            .read()
            .map(|p| p.clone())
            .unwrap_or_default()
    }

    /// Updates this agent's `AgentProfile` in place, refreshes `updated_at_ms`, and marks dirty.
    pub fn update_profile<F>(&self, f: F)
    where
        F: FnOnce(&mut AgentProfile),
    {
        if let Ok(mut p) = self.profile.write() {
            f(&mut p);
            p.updated_at_ms = Utc::now().timestamp_millis();
        }
        self.mark_dirty();
    }

    /// Sets the initial autonomy mode (`Guided` or `Autonomous`).
    pub fn with_mode(self, mode: AgentMode) -> Self {
        if let Ok(mut guard) = self.mode.write() {
            *guard = mode;
        }
        self
    }

    /// Updates the autonomy mode on this agent and recursively across all nested inner agents.
    pub fn set_mode_recursive(&self, mode: AgentMode) {
        if let Ok(mut guard) = self.mode.write() {
            *guard = mode;
        }
        self.mark_dirty();
        for child in self.children() {
            child.set_mode_recursive(mode);
        }
    }

    /// Returns the agent's active autonomy mode.
    pub fn mode(&self) -> AgentMode {
        self.mode.read().map(|m| *m).unwrap_or(AgentMode::Guided)
    }

    /// Returns the agent's `AgentKind`.
    pub fn kind(&self) -> AgentKind {
        self.profile
            .read()
            .map(|p| p.kind)
            .unwrap_or(AgentKind::Custom)
    }

    /// Returns any recovered or currently running in-flight prompt for best-effort session resumability.
    pub fn in_flight_prompt(&self) -> Option<String> {
        self.in_flight_prompt.read().ok().and_then(|g| g.clone())
    }

    /// Clears or sets `in_flight_prompt`.
    pub fn set_in_flight_prompt(&self, prompt: Option<String>) {
        if let Ok(mut guard) = self.in_flight_prompt.write() {
            *guard = prompt;
        }
        self.mark_dirty();
    }

    /// Returns `true` when this agent has unsaved in-memory state or uncommitted Iceberg rows.
    pub fn is_dirty(&self) -> bool {
        if self.dirty_seq.load(Ordering::Acquire) > self.saved_seq.load(Ordering::Acquire) {
            return true;
        }
        if let Some(mem) = &self.memory {
            if mem.iceberg_table().stats().buffered_realtime_rows > 0 {
                return true;
            }
        }
        false
    }

    fn mark_dirty(&self) {
        self.dirty_seq.fetch_add(1, Ordering::AcqRel);
        if let Some(notify) = &self.save_notify {
            notify.notify_one();
        }
    }

    // -------------------------------------------------------------------------
    // Memory Branch Organization on Agent
    // -------------------------------------------------------------------------

    /// Returns the currently checked-out Iceberg memory branch name (`"main"` by default).
    pub fn active_memory_branch(&self) -> String {
        self.memory
            .as_ref()
            .map(|m| m.active_branch())
            .unwrap_or_else(|| MAIN_BRANCH.to_string())
    }

    /// Lists all Iceberg memory branches `(branch_name, tip_snapshot_id)` on this agent.
    pub fn memory_branches(&self) -> Vec<(String, i64)> {
        self.memory
            .as_ref()
            .map(|m| m.list_branches())
            .unwrap_or_else(|| vec![(MAIN_BRANCH.to_string(), 0)])
    }

    /// Creates a new zero-copy Iceberg memory branch on this agent.
    pub async fn create_memory_branch(
        &self,
        branch_name: &str,
        from_branch: Option<&str>,
    ) -> Result<i64> {
        let mem = self
            .memory
            .as_ref()
            .ok_or_else(|| Error::Agent(format!("agent '{}' has no memory store", self.name)))?;
        let sid = mem.create_branch(branch_name, from_branch).await?;
        if let Some(hub) = &self.hub {
            hub.emit(
                &self.name,
                ReflectionKind::IcebergBranch,
                format!("branch created '{}' @ snap={sid}", normalize_branch_name(branch_name)),
                0,
            );
        }
        self.mark_dirty();
        Ok(sid)
    }

    /// Switches this agent's active Iceberg memory branch (creating it if absent).
    pub async fn checkout_memory_branch(&self, branch_name: &str) -> Result<String> {
        let mem = self
            .memory
            .as_ref()
            .ok_or_else(|| Error::Agent(format!("agent '{}' has no memory store", self.name)))?;
        let switched = mem.checkout_branch(branch_name).await?;
        if let Some(hub) = &self.hub {
            hub.emit(
                &self.name,
                ReflectionKind::IcebergBranch,
                format!("checked out memory branch '{switched}'"),
                0,
            );
        }
        self.touch_updated();
        Ok(switched)
    }

    /// Merges `source_branch` into `target_branch` on this agent's Iceberg v3 memory table.
    pub async fn merge_memory_branch(
        &self,
        source_branch: &str,
        target_branch: &str,
    ) -> Result<Option<i64>> {
        let mem = self
            .memory
            .as_ref()
            .ok_or_else(|| Error::Agent(format!("agent '{}' has no memory store", self.name)))?;
        let snap = mem.merge_branch(source_branch, target_branch).await?;
        if let Some(hub) = &self.hub {
            hub.emit(
                &self.name,
                ReflectionKind::IcebergBranch,
                format!("merged '{}' -> '{}' (snap={:?})", source_branch, target_branch, snap),
                0,
            );
        }
        self.touch_updated();
        Ok(snap)
    }

    /// Sets the default `GenerationConfig` used for LLM turns.
    pub fn with_generation_config(self, config: GenerationConfig) -> Self {
        if let Ok(mut guard) = self.generation_config.write() {
            *guard = config.sanitized();
        }
        self
    }

    /// Updates the agent's generation config at runtime.
    pub fn set_generation_config(&self, config: GenerationConfig) {
        if let Ok(mut guard) = self.generation_config.write() {
            *guard = config.sanitized();
        }
    }

    /// Restores conversation history, stats, profile, branch, and mode from a loaded `AgentManifest`
    /// (with best-effort self-healing from Arrow history audit records if `manifest.history` is empty!).
    pub async fn apply_manifest(&self, manifest: &AgentManifest) {
        if !manifest.system_prompt.trim().is_empty() {
            *self.system_prompt.write().await = manifest.system_prompt.clone();
        }
        let mut hist = manifest.history.clone();
        if hist.is_empty() {
            hist = self.reconstruct_history_from_audit_store(Some(&manifest.active_branch));
        }
        *self.history.write().await = hist;

        if let Ok(mut p) = self.profile.write() {
            *p = manifest.profile.clone();
        }
        if let Ok(mut s) = self.stats.write() {
            *s = manifest.stats.clone();
        }
        if let Ok(mut m) = self.mode.write() {
            *m = manifest.mode;
        }
        if let Ok(mut inf) = self.in_flight_prompt.write() {
            *inf = manifest.in_flight_prompt.clone();
        }
        if let Some(mem) = &self.memory {
            if !manifest.active_branch.trim().is_empty() {
                let _ = mem.checkout_branch(&manifest.active_branch).await;
            }
        }
        self.manifest_exists_on_disk.store(true, Ordering::Release);
        let cur_dirty = self.dirty_seq.load(Ordering::Acquire);
        self.saved_seq.store(cur_dirty, Ordering::Release);
    }

    /// Best-effort reconstruction of `Vec<ChatMessage>` from this agent's Arrow/Iceberg history audit table!
    pub fn reconstruct_history_from_audit_store(
        &self,
        branch: Option<&str>,
    ) -> Vec<ChatMessage> {
        let Some(mem) = &self.memory else {
            return Vec::new();
        };
        let turns = mem.reconstruct_chat_turns(branch, 128);
        turns
            .into_iter()
            .map(|(role, content, tool_name)| match role.as_str() {
                "assistant" => ChatMessage::assistant(content),
                "tool" => ChatMessage::tool(tool_name.unwrap_or_else(|| "tool".to_string()), content),
                _ => ChatMessage::user(content),
            })
            .collect()
    }

    /// Synchronous helper used during `AgentManager` startup hydration on freshly created agents.
    pub(crate) fn history_write_sync(
        &self,
    ) -> std::result::Result<
        tokio::sync::RwLockWriteGuard<'_, Vec<ChatMessage>>,
        tokio::sync::TryLockError,
    > {
        self.history.try_write()
    }

    /// Synchronous profile/stats/mode/branch setter used during startup hydration.
    pub(crate) fn apply_sync_fields(
        &self,
        profile: &AgentProfile,
        stats: &SessionStats,
        mode: AgentMode,
        in_flight: Option<String>,
        persisted_on_disk: bool,
    ) {
        if let Ok(mut p) = self.profile.write() {
            *p = profile.clone();
        }
        if let Ok(mut s) = self.stats.write() {
            *s = stats.clone();
        }
        if let Ok(mut m) = self.mode.write() {
            *m = mode;
        }
        if let Ok(mut inf) = self.in_flight_prompt.write() {
            *inf = in_flight;
        }
        self.manifest_exists_on_disk
            .store(persisted_on_disk, Ordering::Release);
        let cur = self.dirty_seq.load(Ordering::Acquire);
        self.saved_seq.store(cur, Ordering::Release);
    }

    /// Builds a serializable `AgentManifest` snapshot of this agent's current state.
    pub async fn to_manifest(&self) -> AgentManifest {
        let sys = self.system_prompt.read().await.clone();
        let hist = self.history.read().await.clone();
        let profile = self.profile();
        let stats = self.stats.read().map(|s| s.clone()).unwrap_or_default();
        let mode = self.mode();
        let active_branch = self.active_memory_branch();
        let in_flight_prompt = self.in_flight_prompt();
        let child_names = self
            .children
            .read()
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();

        AgentManifest {
            uuid: self.agent_uuid(),
            uri: self.uri.canonical_string(),
            model_id: self.llm.active_model().id,
            system_prompt: sys,
            mode,
            active_branch,
            in_flight_prompt,
            profile,
            history: hist,
            stats,
            children: child_names,
        }
    }

    /// Persists `<uri>/agent.json`, flushes isolated Arrow/Iceberg memory, and recursively saves nested children.
    pub fn save_recursive<'a>(
        &'a self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<URI>> + Send + 'a>> {
        Box::pin(async move {
            let target_seq = self.dirty_seq.load(Ordering::Acquire);
            let manifest = self.to_manifest().await;
            let bytes = serde_json::to_vec_pretty(&manifest)?;
            let m_uri = self.manifest_uri()?;
            m_uri.write_bytes(&bytes).await?;
            self.manifest_exists_on_disk.store(true, Ordering::Release);

            if let Some(mem) = &self.memory {
                if !mem.is_empty() {
                    let _ = mem.flush().await;
                }
            }
            self.saved_seq.store(target_seq, Ordering::Release);

            for child in self.children() {
                // Only write untouched specialist children if their `agent.json` isn't on disk yet or if dirty!
                if !child.manifest_exists_on_disk.load(Ordering::Acquire) || child.is_dirty() {
                    child.save_recursive().await?;
                }
            }
            Ok(self.uri.clone())
        })
    }

    /// Fast incremental background save: persists ONLY dirty nodes and flushes pending Iceberg chunks
    /// best-effort without touching clean specialist child folders!
    pub fn save_dirty_best_effort<'a>(
        &'a self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = usize> + Send + 'a>> {
        Box::pin(async move {
            let mut saved_nodes = 0usize;
            if self.is_dirty() {
                let target_seq = self.dirty_seq.load(Ordering::Acquire);
                let manifest = self.to_manifest().await;
                if let Ok(bytes) = serde_json::to_vec_pretty(&manifest) {
                    if let Ok(m_uri) = self.manifest_uri() {
                        if m_uri.write_bytes(&bytes).await.is_ok() {
                            self.manifest_exists_on_disk.store(true, Ordering::Release);
                            self.saved_seq.store(target_seq, Ordering::Release);
                            saved_nodes += 1;
                        }
                    }
                }
                if let Some(mem) = &self.memory {
                    if !mem.is_empty() {
                        let _ = mem.flush().await;
                    }
                }
            }
            for child in self.children() {
                saved_nodes += child.save_dirty_best_effort().await;
            }
            saved_nodes
        })
    }

    /// Reads an `AgentManifest` from `<agent_uri>/agent.json` via generic `BaseURI`.
    pub async fn load_manifest_at(agent_uri: &URI) -> Result<AgentManifest> {
        let m_uri = agent_uri.join("agent.json")?;
        let bytes = m_uri.read_bytes().await?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    /// Best-effort deletes this agent's storage folder via `self.uri.delete()`.
    pub async fn delete_storage(&self) -> Result<bool> {
        self.uri.delete().await
    }

    // -------------------------------------------------------------------------
    // Recursive Nested Inner Agent CRUD (Create / Read / Update / Delete)
    // -------------------------------------------------------------------------

    /// Attaches a nested inner child `Agent` under this parent agent (Create).
    pub fn create_child(&self, child: Arc<Agent>) -> Result<URI> {
        let key = child.name.clone();
        let child_uri = child.uri.clone();
        let mut map = self
            .children
            .write()
            .map_err(|_| Error::Agent("children lock poisoned".to_string()))?;
        map.insert(key, child);
        self.touch_updated();
        Ok(child_uri)
    }

    /// Returns a cloned list of direct nested inner agents (Read).
    pub fn children(&self) -> Vec<Arc<Agent>> {
        self.children
            .read()
            .map(|m| m.values().cloned().collect())
            .unwrap_or_default()
    }

    /// Finds a nested inner agent recursively by exact name, dot/slash path, or URI (Read).
    pub fn get_child(&self, query: &str) -> Option<Arc<Agent>> {
        let needle = query.trim();
        let lower = needle.to_ascii_lowercase();
        let direct = self.children();
        for c in &direct {
            if c.name.eq_ignore_ascii_case(needle)
                || c.uri.canonical_string().eq_ignore_ascii_case(needle)
                || c.uri.to_string().eq_ignore_ascii_case(needle)
            {
                return Some(Arc::clone(c));
            }
        }
        if let Some((head, tail)) = needle.split_once(['/', '.']) {
            if let Some(branch) = direct.iter().find(|c| c.name.eq_ignore_ascii_case(head)) {
                if let Some(found) = branch.get_child(tail) {
                    return Some(found);
                }
            }
        }
        for c in &direct {
            if c.name.to_ascii_lowercase() == lower {
                return Some(Arc::clone(c));
            }
            if let Some(found) = c.get_child(needle) {
                return Some(found);
            }
        }
        None
    }

    /// Updates a nested inner agent recursively (Update).
    pub async fn update_child(
        &self,
        query: &str,
        patch: AgentChildUpdate,
    ) -> Result<AgentChildSummary> {
        let child = self
            .get_child(query)
            .ok_or_else(|| Error::Agent(format!("nested child agent '{query}' not found")))?;
        if let Some(model_id) = patch.model_id {
            child.set_model(&model_id).await?;
        }
        if let Some(sp) = patch.system_prompt {
            child.set_system_prompt(sp).await;
        }
        child.update_profile(|p| {
            if let Some(topic) = patch.topic {
                p.topic = topic;
            }
            if let Some(domain) = patch.domain {
                p.domain = domain;
            }
            if let Some(kws) = patch.keywords {
                p.keywords = kws.into_iter().map(|k| k.to_ascii_lowercase()).collect();
            }
            if let Some(dir) = patch.compact_directive {
                p.compact_directive = dir;
            }
        });
        let _ = child.save_recursive().await;
        Ok(child.child_summary())
    }

    /// Deletes a nested inner agent recursively and best-effort removes its URI folder (Delete).
    pub fn delete_child<'a>(
        &'a self,
        query: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<bool>> + Send + 'a>> {
        Box::pin(async move {
            let needle = query.trim();
            let removed = {
                let mut map = self
                    .children
                    .write()
                    .map_err(|_| Error::Agent("children lock poisoned".to_string()))?;
                let key = map
                    .iter()
                    .find(|(k, v)| {
                        k.eq_ignore_ascii_case(needle)
                            || v.uri.canonical_string().eq_ignore_ascii_case(needle)
                            || v.uri.to_string().eq_ignore_ascii_case(needle)
                    })
                    .map(|(k, _)| k.clone());
                key.and_then(|k| map.remove(&k))
            };
            if let Some(child) = removed {
                let _ = child.delete_storage().await;
                self.touch_updated();
                return Ok(true);
            }
            for child in self.children() {
                if child.delete_child(needle).await? {
                    return Ok(true);
                }
            }
            Ok(false)
        })
    }

    /// Returns a lightweight summary of this agent as a nested node.
    pub fn child_summary(&self) -> AgentChildSummary {
        let p = self.profile();
        AgentChildSummary {
            uuid: self.agent_uuid(),
            uri: self.uri.canonical_string(),
            name: self.name.clone(),
            topic: p.topic,
            domain: p.domain,
            model_id: self.llm.active_model().id,
            invocations: p.invocations,
            ema_quality: p.ema_quality,
            child_count: self.children().len(),
        }
    }

    /// Total agents in this recursive subtree (including `self`).
    pub fn total_agent_count(&self) -> usize {
        1 + self
            .children()
            .iter()
            .map(|c| c.total_agent_count())
            .sum::<usize>()
    }

    /// Maximum depth of this recursive agent tree (`1` for leaf).
    pub fn max_depth(&self) -> usize {
        1 + self
            .children()
            .iter()
            .map(|c| c.max_depth())
            .max()
            .unwrap_or(0)
    }

    /// Promotes a newly rewritten/tuned local model across non-cloud nested agents recursively.
    pub fn promote_model_recursive<'a>(
        &'a self,
        model_id: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            let current = self.llm.active_model().id;
            if !current.starts_with("aws-") {
                let _ = self.llm.set_model(model_id).await;
                self.mark_dirty();
            }
            for child in self.children() {
                child.promote_model_recursive(model_id).await;
            }
        })
    }

    // -------------------------------------------------------------------------
    // Recursive Routing & Categorization Optimization
    // -------------------------------------------------------------------------

    fn own_keyword_hits(&self, lower_prompt: &str) -> usize {
        self.profile
            .read()
            .map(|p| {
                p.keywords
                    .iter()
                    .filter(|kw| !kw.is_empty() && lower_prompt.contains(kw.as_str()))
                    .count()
            })
            .unwrap_or(0)
    }

    fn subtree_keyword_hits(&self, lower_prompt: &str) -> usize {
        let mut hits = self.own_keyword_hits(lower_prompt);
        for child in self.children() {
            hits += child.subtree_keyword_hits(lower_prompt);
        }
        hits
    }

    fn direct_score(&self, lower_prompt: &str, detected: ContextCategory) -> f32 {
        let p = self.profile();
        let kw_hits = self.own_keyword_hits(lower_prompt) as f32;
        let mut score = kw_hits * 1.25;
        if p.domain == detected {
            score += 1.5;
        }
        if p.invocations > 0 {
            score += (p.ema_quality - 0.5) * 0.4;
        }
        score
    }

    fn match_score(&self, lower_prompt: &str, detected: ContextCategory) -> f32 {
        let own = self.direct_score(lower_prompt, detected);
        let best_child = self
            .children()
            .iter()
            .map(|c| c.match_score(lower_prompt, detected))
            .fold(0.0f32, f32::max);
        own.max(best_child * 0.92)
    }

    /// Recursively descends this `Agent`'s nested inner agents to select the optimal specialist.
    pub fn route_recursive(self: &Arc<Self>, prompt: &str) -> AgentRoute {
        let lower = prompt.to_ascii_lowercase();
        let detected = classify_context(prompt);

        let mut curr = Arc::clone(self);
        let mut path_names = vec![curr.name.clone()];
        let mut path_uris = vec![curr.uri.clone()];
        let mut best_score = 0.5f32;
        let mut depth = 0usize;

        loop {
            let kids = curr.children();
            if kids.is_empty() {
                break;
            }
            let mut best_child: Option<(Arc<Agent>, f32)> = None;
            for child in kids {
                if depth >= 1 && child.subtree_keyword_hits(&lower) == 0 {
                    continue;
                }
                let s = child.match_score(&lower, detected);
                if best_child.as_ref().map(|(_, bs)| s > *bs).unwrap_or(true) {
                    best_child = Some((child, s));
                }
            }
            if let Some((next, score)) = best_child {
                if score >= 1.0 {
                    curr = next;
                    path_names.push(curr.name.clone());
                    path_uris.push(curr.uri.clone());
                    best_score = score;
                    depth += 1;
                    continue;
                }
            }
            break;
        }

        let domain = curr.profile().domain;
        let confidence = (best_score / (best_score + 1.5)).clamp(0.45, 0.99);
        AgentRoute {
            path_names,
            path_uris,
            target: curr,
            domain,
            confidence,
            depth,
        }
    }

    /// Updates rolling EMA routing telemetry on this agent after completing a task.
    pub fn record_outcome(&self, latency_ms: u64, tokens: usize, quality: f32) {
        self.update_profile(|p| {
            let alpha = 0.25f64;
            let q = quality.clamp(0.0, 1.0);
            if p.invocations == 0 {
                p.ema_latency_ms = latency_ms as f64;
                p.ema_quality = q;
                p.ema_tokens = tokens as f32;
            } else {
                p.ema_latency_ms = (1.0 - alpha) * p.ema_latency_ms + alpha * (latency_ms as f64);
                p.ema_quality = ((1.0 - alpha as f32) * p.ema_quality) + ((alpha as f32) * q);
                p.ema_tokens =
                    ((1.0 - alpha as f32) * p.ema_tokens) + ((alpha as f32) * (tokens as f32));
            }
            p.invocations += 1;
        });
    }

    /// Self-optimizes this agent's recursive inner-agent hierarchy.
    pub fn optimize_hierarchy(&self) -> HierarchyOptimizationReport {
        let mut rep = HierarchyOptimizationReport::default();
        self.optimize_node_recursive(&mut rep);
        rep.total_agents = self.total_agent_count();
        rep.max_depth = self.max_depth();
        rep
    }

    fn optimize_node_recursive(&self, rep: &mut HierarchyOptimizationReport) {
        self.update_profile(|p| {
            let before = p.keywords.len();
            p.keywords
                .iter_mut()
                .for_each(|k| *k = k.trim().to_ascii_lowercase());
            p.keywords.retain(|k| !k.is_empty());
            p.keywords.sort();
            p.keywords.dedup();
            rep.keywords_deduplicated += before.saturating_sub(p.keywords.len());

            if p.compact_directive.len() > 110 {
                p.compact_directive.truncate(107);
                p.compact_directive.push_str("...");
                rep.directives_compacted += 1;
            }
        });

        if let Ok(mut map) = self.children.write() {
            let to_prune: Vec<String> = map
                .iter()
                .filter(|(_, child)| {
                    let cp = child.profile();
                    child.children().is_empty()
                        && cp.kind == AgentKind::Specialist
                        && cp.invocations >= 5
                        && cp.ema_quality < 0.45
                })
                .map(|(k, _)| k.clone())
                .collect();
            for key in to_prune {
                map.remove(&key);
                rep.degraded_pruned += 1;
            }
        }

        for child in self.children() {
            child.optimize_node_recursive(rep);
        }
    }

    /// Renders a crisp indented tree view of this agent and all its recursive nested inner agents.
    pub fn render_tree_lines(&self) -> Vec<String> {
        let mut out = Vec::new();
        self.render_tree_recursive("", true, true, &mut out);
        out
    }

    fn render_tree_recursive(
        &self,
        prefix: &str,
        is_last: bool,
        is_root: bool,
        out: &mut Vec<String>,
    ) {
        let branch = if is_root {
            ""
        } else if is_last {
            "└── "
        } else {
            "├── "
        };
        let p = self.profile();
        let model_id = self.llm.active_model().id;
        let mem_branch = self.active_memory_branch();
        let b_tag = if mem_branch != MAIN_BRANCH {
            format!(" @{mem_branch}")
        } else {
            String::new()
        };
        let q = if p.invocations > 0 {
            format!("q={:.2} n={}", p.ema_quality, p.invocations)
        } else {
            "ready".to_string()
        };
        out.push(format!(
            "{prefix}{branch}{}{b_tag} [{}] -> {} ({}, {q})",
            self.name,
            p.domain.as_str(),
            model_id,
            p.topic
        ));

        let next_prefix = if is_root {
            String::new()
        } else if is_last {
            format!("{prefix}    ")
        } else {
            format!("{prefix}│   ")
        };

        let kids = self.children();
        for (idx, child) in kids.iter().enumerate() {
            child.render_tree_recursive(&next_prefix, idx + 1 == kids.len(), false, out);
        }
    }

    // -------------------------------------------------------------------------
    // Tools & Non-Blocking Realtime Turn Execution
    // -------------------------------------------------------------------------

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

    fn set_state(&self, state: AgentState) {
        if let Ok(mut guard) = self.state.write() {
            *guard = state;
        }
    }

    fn touch_updated(&self) {
        if let Ok(mut p) = self.profile.write() {
            p.updated_at_ms = Utc::now().timestamp_millis();
        }
        self.mark_dirty();
    }

    /// Renders a concise `[Available Tools]` JSON schema summary for registered `BaseTool`s.
    pub fn render_available_tools_schema(&self) -> Option<String> {
        if self.tools.is_empty() {
            return None;
        }
        let mut sorted: Vec<(&str, &str)> = self
            .tools
            .values()
            .map(|t| (t.name(), t.description()))
            .collect();
        sorted.sort_by(|a, b| a.0.cmp(b.0));

        let entries: Vec<Value> = sorted
            .into_iter()
            .map(|(name, desc)| {
                serde_json::json!({
                    "name": name,
                    "description": desc,
                    "arguments": "object"
                })
            })
            .collect();
        let json_list = serde_json::to_string(&entries).unwrap_or_default();
        Some(format!(
            "[Available Tools] Call only when needed via `TOOL_CALL: {{\"name\":\"<tool>\",\"arguments\":{{...}}}}`: {json_list}"
        ))
    }

    fn should_inject_tools_for_turn(&self, user_prompt: &str) -> bool {
        if self.tools.is_empty() {
            return false;
        }
        let active = self.llm.active_model();
        // Capable >= 1B and cloud models always receive the concise tool schema.
        if active.location.is_remote_endpoint() || active.params_millions >= 1_000 {
            return true;
        }
        // On ultra-compact sub-1B local models (e.g. 135M), gate injection cleanly on tool relevance
        // so non-tool factual queries remain zero-bloat and ultra-fast!
        let lower = user_prompt.to_ascii_lowercase();
        if lower.contains("tool") || lower.contains("function") || lower.contains("json") {
            return true;
        }
        if self.tools.contains_key("calculator")
            && lower.chars().any(|c| c.is_ascii_digit())
            && lower.chars().any(|c| matches!(c, '+' | '-' | '*' | '/'))
        {
            return true;
        }
        for tool in self.tools.values() {
            let t_name = tool.name().to_ascii_lowercase();
            if lower.contains(&t_name) {
                return true;
            }
            for part in t_name.split(['_', '-']) {
                if part.len() >= 3 && lower.contains(part) {
                    return true;
                }
            }
            for word in tool.description().split(|c: char| !c.is_ascii_alphanumeric()) {
                let w = word.to_ascii_lowercase();
                if w.len() >= 5
                    && !matches!(
                        w.as_str(),
                        "returns" | "using" | "given" | "local" | "value" | "input" | "output"
                    )
                    && lower.contains(&w)
                {
                    return true;
                }
            }
        }
        false
    }

    /// Explicitly updates this agent's configured maximum context token budget.
    pub fn set_max_context_tokens(&self, tokens: usize) {
        self.max_context_tokens
            .store(tokens.max(128), Ordering::Relaxed);
        self.mark_dirty();
    }

    /// Computes the hardware-safe served context token budget via `TieredPlacementPlanner`.
    pub fn served_context_budget(&self) -> usize {
        let configured = self.max_context_tokens.load(Ordering::Relaxed).max(128);
        let active = self.llm.active_model();
        if active.location.is_remote_endpoint() {
            return configured.min(active.capabilities.context_length.max(256));
        }
        let topo = DeviceTopology::discover_fast();
        let plan = TieredPlacementPlanner::default().plan_model(&topo, &active);
        if plan.served_context_tokens >= 256 {
            configured.min(plan.served_context_tokens)
        } else {
            configured
        }
    }

    /// Dynamically scales `max_context_tokens` to the hardware-negotiated `served_context_tokens`
    /// (reserving 12.5% headroom for completion generation) computed by `TieredPlacementPlanner`.
    pub fn scale_context_to_topology(&self, topology: Option<&DeviceTopology>) -> usize {
        let active = self.llm.active_model();
        let served = if active.location.is_remote_endpoint() {
            active.capabilities.context_length.max(2048)
        } else {
            let owned_topo;
            let topo_ref = match topology {
                Some(t) => t,
                None => {
                    owned_topo = DeviceTopology::discover_fast();
                    &owned_topo
                }
            };
            let plan = TieredPlacementPlanner::default().plan_model(topo_ref, &active);
            plan.served_context_tokens.max(512)
        };
        let scaled = ((served * 7) / 8).max(256);
        self.max_context_tokens.store(scaled, Ordering::Relaxed);
        scaled
    }

    async fn compact_if_needed(&self, system_tokens: usize) {
        const SUMMARY_PREFIX: &str = "[Compacted History Summary]";
        let budget = self.served_context_budget();
        let mut hist = self.history.write().await;
        let mut total: usize =
            system_tokens + hist.iter().map(ChatMessage::estimated_tokens).sum::<usize>();
        if total <= budget {
            return;
        }
        self.set_state(AgentState::Compacting);

        // Extract any prior rolling `[Compacted History Summary]` note at `hist[0]`.
        let mut prior_snippets: Vec<String> = Vec::new();
        let mut prev_turns_compacted = 0usize;
        if hist
            .first()
            .map(|m| m.role == Role::System && m.content.starts_with(SUMMARY_PREFIX))
            .unwrap_or(false)
        {
            let prev = hist.remove(0);
            total = total.saturating_sub(prev.estimated_tokens());
            if let Some(body) = prev.content.strip_prefix(SUMMARY_PREFIX) {
                let trimmed = body.trim();
                if !trimmed.is_empty() {
                    prior_snippets.push(trimmed.chars().take(96).collect());
                    prev_turns_compacted += 1;
                }
            }
        }

        // Reserve ~40 tokens for the synthesized summary note while preserving the most recent turns.
        let target_budget = budget.saturating_sub(40).max(64);
        let mut newly_dropped: Vec<ChatMessage> = Vec::new();
        while total > target_budget && hist.len() > 2 {
            let removed = hist.remove(0);
            total = total.saturating_sub(removed.estimated_tokens());
            newly_dropped.push(removed);
        }

        if !newly_dropped.is_empty() || !prior_snippets.is_empty() {
            let dropped_count = prev_turns_compacted + newly_dropped.len();
            for msg in newly_dropped.iter().take(4) {
                let role_tag = match msg.role {
                    Role::User => "U",
                    Role::Assistant => "A",
                    Role::Tool => "T",
                    Role::System => "S",
                };
                let one_line: String = msg
                    .content
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .chars()
                    .take(48)
                    .collect();
                if !one_line.is_empty() {
                    prior_snippets.push(format!("{role_tag}: {one_line}"));
                }
            }
            let joined: String = prior_snippets.join(" | ").chars().take(180).collect();
            let summary_note = format!("{SUMMARY_PREFIX} ({dropped_count} earlier messages): {joined}");
            hist.insert(0, ChatMessage::system(summary_note));
        }
    }

    async fn run_turn(
        &self,
        user_input: &str,
        on_chunk: Option<StreamCallback>,
    ) -> Result<AgentResponse> {
        let started = Instant::now();
        let mode = self.mode();
        let turn_id = Uuid::new_v4().to_string();
        let agent_uri_str = self.uri.canonical_string();
        let active_model_id = self.llm.active_model().id;

        // 1. Optimize user prompt for token efficiency & silent typo normalization.
        let opt = PromptOptimizer::optimize_user_prompt(user_input);
        if opt.tokens_saved > 0 {
            if let Ok(mut st) = self.stats.write() {
                st.record_prompt_opt_savings(opt.tokens_saved);
            }
        }
        if opt.tokens_saved > 0 || !opt.auto_corrections.is_empty() {
            if let Some(hub) = &self.hub {
                let note = if opt.auto_corrections.is_empty() {
                    format!("saved {} input tok", opt.tokens_saved)
                } else {
                    format!(
                        "saved {} tok; {}",
                        opt.tokens_saved,
                        opt.auto_corrections.join("; ")
                    )
                };
                hub.emit(
                    &self.name,
                    ReflectionKind::PromptOptimized,
                    note,
                    opt.tokens_saved,
                );
            }
        }
        let clean_prompt = if opt.optimized.is_empty() {
            user_input.trim().to_string()
        } else {
            opt.optimized
        };

        // 2. Self-critic input check + hourly-partition-pruned Arrow IPC recall.
        let has_history = !self.history.read().await.is_empty();
        let recalled = self
            .memory
            .as_ref()
            .map(|m| m.recall(&clean_prompt, None, 3))
            .unwrap_or_default();
        let assessment = SelfCritic::assess_input(&clean_prompt, mode, has_history, &recalled);

        if let Some(blocker) = assessment.critical_blocker {
            if let Some(hub) = &self.hub {
                hub.emit(&self.name, ReflectionKind::CriticalAlert, &blocker, 0);
            }
            return Ok(AgentResponse {
                content: blocker.clone(),
                action: AgentAction::Respond { content: blocker },
                model_id: active_model_id,
                target: ExecutionTarget::LocalCache,
                usage: TokenUsage::default(),
                latency_ms: started.elapsed().as_millis() as u64,
                cached: false,
            });
        }

        if !assessment.proceed_directly {
            if let Some(proposal) = assessment.challenge_or_proposal {
                if let Some(hub) = &self.hub {
                    hub.emit(&self.name, ReflectionKind::Critique, &proposal, 0);
                }
                return Ok(AgentResponse {
                    content: proposal.clone(),
                    action: AgentAction::Respond { content: proposal },
                    model_id: active_model_id,
                    target: ExecutionTarget::LocalCache,
                    usage: TokenUsage::default(),
                    latency_ms: started.elapsed().as_millis() as u64,
                    cached: false,
                });
            }
        }

        let category = classify_context(&clean_prompt);

        // Pre-turn best-effort resumable checkpoint in RAM + realtime Arrow history audit!
        self.set_in_flight_prompt(Some(clean_prompt.clone()));
        if let Some(mem) = &self.memory {
            let user_meta = VariantValue::object()
                .with("role", "user")
                .with("mode", mode.to_string())
                .with("tokens_saved", opt.tokens_saved);
            let _ = mem.record_audit_fast(
                MemoryRecordKind::UserTurn,
                &clean_prompt,
                Some(category),
                &agent_uri_str,
                &active_model_id,
                &turn_id,
                0.90,
                0,
                (clean_prompt.len() / 4).max(1),
                0,
                None,
                None,
                None,
                user_meta,
            );
        }

        {
            let mut hist = self.history.write().await;
            hist.push(ChatMessage::user(&clean_prompt));
        }

        let base_sys_prompt = self.system_prompt.read().await.clone();
        let sys_prompt = if self.should_inject_tools_for_turn(&clean_prompt) {
            if let Some(tools_section) = self.render_available_tools_schema() {
                if base_sys_prompt.is_empty() {
                    tools_section
                } else {
                    format!("{base_sys_prompt}\n\n{tools_section}")
                }
            } else {
                base_sys_prompt
            }
        } else {
            base_sys_prompt
        };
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
        let mut retried_for_quality = false;

        loop {
            self.set_state(AgentState::Thinking);
            let messages = {
                let hist = self.history.read().await;
                let has_compacted_note = hist
                    .first()
                    .map(|m| {
                        m.role == Role::System
                            && m.content.starts_with("[Compacted History Summary]")
                    })
                    .unwrap_or(false);
                let mut msgs = Vec::with_capacity(hist.len() + 1);
                if has_compacted_note {
                    let combined_sys = if sys_prompt.is_empty() {
                        hist[0].content.clone()
                    } else {
                        format!("{sys_prompt}\n\n{}", hist[0].content)
                    };
                    msgs.push(ChatMessage::system(combined_sys));
                    msgs.extend(hist[1..].iter().cloned());
                } else {
                    if !sys_prompt.is_empty() {
                        msgs.push(ChatMessage::system(sys_prompt.clone()));
                    }
                    msgs.extend(hist.iter().cloned());
                }
                msgs
            };

            let req = GenerationRequest::new(messages).with_config(gen_cfg.clone());
            let resp_res = match &on_chunk {
                Some(cb) => self.llm.chat_stream(req, Arc::clone(cb)).await,
                None => self.llm.chat(req).await,
            };
            let resp = match resp_res {
                Ok(r) => r,
                Err(err) => {
                    self.set_state(AgentState::Idle);
                    self.mark_dirty();
                    return Err(err);
                }
            };

            total_usage.prompt_tokens += resp.usage.prompt_tokens;
            total_usage.completion_tokens += resp.usage.completion_tokens;
            total_usage.total_tokens += resp.usage.total_tokens;

            if step < self.max_tool_steps {
                if let Some(call) = Self::parse_tool_call(&resp.content) {
                    self.set_state(AgentState::ExecutingTool);
                    let tool_started = Instant::now();
                    let args_bytes = serde_json::to_vec(&call.arguments).unwrap_or_default();
                    if let Some(mem) = &self.memory {
                        let _ = mem.record_audit_fast(
                            MemoryRecordKind::ToolCall,
                            &format!("TOOL_CALL: {}", call.name),
                            Some(category),
                            &agent_uri_str,
                            &resp.model_id,
                            &turn_id,
                            0.85,
                            0,
                            0,
                            0,
                            None,
                            None,
                            Some(("application/json", args_bytes)),
                            VariantValue::object()
                                .with("tool", call.name.as_str())
                                .with("step", step),
                        );
                    }

                    let result = self.invoke_tool(&call.name, call.arguments).await?;
                    let tool_ms = tool_started.elapsed().as_millis() as u64;
                    if let Some(mem) = &self.memory {
                        let _ = mem.record_audit_fast(
                            MemoryRecordKind::ToolResult,
                            &result.output,
                            Some(category),
                            &agent_uri_str,
                            &resp.model_id,
                            &turn_id,
                            if result.success { 0.90 } else { 0.35 },
                            tool_ms,
                            0,
                            0,
                            None,
                            None,
                            Some(("text/plain", result.output.as_bytes().to_vec())),
                            VariantValue::object()
                                .with("tool", result.name.as_str())
                                .with("success", result.success)
                                .with("step", step),
                        );
                    }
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

            // 3. Result checker & automatic self-criticism (with 1 auto-correction retry on failed quality).
            let check = SelfCritic::check_result(&clean_prompt, &resp.content);
            if !check.passed && !retried_for_quality && on_chunk.is_none() {
                retried_for_quality = true;
                let issue_summary = check.issues.join("; ");
                let fix_hint = check
                    .retry_hint
                    .as_deref()
                    .unwrap_or("concise valid answer");
                if let Some(mem) = &self.memory {
                    let corr =
                        SelfCritic::format_correction(&self.name, &issue_summary, fix_hint);
                    let _ = mem.record_audit_fast(
                        MemoryRecordKind::Correction,
                        &corr,
                        Some(ContextCategory::SelfImprovement),
                        &agent_uri_str,
                        &resp.model_id,
                        &turn_id,
                        0.96,
                        0,
                        0,
                        0,
                        Some(&clean_prompt),
                        Some(fix_hint),
                        None,
                        VariantValue::object()
                            .with("flaw", issue_summary.as_str())
                            .with("draft_quality", check.quality_score),
                    );
                }
                if let Ok(mut st) = self.stats.write() {
                    st.record_critique(true);
                }
                if let Some(hub) = &self.hub {
                    hub.record_critique(true);
                    hub.emit(
                        &self.name,
                        ReflectionKind::Correction,
                        format!("auto-retry after flaw: {issue_summary}"),
                        0,
                    );
                }
                continue;
            } else {
                if let Ok(mut st) = self.stats.write() {
                    st.record_critique(false);
                }
                if let Some(hub) = &self.hub {
                    hub.record_critique(false);
                }
            }

            let final_content = if let Some(note) = &assessment.challenge_or_proposal {
                format!("[{note}]\n{}", resp.content)
            } else {
                resp.content.clone()
            };

            {
                let mut hist = self.history.write().await;
                hist.push(ChatMessage::assistant(final_content.clone()));
            }
            self.set_in_flight_prompt(None);
            self.set_state(AgentState::Idle);

            let latency_ms = started.elapsed().as_millis() as u64;

            if let Ok(mut st) = self.stats.write() {
                st.record_turn(
                    &resp.model_id,
                    resp.target,
                    total_usage.clone(),
                    latency_ms,
                    resp.cached,
                );
            }
            self.record_outcome(
                latency_ms,
                total_usage.completion_tokens,
                check.quality_score,
            );

            if let Some(hub) = &self.hub {
                hub.record_turn(
                    &resp.model_id,
                    resp.target,
                    total_usage.clone(),
                    latency_ms,
                    resp.cached,
                );
            }
            if let Some(moe) = &self.moe {
                moe.record_outcome(
                    category,
                    latency_ms,
                    total_usage.completion_tokens,
                    check.quality_score,
                );
            }

            // Fast non-blocking RAM append of AssistantTurn + pre-prepared SFT training metadata!
            if let Some(mem) = &self.memory {
                let entry = format!(
                    "User: {} | Assistant: {}",
                    clean_prompt.trim(),
                    final_content.trim()
                );
                let turn_variant = VariantValue::object()
                    .with("role", "assistant")
                    .with("target", resp.target.to_string())
                    .with("cached", resp.cached)
                    .with("mode", mode.to_string())
                    .with("tool_steps", step);
                let (_, should_bg_flush) = mem.record_audit_fast(
                    MemoryRecordKind::AssistantTurn,
                    &entry,
                    Some(category),
                    &agent_uri_str,
                    &resp.model_id,
                    &turn_id,
                    check.quality_score,
                    latency_ms,
                    total_usage.prompt_tokens,
                    total_usage.completion_tokens,
                    Some(clean_prompt.trim()),
                    Some(final_content.trim()),
                    None,
                    turn_variant,
                )?;
                // When no background `save_notify` manager is attached, spawn a non-blocking flush
                // if over chunk threshold so standalone `Agent::new` callers also auto-persist!
                if should_bg_flush && self.save_notify.is_none() {
                    let mem_clone = Arc::clone(mem);
                    tokio::spawn(async move {
                        let _ = mem_clone.flush().await;
                    });
                }
            }

            // Non-blocking async DRAM warm cache update off the user's critical path!
            if let Some(dram) = &self.dram {
                let dram_clone = Arc::clone(dram);
                let key = format!(
                    "agent_{}_last_{}",
                    self.uri.hash_short(),
                    category.as_str()
                );
                let payload_bytes = final_content.as_bytes().to_vec();
                tokio::spawn(async move {
                    let _ = dram_clone.put(&key, &payload_bytes, Some(1800)).await;
                });
            }

            self.mark_dirty();

            let action = if collected_tool_results.is_empty() {
                AgentAction::Respond {
                    content: final_content.clone(),
                }
            } else {
                AgentAction::UsedTools {
                    results: collected_tool_results,
                    final_content: final_content.clone(),
                }
            };

            return Ok(AgentResponse {
                content: final_content,
                action,
                model_id: resp.model_id,
                target: resp.target,
                usage: total_usage,
                latency_ms,
                cached: resp.cached,
            });
        }
    }
}

/// Normalizes an agent name into a safe cross-platform URI path segment.
pub fn sanitize_agent_segment(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches(['-', '.']);
    if trimmed.is_empty() {
        "agent".to_string()
    } else {
        trimmed.to_string()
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
    fn uuid(&self) -> Uuid {
        self.agent_uuid()
    }

    fn uri(&self) -> &URI {
        &self.uri
    }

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
        let p = self.profile();

        AgentContext {
            uuid: self.agent_uuid(),
            uri: self.uri.clone(),
            name: self.name.clone(),
            kind: p.kind,
            system_prompt: sys,
            model_id: self.llm.active_model().id,
            message_count: hist.len(),
            estimated_tokens: est_tokens,
            max_context_tokens: self.served_context_budget(),
            child_count: self.children().len(),
            domain: p.domain,
        }
    }

    async fn set_system_prompt(&self, prompt: String) {
        *self.system_prompt.write().await = prompt;
        self.touch_updated();
    }

    async fn set_model(&self, model_id: &str) -> Result<String> {
        let spec = self.llm.set_model(model_id).await?;
        self.touch_updated();
        Ok(spec.id)
    }

    async fn history(&self) -> Vec<ChatMessage> {
        self.history.read().await.clone()
    }

    async fn clear_history(&self) {
        self.history.write().await.clear();
        self.set_in_flight_prompt(None);
        self.touch_updated();
    }

    async fn pop_last_turn(&self) -> Option<String> {
        let mut hist = self.history.write().await;
        let last_user_idx = hist
            .iter()
            .rposition(|m| matches!(m.role, crate::llm::Role::User))?;
        let popped = hist.drain(last_user_idx..).next()?;
        self.touch_updated();
        Some(popped.content)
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

    fn generation_config(&self) -> GenerationConfig {
        self.generation_config
            .read()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    fn set_generation_config(&self, config: GenerationConfig) {
        if let Ok(mut guard) = self.generation_config.write() {
            *guard = config.sanitized();
        }
    }

    fn mode(&self) -> AgentMode {
        self.mode()
    }

    fn set_mode(&self, mode: AgentMode) {
        self.set_mode_recursive(mode);
    }

    fn stats(&self) -> SessionStats {
        self.stats.read().map(|s| s.clone()).unwrap_or_default()
    }

    fn memory_store(&self) -> Option<Arc<ArrowMemoryStore>> {
        self.memory.clone()
    }

    async fn save(&self) -> Result<URI> {
        self.save_recursive().await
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
