//! Unified URI-addressed recursive `Agent` middleware implementing `BaseAgent`.
//!
//! Every `Agent` (default model agent, persisted user session/workspace, template, or
//! nested inner specialist) is uniquely identified by its generic `URI` pointing directly
//! to its storage folder (e.g. `file:///.../.cache/yggdryl/agents/<name>` or `mem://agents/<name>`):
//! - Name is derived directly via `uri.file_name()`.
//! - Manifest lives at `uri.join("agent.json")`.
//! - Isolated Arrow IPC memory lives at `uri.join("memory.arrow")`.
//! - Nested inner agents live recursively at `uri.join("agents/<child>")` with full
//!   Create / Read / Update / Delete (CRUD), recursive routing, and hierarchy optimization.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::{Arc, RwLock};
use std::time::Instant;

use async_trait::async_trait;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::agent::{
    AgentAction, AgentContext, AgentMode, AgentResponse, AgentState, BaseAgent, BaseTool,
    MoeRouter, PromptOptimizer, ReflectionHub, ReflectionKind, SelfCritic, ToolCall, ToolResult,
};
use crate::engine::{ExecutionTarget, StreamCallback};
use crate::error::{Error, Result};
use crate::llm::{
    BaseLlm, ChatMessage, GenerationConfig, GenerationRequest, SessionStats, TokenUsage,
};
use crate::memory::{ArrowMemoryStore, ContextCategory, DramPool, classify_context};
use crate::uri::{BaseURI, Mrl, URI};

/// Role classification of an `Agent` within the unified Engine / Agents / Models architecture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AgentKind {
    /// Automatically provisioned default agent wrapping a registered binary `Model` (raw or rewritten).
    ModelDefault,
    /// User-created, resumed, or forked agent (unifies persistent sessions with prebuilt memory).
    #[default]
    Custom,
    /// Reusable template agent protected from GC and designed to be copied/forked into new agents.
    Template,
    /// Recursive nested specialist inner agent managed inside a parent `Agent`.
    Specialist,
}

impl fmt::Display for AgentKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ModelDefault => write!(f, "model"),
            Self::Custom => write!(f, "agent"),
            Self::Template => write!(f, "template"),
            Self::Specialist => write!(f, "specialist"),
        }
    }
}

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

/// Serializable persistent manifest written to `<agent_uri>/agent.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentManifest {
    pub uri: String,
    pub model_id: String,
    pub system_prompt: String,
    pub mode: AgentMode,
    pub profile: AgentProfile,
    pub history: Vec<ChatMessage>,
    pub stats: SessionStats,
    /// Relative folder names of nested inner child agents (`<uri>/agents/<name>`).
    pub children: Vec<String>,
}

impl Default for AgentManifest {
    fn default() -> Self {
        Self {
            uri: String::new(),
            model_id: "smollm2-135m-q4".to_string(),
            system_prompt: String::new(),
            mode: AgentMode::Guided,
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
/// - Unique `URI` pointing directly to its folder (`uri.file_name()` = agent name),
/// - Backing binary `Model` (via `BaseLlm`),
/// - Isolated Arrow IPC `ArrowMemoryStore` (`<uri>/memory.arrow`),
/// - Conversation history, per-agent `SessionStats`, `SelfCritic`, `PromptOptimizer`, `AgentMode`,
/// - Autonomous tools (`BaseTool`),
/// - Recursive nested inner `Agent`s with CRUD, routing, and categorization optimization.
pub struct Agent {
    uri: URI,
    name: String,
    llm: Arc<dyn BaseLlm>,
    tools: HashMap<String, Arc<dyn BaseTool>>,
    memory: Option<Arc<ArrowMemoryStore>>,
    dram: Option<Arc<DramPool>>,
    moe: Option<Arc<MoeRouter>>,
    hub: Option<Arc<ReflectionHub>>,
    profile: RwLock<AgentProfile>,
    stats: RwLock<SessionStats>,
    mode: RwLock<AgentMode>,
    generation_config: RwLock<GenerationConfig>,
    system_prompt: tokio::sync::RwLock<String>,
    history: tokio::sync::RwLock<Vec<ChatMessage>>,
    children: RwLock<BTreeMap<String, Arc<Agent>>>,
    state: RwLock<AgentState>,
    max_context_tokens: usize,
    max_tool_steps: usize,
}

impl fmt::Debug for Agent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Agent")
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
            uri,
            name,
            llm,
            tools: HashMap::new(),
            memory: None,
            dram: None,
            moe: None,
            hub: None,
            profile: RwLock::new(AgentProfile::default()),
            stats: RwLock::new(SessionStats::default()),
            mode: RwLock::new(AgentMode::Guided),
            generation_config: RwLock::new(GenerationConfig::default()),
            system_prompt: tokio::sync::RwLock::new(system_prompt.into()),
            history: tokio::sync::RwLock::new(Vec::new()),
            children: RwLock::new(BTreeMap::new()),
            state: RwLock::new(AgentState::Idle),
            max_context_tokens: max_context_tokens.max(256),
            max_tool_steps: 3,
        }
    }

    /// Returns the generic `URI` where this agent's manifest (`agent.json`) resides.
    pub fn manifest_uri(&self) -> Result<URI> {
        self.uri.join("agent.json")
    }

    /// Returns the generic `URI` where this agent's isolated Arrow IPC memory resides.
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

    /// Attaches a persistent Apache Arrow IPC `ArrowMemoryStore` (typically at `self.memory_uri()`).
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

    /// Updates this agent's `AgentProfile` in place and refreshes `updated_at_ms`.
    pub fn update_profile<F>(&self, f: F)
    where
        F: FnOnce(&mut AgentProfile),
    {
        if let Ok(mut p) = self.profile.write() {
            f(&mut p);
            p.updated_at_ms = Utc::now().timestamp_millis();
        }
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

    /// Restores conversation history, stats, profile, and mode from a loaded `AgentManifest`.
    pub async fn apply_manifest(&self, manifest: &AgentManifest) {
        if !manifest.system_prompt.trim().is_empty() {
            *self.system_prompt.write().await = manifest.system_prompt.clone();
        }
        *self.history.write().await = manifest.history.clone();
        if let Ok(mut p) = self.profile.write() {
            *p = manifest.profile.clone();
        }
        if let Ok(mut s) = self.stats.write() {
            *s = manifest.stats.clone();
        }
        if let Ok(mut m) = self.mode.write() {
            *m = manifest.mode;
        }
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

    /// Synchronous profile/stats/mode setter used during startup hydration.
    pub(crate) fn apply_sync_fields(
        &self,
        profile: &AgentProfile,
        stats: &SessionStats,
        mode: AgentMode,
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
    }

    /// Builds a serializable `AgentManifest` snapshot of this agent's current state.
    pub async fn to_manifest(&self) -> AgentManifest {
        let sys = self.system_prompt.read().await.clone();
        let hist = self.history.read().await.clone();
        let profile = self.profile();
        let stats = self.stats.read().map(|s| s.clone()).unwrap_or_default();
        let mode = self.mode();
        let child_names = self
            .children
            .read()
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();

        AgentManifest {
            uri: self.uri.canonical_string(),
            model_id: self.llm.active_model().id,
            system_prompt: sys,
            mode,
            profile,
            history: hist,
            stats,
            children: child_names,
        }
    }

    /// Persists `<uri>/agent.json`, flushes isolated Arrow IPC memory, and recursively saves nested children.
    pub fn save_recursive<'a>(
        &'a self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<URI>> + Send + 'a>> {
        Box::pin(async move {
            let manifest = self.to_manifest().await;
            let bytes = serde_json::to_vec_pretty(&manifest)?;
            let m_uri = self.manifest_uri()?;
            m_uri.write_bytes(&bytes).await?;

            if let Some(mem) = &self.memory {
                if !mem.is_empty() {
                    let _ = mem.flush().await;
                }
            }

            for child in self.children() {
                child.save_recursive().await?;
            }
            Ok(self.uri.clone())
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
        // Support slash or dot traversal (e.g. `coding/rust_uri` or `coding.rust_uri`)
        if let Some((head, tail)) = needle.split_once(['/', '.']) {
            if let Some(branch) = direct.iter().find(|c| c.name.eq_ignore_ascii_case(head)) {
                if let Some(found) = branch.get_child(tail) {
                    return Some(found);
                }
            }
        }
        // Recursive DFS fallback by leaf name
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
            // Direct removal check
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
            // Recursive check in nested branches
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
            }
            for child in self.children() {
                child.promote_model_recursive(model_id).await;
            }
        })
    }

    // -------------------------------------------------------------------------
    // Recursive Routing & Categorization Optimization (Replaces FractalModel)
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

    /// Bottom-up subtree score propagation so leaf keywords (`BaseURI`, `Q4_0`, `SigV4`)
    /// naturally guide recursive descent through parent agents.
    fn match_score(&self, lower_prompt: &str, detected: ContextCategory) -> f32 {
        let own = self.direct_score(lower_prompt, detected);
        let best_child = self
            .children()
            .iter()
            .map(|c| c.match_score(lower_prompt, detected))
            .fold(0.0f32, f32::max);
        own.max(best_child * 0.92)
    }

    /// Recursively descends this `Agent`'s nested inner agents to select the optimal specialist
    /// for `prompt` (brain-in-brain routing, no separate FractalModel needed!).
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
                // Once inside a domain branch (depth >= 1), only descend deeper when the
                // specialized sub-agent's subtree has concrete keyword evidence.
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
                p.ema_tokens = ((1.0 - alpha as f32) * p.ema_tokens) + ((alpha as f32) * (tokens as f32));
            }
            p.invocations += 1;
        });
    }

    /// Self-optimizes this agent's recursive inner-agent hierarchy: deduplicates keywords,
    /// compacts verbose directives for input-token efficiency, and prunes degraded dynamic leaves.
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

        // Prune degraded leaf specialist agents (quality < 0.45 after >= 5 invocations).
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
        let q = if p.invocations > 0 {
            format!("q={:.2} n={}", p.ema_quality, p.invocations)
        } else {
            "ready".to_string()
        };
        out.push(format!(
            "{prefix}{branch}{} [{}] -> {} ({}, {q})",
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
    // Tools & Turn Execution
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
    }

    async fn compact_if_needed(&self, system_tokens: usize) {
        let mut hist = self.history.write().await;
        let mut total: usize =
            system_tokens + hist.iter().map(ChatMessage::estimated_tokens).sum::<usize>();
        if total <= self.max_context_tokens {
            return;
        }
        self.set_state(AgentState::Compacting);
        while total > self.max_context_tokens && hist.len() > 2 {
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
        let mode = self.mode();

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
                hub.emit(&self.name, ReflectionKind::PromptOptimized, note, opt.tokens_saved);
            }
        }
        let clean_prompt = if opt.optimized.is_empty() {
            user_input.trim().to_string()
        } else {
            opt.optimized
        };

        // 2. Self-critic input check + recall relevant Arrow IPC corrections.
        let has_history = !self.history.read().await.is_empty();
        let recalled = self
            .memory
            .as_ref()
            .map(|m| m.recall(&clean_prompt, None, 3))
            .unwrap_or_default();
        let assessment = SelfCritic::assess_input(&clean_prompt, mode, has_history, &recalled);

        // Critical safety/resource blocker always escalates (even in Autonomous mode!).
        if let Some(blocker) = assessment.critical_blocker {
            if let Some(hub) = &self.hub {
                hub.emit(&self.name, ReflectionKind::CriticalAlert, &blocker, 0);
            }
            return Ok(AgentResponse {
                content: blocker.clone(),
                action: AgentAction::Respond { content: blocker },
                model_id: self.llm.active_model().id,
                target: ExecutionTarget::LocalCache,
                usage: TokenUsage::default(),
                latency_ms: started.elapsed().as_millis() as u64,
                cached: false,
            });
        }

        // In Guided mode, ask/propose cleanly only when genuinely underspecified (zero wasted LLM tokens).
        if !assessment.proceed_directly {
            if let Some(proposal) = assessment.challenge_or_proposal {
                if let Some(hub) = &self.hub {
                    hub.emit(&self.name, ReflectionKind::Critique, &proposal, 0);
                }
                return Ok(AgentResponse {
                    content: proposal.clone(),
                    action: AgentAction::Respond { content: proposal },
                    model_id: self.llm.active_model().id,
                    target: ExecutionTarget::LocalCache,
                    usage: TokenUsage::default(),
                    latency_ms: started.elapsed().as_millis() as u64,
                    cached: false,
                });
            }
        }

        {
            let mut hist = self.history.write().await;
            hist.push(ChatMessage::user(&clean_prompt));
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
        let mut retried_for_quality = false;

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

            // 3. Result checker & automatic self-criticism (with 1 auto-correction retry on failed quality).
            let check = SelfCritic::check_result(&clean_prompt, &resp.content);
            if !check.passed && !retried_for_quality && on_chunk.is_none() {
                retried_for_quality = true;
                let issue_summary = check.issues.join("; ");
                if let Some(mem) = &self.memory {
                    let corr = SelfCritic::format_correction(
                        &self.name,
                        &issue_summary,
                        check.retry_hint.as_deref().unwrap_or("concise valid answer"),
                    );
                    let _ = mem
                        .remember(&corr, Some(ContextCategory::SelfImprovement), 0.95, None)
                        .await;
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
            self.set_state(AgentState::Idle);

            let latency_ms = started.elapsed().as_millis() as u64;
            let category = classify_context(&clean_prompt);

            if let Ok(mut st) = self.stats.write() {
                st.record_turn(
                    &resp.model_id,
                    resp.target,
                    total_usage.clone(),
                    latency_ms,
                    resp.cached,
                );
            }
            self.record_outcome(latency_ms, total_usage.completion_tokens, check.quality_score);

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
            if let Some(mem) = &self.memory {
                let entry = format!(
                    "User: {} | Assistant: {}",
                    clean_prompt.trim(),
                    final_content.trim()
                );
                let _ = mem.remember(&entry, Some(category), 0.7, None).await;
            }
            if let Some(dram) = &self.dram {
                let key = format!(
                    "agent_{}_last_{}",
                    self.uri.hash_short(),
                    category.as_str()
                );
                let _ = dram.put(&key, final_content.as_bytes(), Some(1800)).await;
            }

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
            uri: self.uri.clone(),
            name: self.name.clone(),
            kind: p.kind,
            system_prompt: sys,
            model_id: self.llm.active_model().id,
            message_count: hist.len(),
            estimated_tokens: est_tokens,
            max_context_tokens: self.max_context_tokens,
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
