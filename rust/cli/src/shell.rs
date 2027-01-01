//! Modern, guided, Claude-CLI-like interactive terminal `Shell` backed by `yggdryl` core.

use std::io::{self, BufRead, IsTerminal, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::RwLock;

use rustyline::config::{ColorMode, CompletionType, Config as RlConfig};
use rustyline::error::ReadlineError;
use rustyline::history::DefaultHistory;
use rustyline::Editor;

use yggdryl::Runtime;
use yggdryl::agent::{
    AgentChildUpdate, AgentKind, AgentManager, AgentMode, BaseAgent, DEFAULT_AGENT_IDLE_TTL_SECS,
    DEFAULT_MAX_CUSTOM_AGENTS, MoeRouter, PROJECT_MODEL_ID, QuantBits, ReflectionHub,
    RefinementConfig, RefinementPreset, RefinementReport, SelfImprover,
};
use yggdryl::cache::BaseCache;
use yggdryl::config::Config;
use yggdryl::engine::{BaseEngine, Engine, StreamCallback};
use yggdryl::error::{Error, Result};
use yggdryl::memory::{ArrowMemoryStore, ContextCategory, DramPool};
use yggdryl::model::ModelRegistry;
use yggdryl::source::SourceRouter;
use yggdryl::uri::{BaseURI, URI, URL};

use crate::commands::{
    ShellCommand, levenshtein, parse_command, render_help, render_quick_menu,
};
use crate::helper::ShellHelper;
use crate::style::{Spinner, Theme, format_bytes, format_duration_ms};

/// Result of processing a single shell input line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellOutput {
    /// Text output to render (or empty if already streamed live).
    pub text: String,
    /// Optional status footer (agent, model, target, tokens, latency).
    pub footer: Option<String>,
    /// `true` when the user requested exiting the shell.
    pub should_exit: bool,
}

/// Interactive Claude-CLI-like agent `Shell` built on Engine / Agents / Models.
pub struct Shell {
    config: Arc<RwLock<Config>>,
    fallback_agent: Arc<dyn BaseAgent>,
    agents: Option<Arc<AgentManager>>,
    registry: Arc<ModelRegistry>,
    cache: Arc<dyn BaseCache>,
    engine: Option<Arc<Engine>>,
    dram: Option<Arc<DramPool>>,
    memory: Option<Arc<ArrowMemoryStore>>,
    moe: Option<Arc<MoeRouter>>,
    hub: Option<Arc<ReflectionHub>>,
    improver: Option<Arc<SelfImprover>>,
    source: Option<Arc<SourceRouter>>,
    theme: Theme,
    history_path: Option<PathBuf>,
    last_prompt: RwLock<Option<String>>,
    agent_resumed: AtomicBool,
}

impl Shell {
    /// Creates a new standalone `Shell` from core trait objects (plain theme by default for tests).
    pub fn new(
        agent: Arc<dyn BaseAgent>,
        registry: Arc<ModelRegistry>,
        cache: Arc<dyn BaseCache>,
        engine: Option<Arc<Engine>>,
    ) -> Self {
        Self {
            config: Arc::new(RwLock::new(Config::default())),
            fallback_agent: agent,
            agents: None,
            registry,
            cache,
            engine,
            dram: None,
            memory: None,
            moe: None,
            hub: None,
            improver: None,
            source: None,
            theme: Theme::plain(),
            history_path: None,
            last_prompt: RwLock::new(None),
            agent_resumed: AtomicBool::new(false),
        }
    }

    /// Creates a `Shell` directly from a core `Runtime`, auto-detecting terminal theme & history file.
    pub fn from_runtime(runtime: Runtime) -> Self {
        let history_path = yggdryl::memory::yggdryl_home_cache_root().join("shell_history.txt");
        Self {
            config: runtime.config,
            fallback_agent: runtime.agent,
            agents: Some(runtime.agents),
            registry: runtime.registry,
            cache: runtime.cache,
            engine: Some(runtime.engine),
            dram: Some(runtime.dram),
            memory: Some(runtime.memory),
            moe: Some(runtime.moe),
            hub: Some(runtime.hub),
            improver: Some(runtime.improver),
            source: Some(runtime.source),
            theme: Theme::detect(),
            history_path: Some(history_path),
            last_prompt: RwLock::new(None),
            agent_resumed: AtomicBool::new(false),
        }
    }

    /// Overrides the terminal `Theme` (e.g. `Theme::plain()` or `Theme::styled()`).
    pub fn with_theme(mut self, theme: Theme) -> Self {
        self.theme = theme;
        self
    }

    /// Overrides the persistent command history path.
    pub fn with_history_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.history_path = Some(path.into());
        self
    }

    /// Returns the currently active `BaseAgent` (always synchronized with `AgentManager::active()`).
    fn active_agent(&self) -> Arc<dyn BaseAgent> {
        if let Some(mgr) = &self.agents {
            mgr.active() as Arc<dyn BaseAgent>
        } else {
            Arc::clone(&self.fallback_agent)
        }
    }

    /// Returns the isolated Arrow IPC memory store of the active agent (or global fallback).
    fn active_memory(&self) -> Option<Arc<ArrowMemoryStore>> {
        self.active_agent()
            .memory_store()
            .or_else(|| self.memory.clone())
    }

    /// Default startup recovery: resumes the most recently active persisted agent if one exists,
    /// otherwise uses the default model agent, and garbage-collects dead empty custom agents.
    pub async fn recover_default_agent(&self) {
        let Some(mgr) = &self.agents else {
            return;
        };
        let preferred = self
            .config
            .read()
            .map(|c| c.default_model.clone())
            .unwrap_or_else(|_| PROJECT_MODEL_ID.to_string());
        if let Ok((_, resumed)) = mgr.recover_last_or_default(&preferred) {
            self.agent_resumed.store(resumed, Ordering::Relaxed);
        }
        let _ = mgr
            .gc_agents(DEFAULT_AGENT_IDLE_TTL_SECS, DEFAULT_MAX_CUSTOM_AGENTS)
            .await;
    }

    /// Persists the active agent's manifest (`<uri>/agent.json`) and isolated Arrow IPC memory.
    async fn persist_active_agent(&self) {
        if self.agents.is_some() {
            let _ = self.active_agent().save().await;
        }
    }

    /// Builds the compact, context-aware prompt (`yggdryl (agent · model · balanced) ❯ `).
    pub async fn prompt_string(&self) -> String {
        let active = self.active_agent();
        let ctx = active.context().await;
        let goal = self
            .engine
            .as_ref()
            .map(|e| e.goal().to_string())
            .unwrap_or_else(|| "custom".to_string());

        let turns = ctx.message_count / 2;
        let mode_tag = if active.mode() == AgentMode::Autonomous {
            " · AUTO"
        } else {
            ""
        };
        let name_model = if ctx.name == ctx.model_id {
            ctx.name.clone()
        } else {
            format!("{}@{}", ctx.name, ctx.model_id)
        };
        let badge = if turns > 0 {
            format!("{name_model} · {goal}{mode_tag} · {turns}t")
        } else {
            format!("{name_model} · {goal}{mode_tag}")
        };

        if self.theme.color {
            format!(
                "{} {} {} ",
                self.theme.bold_green("yggdryl"),
                self.theme.dim(&format!("({badge})")),
                self.theme.bold_cyan("❯")
            )
        } else {
            format!("yggdryl ({badge}) > ")
        }
    }

    /// Renders the clean modern startup card summarizing active agent URI, model, hardware & quick actions.
    pub async fn banner(&self) -> String {
        let t = &self.theme;
        let active = self.active_agent();
        let ctx = active.context().await;
        let cached_tag = self.model_cache_badge(&ctx.model_id);
        let resumed_tag = if self.agent_resumed.load(Ordering::Relaxed) {
            t.green("resumed")
        } else {
            t.cyan("ready")
        };
        let mode_badge = if active.mode() == AgentMode::Autonomous {
            t.bold_cyan("autonomous")
        } else {
            t.dim("guided")
        };
        let agent_line = format!(
            "{} [{}]  {}  ({} msgs · {} inner · mode: {})",
            t.bold(&ctx.name),
            t.dim(&ctx.kind.to_string()),
            resumed_tag,
            ctx.message_count,
            ctx.child_count,
            mode_badge
        );

        let hw_line = if let Some(engine) = &self.engine {
            let hw = engine.hardware_profile();
            let used = hw.total_memory_bytes.saturating_sub(hw.available_memory_bytes);
            format!(
                "{} · {} ({}P/{}L) · {} free / {}  [{}]",
                t.bold(&hw.tier.to_string()),
                hw.cpu_brand,
                hw.physical_cores,
                hw.logical_cores,
                format_bytes(hw.available_memory_bytes),
                format_bytes(hw.total_memory_bytes),
                t.bar(used, hw.total_memory_bytes, 10)
            )
        } else {
            "Custom Engine".to_string()
        };

        let goal_line = self
            .engine
            .as_ref()
            .map(|e| format!("{}  {}", t.cyan(&e.goal().to_string()), t.dim("(auto-adaptive local + cloud)")))
            .unwrap_or_else(|| "custom".to_string());

        let quick_line = format!(
            "{} chat  {}  {}  {}  {}  {}  {}  {}  {} autocomplete",
            t.bold("Type"),
            t.dim("·"),
            t.cyan("/agents"),
            t.dim("·"),
            t.cyan("/agent tree"),
            t.dim("·"),
            t.cyan("/stats"),
            t.dim("·"),
            t.cyan("Tab")
        );

        t.card(
            "Yggdryl",
            "Live Auto-Adaptive Engine / Agents / Models Shell",
            &[
                ("Agent", agent_line),
                ("URI", t.dim(&ctx.uri.to_string())),
                ("Model", format!("{}  {}", t.bold(&ctx.model_id), cached_tag)),
                ("Goal", goal_line),
                ("Hardware", hw_line),
                ("Start", quick_line),
            ],
        )
    }

    /// Processes a single line (slash command or chat prompt).
    pub async fn handle_line(
        &self,
        input: &str,
        stream: Option<StreamCallback>,
    ) -> Result<ShellOutput> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Ok(ShellOutput {
                text: String::new(),
                footer: None,
                should_exit: false,
            });
        }

        if let Some(cmd) = parse_command(trimmed) {
            return self.execute_command(cmd, stream).await;
        }

        self.run_chat_turn(trimmed, stream).await
    }

    async fn run_chat_turn(
        &self,
        prompt: &str,
        stream: Option<StreamCallback>,
    ) -> Result<ShellOutput> {
        if let Ok(mut last) = self.last_prompt.write() {
            *last = Some(prompt.to_string());
        }

        let active = self.active_agent();
        let resp = match stream {
            Some(cb) => active.respond_stream(prompt, cb).await?,
            None => active.respond(prompt).await?,
        };

        self.persist_active_agent().await;

        let cache_tag = if resp.cached { " · cached" } else { "" };
        let tps = if resp.latency_ms > 0 && resp.usage.completion_tokens > 0 {
            format!(
                " · {:.1} tok/s",
                resp.usage.completion_tokens as f64 / (resp.latency_ms as f64 / 1000.0)
            )
        } else {
            String::new()
        };
        let footer = format!(
            "[{} · {} · {} · {}+{} tok · {}{}{}]",
            active.name(),
            resp.model_id,
            resp.target,
            resp.usage.prompt_tokens,
            resp.usage.completion_tokens,
            format_duration_ms(resp.latency_ms),
            tps,
            cache_tag
        );

        Ok(ShellOutput {
            text: resp.content,
            footer: Some(footer),
            should_exit: false,
        })
    }

    fn is_model_cached(&self, spec: &yggdryl::model::ModelSpec) -> bool {
        if spec.location.is_remote_endpoint() {
            return false;
        }
        if let yggdryl::model::ModelLocation::Local { weights_path, .. } = &spec.location {
            return weights_path.exists();
        }
        match spec.location.to_uri("us-east-1") {
            Ok(key) => matches!(self.cache.get(&key), Ok(Some(_))),
            Err(_) => false,
        }
    }

    fn is_project_tuned(&self, spec: &yggdryl::model::ModelSpec) -> bool {
        matches!(spec.location, yggdryl::model::ModelLocation::Local { .. })
            && (spec.id.starts_with("yggdryl-local")
                || SelfImprover::load_manifest(&spec.id)
                    .and_then(|m| m.project_system_prompt)
                    .is_some())
    }

    fn model_cache_badge(&self, model_id: &str) -> String {
        let t = &self.theme;
        let Ok(model) = self.registry.get(model_id) else {
            return t.dim("custom");
        };
        let spec = model.spec();
        if spec.location.is_remote_endpoint() {
            return t.magenta("☁ cloud");
        }
        if self.is_project_tuned(spec) {
            return t.bold_cyan("⚡ tuned");
        }
        if self.is_model_cached(spec) {
            t.green("✓ cached")
        } else {
            t.dim("↓ downloads on first use")
        }
    }

    /// Returns registered models sorted ergonomically:
    /// 0. Pre-integrated project-tuned local models (`yggdryl-local-*`)
    /// 1. Cached local models (ready instantly)
    /// 2. Uncached local models (ascending memory footprint)
    /// 3. Remote cloud endpoints (alphabetical)
    fn ordered_models(&self) -> Vec<yggdryl::model::ModelSpec> {
        let mut specs = self.registry.list();
        specs.sort_by(|a, b| {
            let rank = |s: &yggdryl::model::ModelSpec| -> (u8, u64) {
                if self.is_project_tuned(s) {
                    (0, s.estimated_memory_bytes())
                } else if s.location.is_remote_endpoint() {
                    (3, u64::MAX)
                } else if self.is_model_cached(s) {
                    (1, s.estimated_memory_bytes())
                } else {
                    (2, s.estimated_memory_bytes())
                }
            };
            rank(a).cmp(&rank(b)).then_with(|| a.id.cmp(&b.id))
        });
        specs
    }

    /// Resolves a user's model input by exact ID, 1-based index from `/models`, or unique prefix/substring.
    fn resolve_model_query(&self, query: &str) -> std::result::Result<String, String> {
        let q = query.trim();
        let specs = self.ordered_models();

        // 1. Exact ID match (case-insensitive)
        if let Some(exact) = specs.iter().find(|s| s.id.eq_ignore_ascii_case(q)) {
            return Ok(exact.id.clone());
        }

        // 2. 1-based index from `/models` (e.g. `/model 1`)
        if let Ok(idx) = q.parse::<usize>() {
            if idx >= 1 && idx <= specs.len() {
                return Ok(specs[idx - 1].id.clone());
            }
            return Err(format!(
                "Model number #{idx} is out of range (1..={}). Run /models to see numbered models.",
                specs.len()
            ));
        }

        // 3. Prefix or substring match (e.g. `/model qwen` -> `qwen2.5-0.5b-q4`)
        let lower = q.to_ascii_lowercase();
        let prefix_matches: Vec<(usize, &str)> = specs
            .iter()
            .enumerate()
            .filter(|(_, s)| s.id.to_ascii_lowercase().starts_with(&lower))
            .map(|(i, s)| (i + 1, s.id.as_str()))
            .collect();
        if prefix_matches.len() == 1 {
            return Ok(prefix_matches[0].1.to_string());
        }
        if prefix_matches.len() > 1 {
            let formatted = prefix_matches
                .iter()
                .map(|(n, id)| format!("#{n} {id}"))
                .collect::<Vec<_>>()
                .join(", ");
            return Err(format!(
                "Ambiguous model prefix '{q}'. Matches: {formatted} — pick with /model <#>."
            ));
        }

        let substr_matches: Vec<(usize, &str)> = specs
            .iter()
            .enumerate()
            .filter(|(_, s)| s.id.to_ascii_lowercase().contains(&lower))
            .map(|(i, s)| (i + 1, s.id.as_str()))
            .collect();
        if substr_matches.len() == 1 {
            return Ok(substr_matches[0].1.to_string());
        }
        if substr_matches.len() > 1 {
            let formatted = substr_matches
                .iter()
                .map(|(n, id)| format!("#{n} {id}"))
                .collect::<Vec<_>>()
                .join(", ");
            return Err(format!(
                "Multiple models match '{q}': {formatted} — pick with /model <#>."
            ));
        }

        // 4. Closest Levenshtein suggestion
        let mut best: Vec<(usize, &str)> = specs
            .iter()
            .map(|s| (levenshtein(&lower, &s.id.to_ascii_lowercase()), s.id.as_str()))
            .collect();
        best.sort_by_key(|(d, _)| *d);
        if let Some((dist, id)) = best.first() {
            if *dist <= 6 {
                return Err(format!(
                    "Unknown model '{q}'. Did you mean '{id}'? (Run /models to see all options)"
                ));
            }
        }
        Err(format!("Unknown model '{q}'. Run /models to see all registered models."))
    }

    async fn execute_command(
        &self,
        cmd: ShellCommand,
        stream: Option<StreamCallback>,
    ) -> Result<ShellOutput> {
        let t = &self.theme;
        let text = match cmd {
            ShellCommand::QuickMenu => render_quick_menu(t),

            ShellCommand::Help(topic) => render_help(t, topic.as_deref()),

            ShellCommand::Guide => self.render_guide().await,

            ShellCommand::Doctor => self.render_doctor().await,

            ShellCommand::Retry => {
                let active = self.active_agent();
                let popped = active.pop_last_turn().await;
                let prompt = popped.or_else(|| self.last_prompt.read().ok().and_then(|g| g.clone()));
                match prompt {
                    Some(prompt) => return self.run_chat_turn(&prompt, stream).await,
                    None => format!(
                        "{}\n{}",
                        t.warn("No previous prompt to retry yet."),
                        t.tip("Send any message first, then use /retry after changing /agent, /model, /goal, or /tune.")
                    ),
                }
            }

            ShellCommand::Undo => match self.active_agent().pop_last_turn().await {
                Some(prev_prompt) => {
                    self.persist_active_agent().await;
                    if let Ok(mut last) = self.last_prompt.write() {
                        *last = Some(prev_prompt.clone());
                    }
                    let preview = if prev_prompt.len() > 60 {
                        format!("{}...", &prev_prompt[..57])
                    } else {
                        prev_prompt
                    };
                    format!(
                        "{}\n{}",
                        t.ok(&format!("Removed last turn (\"{}\").", preview)),
                        t.tip("Run /retry to regenerate it, or type a new prompt.")
                    )
                }
                None => t.warn("Nothing to undo — conversation history is already empty."),
            },

            ShellCommand::Model(None) => {
                let ctx = self.active_agent().context().await;
                let badge = self.model_cache_badge(&ctx.model_id);
                let mut lines = vec![
                    t.section("Active Backing Model"),
                    t.kv("Agent", &format!("{}  ({})", t.bold(&ctx.name), t.dim(&ctx.uri.to_string()))),
                    t.kv("ID", &format!("{}  {badge}", t.bold(&ctx.model_id))),
                ];
                if let Ok(m) = self.registry.get(&ctx.model_id) {
                    let s = m.spec();
                    lines.push(t.kv("Name", &s.display_name));
                    lines.push(t.kv("Source", &s.location.source_kind().to_string()));
                    if !s.location.is_remote_endpoint() {
                        lines.push(t.kv("Memory", &format!("~{}", format_bytes(s.estimated_memory_bytes()))));
                    }
                }
                lines.push(t.tip("Run /models to browse binary models, or /agents to switch entire agents."));
                lines.join("\n")
            }

            ShellCommand::Model(Some(query)) => match self.resolve_model_query(&query) {
                Ok(resolved_id) => {
                    let active = self.active_agent();
                    let switched = active.set_model(&resolved_id).await?;
                    if let Ok(mut cfg) = self.config.write() {
                        cfg.default_model = switched.clone();
                    }
                    let badge = self.model_cache_badge(&switched);
                    let mut lines = vec![format!(
                        "{}  {badge}",
                        t.ok(&format!(
                            "Switched model for agent '{}' to '{}'",
                            active.name(),
                            t.bold(&switched)
                        ))
                    )];
                    if let Some(manifest) = SelfImprover::load_manifest(&switched) {
                        if let Some(prompt) = manifest.project_system_prompt {
                            active.set_system_prompt(prompt).await;
                            lines.push(format!(
                                "  {}",
                                t.cyan("⚡ Pre-integrated Yggdryl project knowledge activated from model metadata.")
                            ));
                        }
                    }
                    self.persist_active_agent().await;
                    if let Ok(m) = self.registry.get(&switched) {
                        if m.spec().location.is_remote_endpoint()
                            && std::env::var("AWS_ACCESS_KEY_ID").is_err()
                        {
                            lines.push(format!(
                                "  {}",
                                t.warn("AWS credentials not detected yet — set AWS_ACCESS_KEY_ID + AWS_SECRET_ACCESS_KEY to invoke cloud models (or switch back locally with /model 1).")
                            ));
                        }
                    }
                    lines.push(t.tip("Type a prompt, run /retry, or switch whole agents with /agent <#|name|uri>."));
                    lines.join("\n")
                }
                Err(msg) => t.warn(&msg),
            },

            ShellCommand::Models => {
                let active = self.active_agent().context().await.model_id;
                let specs = self.ordered_models();
                let mut lines = vec![
                    t.section(&format!("Registered Models ({})", specs.len())),
                    t.dim("   #    Model                 Source   Memory      Status     Description"),
                ];
                for (i, spec) in specs.iter().enumerate() {
                    let num = format!("{:>2}.", i + 1);
                    let marker = if spec.id == active {
                        t.bold_green("●")
                    } else {
                        t.dim("○")
                    };
                    let src_raw = spec.location.source_kind().to_string();
                    let src_short = match src_raw.as_str() {
                        "aws_bedrock" => "aws",
                        "aws_sagemaker" => "sagemaker",
                        "aws_s3" => "s3",
                        other => other,
                    };
                    let mem = if spec.location.is_remote_endpoint() {
                        "cloud".to_string()
                    } else {
                        format!("~{}", format_bytes(spec.estimated_memory_bytes()))
                    };
                    let badge = if spec.location.is_remote_endpoint() {
                        t.magenta(&format!("{:<9}", "☁ cloud"))
                    } else if self.is_project_tuned(spec) {
                        t.bold_cyan(&format!("{:<9}", "⚡ tuned"))
                    } else if self.is_model_cached(spec) {
                        t.green(&format!("{:<9}", "✓ cached"))
                    } else {
                        t.dim(&format!("{:<9}", "↓ remote"))
                    };
                    let id_col = if spec.id == active {
                        t.bold_cyan(&format!("{:<20}", spec.id))
                    } else {
                        format!("{:<20}", spec.id)
                    };
                    lines.push(format!(
                        "  {} {} {}  {}  {:<10}  {}  {}",
                        t.dim(&num),
                        marker,
                        id_col,
                        t.dim(&format!("{:<7}", src_short)),
                        mem,
                        badge,
                        t.dim(&spec.display_name)
                    ));
                }
                lines.push(t.tip("Switch anytime with /model <id|#|prefix> (e.g. /model 1 or /model qwen)."));
                lines.join("\n")
            }

            ShellCommand::Hardware => {
                if let Some(engine) = &self.engine {
                    let hw = engine.hardware_profile();
                    let used = hw.total_memory_bytes.saturating_sub(hw.available_memory_bytes);
                    let mut lines = vec![
                        t.section("Hardware Profile"),
                        t.kv("OS / Arch", &format!("{}/{}", hw.os, hw.arch)),
                        t.kv(
                            "CPU",
                            &format!(
                                "{} ({} physical / {} logical cores)",
                                hw.cpu_brand, hw.physical_cores, hw.logical_cores
                            ),
                        ),
                        t.kv(
                            "RAM",
                            &format!(
                                "{} free / {} total  [{}]",
                                format_bytes(hw.available_memory_bytes),
                                format_bytes(hw.total_memory_bytes),
                                t.bar(used, hw.total_memory_bytes, 14)
                            ),
                        ),
                        t.kv("Accelerator", &hw.accelerator.to_string()),
                        t.kv("Tier", &t.bold_cyan(&hw.tier.to_string())),
                    ];
                    let aws_ready = std::env::var("AWS_ACCESS_KEY_ID").is_ok();
                    if let Some(rec) = self.registry.recommend_for_hardware(&hw, 0.25, aws_ready) {
                        lines.push(t.kv("Recommended", &t.green(&rec.id)));
                    }
                    lines.join("\n")
                } else {
                    "Hardware telemetry requires generic Engine.".to_string()
                }
            }

            ShellCommand::Backends => {
                if let Some(engine) = &self.engine {
                    let snaps = engine.live_snapshots().await;
                    let mut lines = vec![t.section("Live Backend Pool")];
                    for s in snaps {
                        let lat = s
                            .ema_latency_ms
                            .map(|v| format_duration_ms(v.round() as u64))
                            .unwrap_or_else(|| "—".to_string());
                        let tps = s
                            .ema_tokens_per_sec
                            .map(|v| format!("{v:.1} tok/s"))
                            .unwrap_or_else(|| "—".to_string());
                        let warm = if s.warm_models.is_empty() {
                            "cold".to_string()
                        } else {
                            s.warm_models.join(", ")
                        };
                        let health = if s.in_cooldown {
                            t.yellow("cooldown")
                        } else if format!("{:?}", s.status).starts_with("Ready") {
                            t.green("ready")
                        } else {
                            t.dim(&format!("{:?}", s.status))
                        };
                        lines.push(format!(
                            "  {} {:<10} ({:<5})  {}  reqs={:<3}  lat={:<6}  speed={:<10}  warm={}",
                            t.cyan("•"),
                            t.bold(&s.name),
                            s.kind,
                            health,
                            s.total_requests,
                            lat,
                            tps,
                            t.dim(&warm)
                        ));
                    }
                    if let Some(last) = engine.last_placement() {
                        lines.push(t.kv("Last Route", &last.rationale));
                    }
                    lines.push(t.tip("Change live routing priority anytime with /goal <objective>."));
                    lines.join("\n")
                } else {
                    "Backend pool telemetry requires generic Engine.".to_string()
                }
            }

            ShellCommand::Cache { clear } => {
                if clear {
                    let removed = self.cache.clear(false)?;
                    if let Some(engine) = &self.engine {
                        engine.response_cache().clear();
                    }
                    t.ok(&format!(
                        "Cleared {removed} unpinned disk cache artifact(s) and response cache."
                    ))
                } else {
                    let d = self.cache.stats()?;
                    let mut lines = vec![
                        t.section("Disk & Response Cache"),
                        t.kv("Disk Files", &format!("{} entries", d.entry_count)),
                        t.kv(
                            "Disk Usage",
                            &format!(
                                "{} / {}  [{}]",
                                format_bytes(d.total_bytes),
                                format_bytes(d.max_bytes),
                                t.bar(d.total_bytes, d.max_bytes, 14)
                            ),
                        ),
                        t.kv(
                            "Disk Hits",
                            &format!(
                                "{} hits / {} misses ({:.0}% hit rate, {} evictions)",
                                d.hits,
                                d.misses,
                                d.hit_rate() * 100.0,
                                d.evictions
                            ),
                        ),
                    ];
                    if let Some(engine) = &self.engine {
                        let r = engine.response_cache().stats();
                        lines.push(t.kv(
                            "Resp Cache",
                            &format!(
                                "{}/{} entries · {} hits / {} misses · {} tokens saved",
                                r.entries, r.capacity, r.hits, r.misses, r.tokens_saved
                            ),
                        ));
                    }
                    lines.push(t.tip("Free space anytime with /cache clear."));
                    lines.join("\n")
                }
            }

            ShellCommand::Memory { compact } => {
                if let Some(mem) = self.active_memory() {
                    if compact {
                        let rep = mem.compact_async().await?;
                        [
                            t.section("Arrow IPC AI Memory Compacted"),
                            t.kv(
                                "Records",
                                &format!(
                                    "{} -> {} (dedup={}, condensed={})",
                                    rep.records_before,
                                    rep.records_after,
                                    rep.deduplicated,
                                    rep.condensed
                                ),
                            ),
                            t.kv("Archived", &format!("{} moved to DRAM", rep.archived_to_dram)),
                            t.kv("IPC Size", &format_bytes(rep.arrow_bytes_written as u64)),
                        ]
                        .join("\n")
                    } else {
                        let s = mem.stats();
                        let cats = if s.by_category.is_empty() {
                            "none yet".to_string()
                        } else {
                            s.by_category
                                .iter()
                                .map(|(k, v)| format!("{k}={v}"))
                                .collect::<Vec<_>>()
                                .join(" · ")
                        };
                        [
                            t.section("Arrow IPC AI Memory"),
                            t.kv("Storage URI", &s.storage_uri.to_string()),
                            t.kv(
                                "Records",
                                &format!("{} (~{} tokens)", s.total_records, s.total_tokens),
                            ),
                            t.kv("Categories", &cats),
                            t.kv("Compactions", &s.compactions.to_string()),
                            t.kv("Arrow File", &format_bytes(s.last_arrow_bytes as u64)),
                            t.tip("Run /compact (or /memory compact) to deduplicate and condense records."),
                        ]
                        .join("\n")
                    }
                } else {
                    "Arrow IPC memory requires Runtime initialization.".to_string()
                }
            }

            ShellCommand::Dram { gc } => {
                if let Some(dram) = &self.dram {
                    if gc {
                        let rep = dram.gc().await?;
                        [
                            t.section("DRAM Garbage Collection Complete"),
                            t.kv("Expired", &rep.expired_removed.to_string()),
                            t.kv("Evicted", &rep.evicted_for_budget.to_string()),
                            t.kv("Orphans", &rep.orphans_swept.to_string()),
                            t.kv("Reclaimed", &format_bytes(rep.reclaimed_bytes)),
                        ]
                        .join("\n")
                    } else {
                        let s = dram.stats();
                        [
                            t.section("Tiered Auto-Spilling DRAM Pool"),
                            t.kv("Spill Dir", &dram.dram_dir().display().to_string()),
                            t.kv("GPU Budget", &format_bytes(s.gpu_budget_bytes)),
                            t.kv(
                                "RAM Tier",
                                &format!(
                                    "{} / {} ({} items)  [{}]",
                                    format_bytes(s.ram_used_bytes),
                                    format_bytes(s.ram_cap_bytes),
                                    s.ram_entries,
                                    t.bar(s.ram_used_bytes, s.ram_cap_bytes, 12)
                                ),
                            ),
                            t.kv(
                                "Disk DRAM",
                                &format!(
                                    "{} / {} ({} items)  [{}]",
                                    format_bytes(s.disk_used_bytes),
                                    format_bytes(s.disk_cap_bytes),
                                    s.disk_entries,
                                    t.bar(s.disk_used_bytes, s.disk_cap_bytes, 12)
                                ),
                            ),
                            t.kv(
                                "Activity",
                                &format!(
                                    "{} spills · {} promotions · {} GC runs ({} reclaimed)",
                                    s.total_spills,
                                    s.total_promotions,
                                    s.gc_runs,
                                    format_bytes(s.gc_reclaimed_bytes)
                                ),
                            ),
                            t.tip("Run /dram gc to sweep expired or orphaned spilled blobs."),
                        ]
                        .join("\n")
                    }
                } else {
                    "DRAM pool requires Runtime initialization.".to_string()
                }
            }

            ShellCommand::Uri(None) => [
                t.warn("Provide a URI, URL, URN, ARN, or local path to inspect."),
                t.tip("Examples: /uri s3a://bucket/dir//smol.gguf?b=2&a=1   or   /uri C:\\models\\smol.gguf"),
            ]
            .join("\n"),

            ShellCommand::Uri(Some(raw)) => {
                let parsed = URI::parse(&raw)?;
                let mut lines = vec![
                    t.section("URI / URL / URN Inspector"),
                    t.kv("Input", &raw),
                    t.kv("Canonical", &t.bold_cyan(&parsed.canonical_string())),
                    t.kv("Scheme", &format!("{:?} ({})", parsed.scheme_kind(), parsed.scheme())),
                    t.kv(
                        "Hash",
                        &format!("{}  (u64={:#018x})", parsed.hash_short(), parsed.hash_u64()),
                    ),
                    t.kv("Parts", &format!("{:?}", parsed.path_parts())),
                ];
                if let Some(name) = parsed.file_name() {
                    lines.push(t.kv(
                        "File",
                        &format!(
                            "{name}  (stem={}, ext={})",
                            parsed.file_stem().as_deref().unwrap_or("—"),
                            parsed.extension().as_deref().unwrap_or("—")
                        ),
                    ));
                }
                lines.push(t.kv("Cache Path", &parsed.to_cache_subpath().display().to_string()));
                if let Ok(url) = parsed.to_url() {
                    lines.push(t.kv("As URL", &url.to_string()));
                }
                if let Ok(urn) = parsed.to_urn() {
                    lines.push(t.kv("As URN", &urn.to_string()));
                }
                lines.join("\n")
            }

            ShellCommand::Experts => {
                if let Some(moe) = &self.moe {
                    let mut lines = vec![
                        t.section("Mixture-of-Experts Router"),
                        t.dim("    Category          Expert            Reqs  Latency   Quality  Preferred Models"),
                    ];
                    for snap in moe.snapshots() {
                        let models = snap.profile.preferred_models.join(", ");
                        let lat = if snap.telemetry.requests == 0 {
                            "—".to_string()
                        } else {
                            format_duration_ms(snap.telemetry.ema_latency_ms.round() as u64)
                        };
                        let qual = if snap.telemetry.requests == 0 {
                            "—".to_string()
                        } else {
                            format!("{:.2}", snap.telemetry.ema_quality)
                        };
                        lines.push(format!(
                            "  {} {}  {}  {:<4}  {:<8}  {:<7}  {}",
                            t.cyan("•"),
                            t.bold(&format!("{:<16}", snap.profile.category.as_str())),
                            t.dim(&format!("{:<16}", snap.profile.name)),
                            snap.telemetry.requests,
                            lat,
                            qual,
                            t.dim(&models)
                        ));
                    }
                    lines.join("\n")
                } else {
                    "Mixture-of-Experts router requires Runtime initialization.".to_string()
                }
            }

            ShellCommand::Agents => self.render_agents_list().await,

            ShellCommand::Agent(arg_opt) => self.handle_agent_command(arg_opt.as_deref()).await?,

            ShellCommand::Auto(arg_opt) => match arg_opt.as_deref().map(str::trim) {
                None | Some("") | Some("status") => {
                    let cur = self.active_agent().mode();
                    let detail = match cur {
                        AgentMode::Autonomous => {
                            "Autonomous — self-improving & proceeding without confirmation unless a critical safety/resource error occurs."
                        }
                        AgentMode::Guided => {
                            "Guided — challenges ambiguous/unclear inputs with proposals while silently normalizing minor typos."
                        }
                    };
                    [
                        t.section("Agent Autonomy Mode"),
                        t.kv("Active", &t.bold_cyan(&cur.to_string())),
                        t.kv("Behavior", detail),
                        t.tip("Toggle anytime with /auto on (autonomous) or /auto off (guided)."),
                    ]
                    .join("\n")
                }
                Some(raw) => match raw.to_ascii_lowercase().as_str() {
                    "on" | "true" | "1" | "auto" | "autonomous" | "enable" => {
                        self.active_agent().set_mode(AgentMode::Autonomous);
                        if let Some(mgr) = &self.agents {
                            mgr.set_mode(AgentMode::Autonomous);
                        }
                        self.persist_active_agent().await;
                        format!(
                            "{}\n{}",
                            t.ok("Autonomous mode ENABLED — self-improving & executing freely (critical-only escalations)."),
                            t.tip("Switch back anytime with /auto off.")
                        )
                    }
                    "off" | "false" | "0" | "guided" | "disable" | "manual" => {
                        self.active_agent().set_mode(AgentMode::Guided);
                        if let Some(mgr) = &self.agents {
                            mgr.set_mode(AgentMode::Guided);
                        }
                        self.persist_active_agent().await;
                        format!(
                            "{}\n{}",
                            t.ok("Guided mode ENABLED — self-critic challenges ambiguous inputs and proposes clarifications."),
                            t.tip("Enable full autonomy anytime with /auto on.")
                        )
                    }
                    other => t.warn(&format!(
                        "Unknown /auto option '{other}'. Use: /auto [on | off]"
                    )),
                },
            },

            ShellCommand::Stats => self.render_stats().await,

            ShellCommand::Reflections(limit) => self.render_reflections(limit.unwrap_or(14)),

            ShellCommand::Consolidate(base_opt) => {
                let Some(mgr) = &self.agents else {
                    return Ok(ShellOutput {
                        text: "AgentManager requires Runtime initialization.".to_string(),
                        footer: None,
                        should_exit: false,
                    });
                };
                let base_id = match base_opt {
                    Some(q) => match self.resolve_model_query(&q) {
                        Ok(resolved) => resolved,
                        Err(msg) => {
                            return Ok(ShellOutput {
                                text: t.warn(&msg),
                                footer: None,
                                should_exit: false,
                            });
                        }
                    },
                    None => "smollm2-135m-q4".to_string(),
                };
                let mut ref_cfg = self.resolve_refinement_config(None, true)?;
                ref_cfg.embed_project_knowledge = true;
                ref_cfg.write_runnable_gguf = true;

                let active = mgr.active();
                let rep = mgr.consolidate_to_model(&active, &base_id, &ref_cfg).await?;
                if let Some(manifest) = SelfImprover::load_manifest(&rep.refinement.refined_model_id) {
                    if let Some(prompt) = manifest.project_system_prompt {
                        active.set_system_prompt(prompt).await;
                    }
                }
                if let Ok(mut cfg) = self.config.write() {
                    cfg.default_model = rep.refinement.refined_model_id.clone();
                }
                let _ = active.save().await;

                let mut lines = vec![
                    t.section("Agent Memory -> Model Consolidation Complete"),
                    t.kv("Agent", &format!("{}  ({})", t.bold(active.name()), t.dim(&active.uri().to_string()))),
                    t.kv(
                        "Refined Model",
                        &format!(
                            "{}  {}",
                            t.bold(&rep.refinement.refined_model_id),
                            t.bold_cyan("⚡ active")
                        ),
                    ),
                    t.kv(
                        "GGUF Shrink",
                        &format!(
                            "{} -> {} ({})",
                            format_bytes(rep.refinement.original_gguf_bytes),
                            format_bytes(rep.refinement.rewritten_gguf_bytes),
                            t.bold_green(&format!("{:.2}x", rep.refinement.gguf_shrink_ratio))
                        ),
                    ),
                    t.kv(
                        "Fidelity",
                        &format!(
                            "cosine={:.4} · sparsity={:.1}% · {} corrections absorbed",
                            rep.refinement.mean_cosine_similarity,
                            rep.refinement.mean_sparsity * 100.0,
                            rep.corrections_absorbed
                        ),
                    ),
                    t.kv(
                        "Arrow Purged",
                        &format!(
                            "{} -> {} records ({} IPC on disk)",
                            rep.records_before,
                            rep.records_after,
                            format_bytes(rep.memory_bytes_after)
                        ),
                    ),
                    t.tip("Heavy Arrow context compacted & distilled into model weights. Run /agent tree or /benchmark to inspect."),
                ];
                if let Some(gguf) = &rep.refinement.gguf_url {
                    lines.insert(3, t.kv("GGUF URL", &t.dim(gguf)));
                }
                lines.join("\n")
            }

            ShellCommand::Benchmark {
                base_model,
                refined_model,
            } => {
                let Some(improver) = &self.improver else {
                    return Ok(ShellOutput {
                        text: "SelfImprover requires Runtime initialization.".to_string(),
                        footer: None,
                        should_exit: false,
                    });
                };
                let Some(engine) = &self.engine else {
                    return Ok(ShellOutput {
                        text: "Live Engine required for /benchmark.".to_string(),
                        footer: None,
                        should_exit: false,
                    });
                };

                let base_id = match base_model {
                    Some(q) => match self.resolve_model_query(&q) {
                        Ok(r) => r,
                        Err(msg) => {
                            return Ok(ShellOutput {
                                text: t.warn(&msg),
                                footer: None,
                                should_exit: false,
                            });
                        }
                    },
                    None => "smollm2-135m-q4".to_string(),
                };
                let refined_id = match refined_model {
                    Some(q) => match self.resolve_model_query(&q) {
                        Ok(r) => r,
                        Err(msg) => {
                            return Ok(ShellOutput {
                                text: t.warn(&msg),
                                footer: None,
                                should_exit: false,
                            });
                        }
                    },
                    None => {
                        if self.registry.get(PROJECT_MODEL_ID).is_ok() {
                            PROJECT_MODEL_ID.to_string()
                        } else {
                            return Ok(ShellOutput {
                                text: format!(
                                    "{}\n{}",
                                    t.warn(&format!("Refined model '{PROJECT_MODEL_ID}' not built yet.")),
                                    t.tip("Run /finetune first to build yggdryl-local-q4, then re-run /benchmark.")
                                ),
                                footer: None,
                                should_exit: false,
                            });
                        }
                    }
                };

                let dyn_engine: Arc<dyn BaseEngine> = Arc::clone(engine) as Arc<dyn BaseEngine>;
                let cases = SelfImprover::default_benchmark_cases();
                let report = improver
                    .benchmark_models(&dyn_engine, &base_id, &refined_id, &cases)
                    .await?;
                self.render_benchmark_report(&report)
            }

            ShellCommand::FineTune { base_model, preset } => {
                let Some(improver) = &self.improver else {
                    return Ok(ShellOutput {
                        text: "SelfImprover requires Runtime initialization.".to_string(),
                        footer: None,
                        should_exit: false,
                    });
                };
                let Some(source) = &self.source else {
                    return Ok(ShellOutput {
                        text: "SourceRouter required for /finetune.".to_string(),
                        footer: None,
                        should_exit: false,
                    });
                };

                let base_id = match base_model {
                    Some(q) => match self.resolve_model_query(&q) {
                        Ok(resolved) => resolved,
                        Err(msg) => {
                            return Ok(ShellOutput {
                                text: t.warn(&msg),
                                footer: None,
                                should_exit: false,
                            });
                        }
                    },
                    None => {
                        let current = self.active_agent().context().await.model_id;
                        if current.starts_with("yggdryl-local") {
                            "smollm2-135m-q4".to_string()
                        } else {
                            current
                        }
                    }
                };

                let mut ref_cfg = self.resolve_refinement_config(preset.as_deref(), true)?;
                ref_cfg.embed_project_knowledge = true;
                ref_cfg.write_runnable_gguf = true;

                let model = self.registry.get(&base_id)?;
                let artifact = source.resolve_any(model.spec(), None).await?;
                let rep = improver
                    .build_project_local_model(&artifact, &ref_cfg, self.moe.as_deref())
                    .await?;

                if let Some(mgr) = &self.agents {
                    let _ = mgr.ensure_default_model_agents();
                }
                let active = self.active_agent();
                let _ = active.set_model(&rep.refined_model_id).await;
                if let Some(manifest) = SelfImprover::load_manifest(&rep.refined_model_id) {
                    if let Some(prompt) = manifest.project_system_prompt {
                        active.set_system_prompt(prompt).await;
                    }
                }
                if let Ok(mut cfg) = self.config.write() {
                    cfg.default_model = rep.refined_model_id.clone();
                    cfg.refinement = ref_cfg;
                }
                self.persist_active_agent().await;

                self.render_refinement_report(
                    "Project Fine-Tuned Local Model Ready & Active",
                    &rep,
                    true,
                )
            }

            ShellCommand::Improve {
                model_id,
                preset,
                target_url,
            } => {
                let Some(improver) = &self.improver else {
                    return Ok(ShellOutput {
                        text: "SelfImprover requires Runtime initialization.".to_string(),
                        footer: None,
                        should_exit: false,
                    });
                };
                let Some(source) = &self.source else {
                    return Ok(ShellOutput {
                        text: "SourceRouter required for /improve.".to_string(),
                        footer: None,
                        should_exit: false,
                    });
                };
                let id = match model_id {
                    Some(q) => match self.resolve_model_query(&q) {
                        Ok(resolved) => resolved,
                        Err(msg) => {
                            return Ok(ShellOutput {
                                text: t.warn(&msg),
                                footer: None,
                                should_exit: false,
                            });
                        }
                    },
                    None => self.active_agent().context().await.model_id,
                };
                let ref_cfg = self.resolve_refinement_config(preset.as_deref(), false)?;
                let model = self.registry.get(&id)?;
                let artifact = source.resolve_any(model.spec(), None).await?;
                let weights_path = artifact.weights_path.ok_or_else(|| {
                    Error::Engine(format!("model '{id}' has no local weight artifact to refine"))
                })?;
                let src_url = URL::from_local_path(&weights_path);
                let target_id = format!("{id}-refined");
                let dst_arrow = match target_url {
                    Some(ref u) => URL::parse(u)?,
                    None => SelfImprover::default_refined_url(&id),
                };

                let rep = if ref_cfg.write_runnable_gguf && dst_arrow.as_lrl().is_some() {
                    let dst_gguf = dst_arrow
                        .clone()
                        .with_extension(Some("gguf"))
                        .ok()
                        .and_then(|u| u.to_url().ok())
                        .unwrap_or_else(|| SelfImprover::default_gguf_url(&target_id));
                    improver
                        .rewrite_and_shrink_gguf(
                            &id,
                            &target_id,
                            &src_url,
                            artifact.tokenizer_path.as_deref(),
                            &dst_gguf,
                            &dst_arrow,
                            Some(model.spec()),
                            &ref_cfg,
                            self.moe.as_deref(),
                        )
                        .await?
                } else {
                    improver
                        .refine_gguf_model(&id, &src_url, &dst_arrow, &ref_cfg)
                        .await?
                };
                if let Some(mgr) = &self.agents {
                    let _ = mgr.ensure_default_model_agents();
                }

                self.render_refinement_report(
                    "Model Rewrite & Shrink Complete",
                    &rep,
                    false,
                )
            }

            ShellCommand::Config(arg_opt) => self.handle_config_command(arg_opt.as_deref()).await?,

            ShellCommand::Goal(goal_opt) => {
                if let Some(engine) = &self.engine {
                    if let Some(goal) = goal_opt {
                        engine.set_goal(goal);
                        if let Ok(mut cfg) = self.config.write() {
                            cfg.scheduler.goal = goal;
                        }
                        format!(
                            "{}\n{}",
                            t.ok(&format!("Live optimization goal set to '{}'", t.bold_cyan(&goal.to_string()))),
                            t.tip("Run /backends to inspect pool ranking or /config save to persist.")
                        )
                    } else {
                        [
                            t.section("Live Optimization Goal"),
                            t.kv("Active", &t.bold_cyan(&engine.goal().to_string())),
                            t.kv("Options", "balanced · low_latency · low_cost · max_quality"),
                            t.tip("Change anytime with /goal <objective> (Tab autocompletes)."),
                        ]
                        .join("\n")
                    }
                } else {
                    "Optimization goal control requires generic Engine.".to_string()
                }
            }

            ShellCommand::System(prompt_opt) => {
                let active = self.active_agent();
                if let Some(prompt) = prompt_opt {
                    active.set_system_prompt(prompt).await;
                    self.persist_active_agent().await;
                    t.ok(&format!("System prompt updated for agent '{}'.", active.name()))
                } else {
                    let ctx = active.context().await;
                    format!("{}\n  {}", t.section("System Prompt"), ctx.system_prompt)
                }
            }

            ShellCommand::Tune(arg_opt) => {
                let active = self.active_agent();
                let mut cfg = active.generation_config();
                match arg_opt.as_deref().map(str::trim) {
                    None => [
                        t.section("Live Generation Settings"),
                        t.kv("Temperature", &format!("{:.2}", cfg.temperature)),
                        t.kv("Max Tokens", &cfg.max_tokens.to_string()),
                        t.kv("Top-P", &format!("{:.2}", cfg.top_p)),
                        t.kv("Repeat Pen", &format!("{:.2}", cfg.repeat_penalty)),
                        t.tip("Presets: /tune precise | balanced | creative | reset · or /tune temp 0.2 | /tune tokens 512"),
                    ]
                    .join("\n"),
                    Some(raw) => {
                        let mut toks = raw.split_whitespace();
                        let sub = toks.next().unwrap_or("").to_ascii_lowercase();
                        let val = toks.next();
                        match sub.as_str() {
                            "precise" | "deterministic" | "code" => {
                                cfg.temperature = 0.1;
                                cfg.top_p = 0.9;
                                active.set_generation_config(cfg.clone());
                                t.ok(&format!(
                                    "Applied 'precise' preset (temp={:.2}, top_p={:.2}, max_tokens={}).",
                                    cfg.temperature, cfg.top_p, cfg.max_tokens
                                ))
                            }
                            "balanced" | "default" | "reset" => {
                                let fresh = yggdryl::llm::GenerationConfig::default();
                                active.set_generation_config(fresh.clone());
                                t.ok(&format!(
                                    "Reset generation settings to balanced defaults (temp={:.2}, top_p={:.2}, max_tokens={}).",
                                    fresh.temperature, fresh.top_p, fresh.max_tokens
                                ))
                            }
                            "creative" | "brainstorm" => {
                                cfg.temperature = 0.9;
                                cfg.top_p = 0.95;
                                active.set_generation_config(cfg.clone());
                                t.ok(&format!(
                                    "Applied 'creative' preset (temp={:.2}, top_p={:.2}, max_tokens={}).",
                                    cfg.temperature, cfg.top_p, cfg.max_tokens
                                ))
                            }
                            "temp" | "temperature" => match val.and_then(|v| v.parse::<f64>().ok()) {
                                Some(temp) => {
                                    cfg.temperature = temp;
                                    let clamped = cfg.sanitized();
                                    active.set_generation_config(clamped.clone());
                                    t.ok(&format!("Temperature set to {:.2}.", clamped.temperature))
                                }
                                None => t.warn("Usage: /tune temp <0.0..2.0>  (e.g. /tune temp 0.2)"),
                            },
                            "tokens" | "max_tokens" | "len" => match val.and_then(|v| v.parse::<usize>().ok()) {
                                Some(toks_n) => {
                                    cfg.max_tokens = toks_n;
                                    let clamped = cfg.sanitized();
                                    active.set_generation_config(clamped.clone());
                                    t.ok(&format!("Max tokens set to {}.", clamped.max_tokens))
                                }
                                None => t.warn("Usage: /tune tokens <n>  (e.g. /tune tokens 512)"),
                            },
                            other => t.warn(&format!(
                                "Unknown /tune option '{other}'. Try: precise, balanced, creative, temp <0..2>, tokens <n>, or reset."
                            )),
                        }
                    }
                }
            }

            ShellCommand::History => {
                let hist = self.active_agent().history().await;
                if hist.is_empty() {
                    format!(
                        "{}\n{}",
                        t.dim("Conversation history is empty."),
                        t.tip("Type any message to start chatting.")
                    )
                } else {
                    let mut lines = vec![t.section(&format!("Conversation History ({} msgs)", hist.len()))];
                    for (i, m) in hist.iter().enumerate() {
                        let role_tag = match m.role.to_string().as_str() {
                            "user" => t.bold_green("you"),
                            "assistant" => t.bold_cyan("yggdryl"),
                            other => t.dim(other),
                        };
                        lines.push(format!("  {} {}  {}", t.dim(&format!("[{}]", i + 1)), role_tag, m.content));
                    }
                    lines.join("\n")
                }
            }

            ShellCommand::Clear => {
                self.active_agent().clear_history().await;
                self.persist_active_agent().await;
                t.ok("Conversation history cleared. Ready for a fresh topic.")
            }

            ShellCommand::Tools => {
                let tools = self.active_agent().available_tools();
                if tools.is_empty() {
                    "No tools registered.".to_string()
                } else {
                    let mut lines = vec![t.section(&format!("Autonomous Agent Tools ({})", tools.len()))];
                    for (name, desc) in tools {
                        lines.push(format!("  {} {:<16} {}", t.cyan("•"), t.bold(&name), desc));
                    }
                    lines.join("\n")
                }
            }

            ShellCommand::Status => {
                let active = self.active_agent();
                let ctx = active.context().await;
                let mut lines = vec![
                    t.section("Agent & Engine Status"),
                    t.kv(
                        "Agent",
                        &format!(
                            "{} [{}]  (mode: {} · {} nested inner)",
                            t.bold(&ctx.name),
                            t.dim(&ctx.kind.to_string()),
                            t.cyan(&active.mode().to_string()),
                            ctx.child_count
                        ),
                    ),
                    t.kv("Agent URI", &t.dim(&ctx.uri.to_string())),
                    t.kv("Model", &format!("{}  {}", t.bold(&ctx.model_id), self.model_cache_badge(&ctx.model_id))),
                    t.kv(
                        "Context",
                        &format!(
                            "{} msgs · ~{}/{} tok  [{}]",
                            ctx.message_count,
                            ctx.estimated_tokens,
                            ctx.max_context_tokens,
                            t.bar(ctx.estimated_tokens as u64, ctx.max_context_tokens as u64, 12)
                        ),
                    ),
                ];
                if let Some(engine) = &self.engine {
                    let m = engine.metrics();
                    lines.push(t.kv("Goal", &t.cyan(&engine.goal().to_string())));
                    lines.push(t.kv(
                        "Requests",
                        &format!(
                            "{} total ({} local · {} cloud · {} cache hits)",
                            m.total_requests, m.local_requests, m.remote_requests, m.cache_hits
                        ),
                    ));
                    lines.push(t.kv("Tokens Gen", &m.total_tokens_generated.to_string()));
                }
                let st = active.stats();
                lines.push(t.kv(
                    "Sim Savings",
                    &format!(
                        "actual ${:.4} · saved ${:.4} vs Haiku · ${:.4} vs Sonnet",
                        st.actual_cost_usd,
                        st.saved_vs_haiku_usd(),
                        st.saved_vs_sonnet_usd()
                    ),
                ));
                lines.push(t.tip("Run /agents to switch/fork agents, /agent tree for nested hierarchy, or /stats for pricing."));
                lines.join("\n")
            }

            ShellCommand::Exit => {
                self.persist_active_agent().await;
                return Ok(ShellOutput {
                    text: t.dim("Goodbye — active agent saved.").to_string(),
                    footer: None,
                    should_exit: true,
                });
            }

            ShellCommand::Unknown(msg) => t.warn(&msg),
        };

        Ok(ShellOutput {
            text,
            footer: None,
            should_exit: false,
        })
    }

    async fn render_agents_list(&self) -> String {
        let t = &self.theme;
        let Some(mgr) = &self.agents else {
            let ctx = self.active_agent().context().await;
            return [
                t.section("Active Agent (Standalone Mode)"),
                t.kv("Agent", &format!("{}  ({})", t.bold(&ctx.name), t.dim(&ctx.uri.to_string()))),
                t.kv("Model", &ctx.model_id),
            ]
            .join("\n");
        };
        let _ = mgr.active().save().await;
        let list = mgr.list_agents().await;
        let mut lines = vec![
            t.section(&format!("Unified Agents ({} available)", list.len())),
            t.dim("   #    Agent                Kind      Model                Msgs  Mem  Inner  URI"),
        ];
        for (i, a) in list.iter().enumerate() {
            let num = format!("{:>2}.", i + 1);
            let marker = if a.is_active {
                t.bold_green("●")
            } else {
                t.dim("○")
            };
            let name_col = if a.is_active {
                t.bold_cyan(&format!("{:<19}", truncate_str(&a.name, 19)))
            } else {
                format!("{:<19}", truncate_str(&a.name, 19))
            };
            let kind_badge = match a.kind {
                AgentKind::Template => t.magenta(&format!("{:<8}", "template")),
                AgentKind::Custom => t.bold_green(&format!("{:<8}", "agent")),
                AgentKind::ModelDefault if a.is_project_tuned => {
                    t.bold_cyan(&format!("{:<8}", "⚡ tuned"))
                }
                AgentKind::ModelDefault if a.is_remote_cloud => {
                    t.magenta(&format!("{:<8}", "☁ cloud"))
                }
                AgentKind::ModelDefault => t.dim(&format!("{:<8}", "raw")),
                AgentKind::Specialist => t.cyan(&format!("{:<8}", "inner")),
            };
            lines.push(format!(
                "  {} {} {}  {}  {:<19}  {:<4}  {:<3}  {:<5}  {}",
                t.dim(&num),
                marker,
                name_col,
                kind_badge,
                truncate_str(&a.model_id, 19),
                a.message_count,
                a.memory_records,
                a.child_count,
                t.dim(&truncate_str(&a.uri, 42))
            ));
        }
        lines.push(t.tip(
            "Switch: /agent <#|name|uri>  ·  New: /agent new <name>  ·  Fork/Template: /agent fork <name>  ·  Tree: /agent tree",
        ));
        lines.join("\n")
    }

    async fn handle_agent_command(&self, arg: Option<&str>) -> Result<String> {
        let t = &self.theme;
        let Some(mgr) = &self.agents else {
            let ctx = self.active_agent().context().await;
            return Ok([
                t.section("Active Agent"),
                t.kv("Name", &t.bold(&ctx.name)),
                t.kv("URI", &ctx.uri.to_string()),
                t.kv("Model", &ctx.model_id),
            ]
            .join("\n"));
        };

        let trimmed = arg.unwrap_or("").trim();
        let active = mgr.active();
        let ctx = active.context().await;

        if trimmed.is_empty()
            || trimmed.eq_ignore_ascii_case("show")
            || trimmed.eq_ignore_ascii_case("info")
        {
            let mem_uri = active
                .memory_uri()
                .map(|u| u.to_string())
                .unwrap_or_else(|_| "—".to_string());
            let mem_recs = active
                .memory_store()
                .map(|m| m.stats().total_records)
                .unwrap_or(0);
            return Ok([
                t.section("Active Unified Agent"),
                t.kv(
                    "Name",
                    &format!("{}  [{}]", t.bold(&ctx.name), t.cyan(&ctx.kind.to_string())),
                ),
                t.kv("URI", &t.bold_cyan(&ctx.uri.to_string())),
                t.kv("Model", &format!("{}  {}", t.bold(&ctx.model_id), self.model_cache_badge(&ctx.model_id))),
                t.kv("Mode", &active.mode().to_string()),
                t.kv("History", &format!("{} messages (~{} tokens)", ctx.message_count, ctx.estimated_tokens)),
                t.kv("Arrow Mem", &format!("{mem_recs} records  ({})", t.dim(&mem_uri))),
                t.kv(
                    "Inner Tree",
                    &format!(
                        "{} direct children ({} total agents, depth {})",
                        ctx.child_count,
                        active.total_agent_count(),
                        active.max_depth()
                    ),
                ),
                t.tip("Switch: /agent <#|name|uri> | /agent new <name> | /agent fork <name> | /agent tree | /agent child ... | /agent delegate <task>"),
            ]
            .join("\n"));
        }

        let mut parts = trimmed.splitn(2, char::is_whitespace);
        let sub = parts.next().unwrap_or("").to_ascii_lowercase();
        let rest = parts.next().map(str::trim).unwrap_or("");

        match sub.as_str() {
            "list" | "ls" => Ok(self.render_agents_list().await),

            "new" | "create" => {
                let mut toks = rest.split_whitespace();
                let name_or_uri = toks.next().unwrap_or("");
                let model_opt = toks.next();
                let resolved_model = match model_opt {
                    Some(q) => Some(self.resolve_model_query(q).map_err(Error::Agent)?),
                    None => None,
                };
                let _ = active.save().await;
                let created = mgr
                    .create_agent(
                        name_or_uri,
                        resolved_model.as_deref(),
                        None,
                        AgentKind::Custom,
                    )
                    .await?;
                mgr.set_active(&created.uri().canonical_string())?;
                Ok(format!(
                    "{}\n{}\n{}",
                    t.ok(&format!(
                        "Created & activated agent '{}' (model: {}).",
                        t.bold(created.name()),
                        t.cyan(&created.context().await.model_id)
                    )),
                    t.kv("URI", &t.dim(&created.uri().to_string())),
                    t.tip("Previous agent saved automatically. Switch anytime with /agents or /agent <#|name>.")
                ))
            }

            "fork" | "copy" | "clone" => {
                let mut toks = rest.split_whitespace();
                let Some(dest) = toks.next() else {
                    return Ok(t.warn(
                        "Usage: /agent fork <new_name|uri> [source_agent]  (copies history, prebuilt Arrow memory & inner tree)",
                    ));
                };
                let source = toks.next();
                let _ = active.save().await;
                let forked = mgr.fork_agent(source, dest, AgentKind::Custom).await?;
                mgr.set_active(&forked.uri().canonical_string())?;
                let fctx = forked.context().await;
                let mem_recs = forked
                    .memory_store()
                    .map(|m| m.stats().total_records)
                    .unwrap_or(0);
                Ok(format!(
                    "{}\n{}\n{}",
                    t.ok(&format!(
                        "Forked & activated agent '{}' ({} msgs, {} Arrow memory records, {} nested inner).",
                        t.bold(&fctx.name),
                        fctx.message_count,
                        mem_recs,
                        fctx.child_count
                    )),
                    t.kv("URI", &t.dim(&fctx.uri.to_string())),
                    t.tip("Original agent remains untouched — compare or switch back anytime with /agents.")
                ))
            }

            "template" | "tpl" => {
                let mut toks = rest.split_whitespace();
                let Some(dest) = toks.next() else {
                    return Ok(t.warn(
                        "Usage: /agent template <template_name|uri> [source_agent]  (saves a GC-protected reusable template)",
                    ));
                };
                let source = toks.next();
                let _ = active.save().await;
                let tpl = mgr.fork_agent(source, dest, AgentKind::Template).await?;
                Ok(format!(
                    "{}\n{}\n{}",
                    t.ok(&format!(
                        "Saved reusable template agent '{}' (protected from GC).",
                        t.bold(tpl.name())
                    )),
                    t.kv("URI", &t.dim(&tpl.uri().to_string())),
                    t.tip(&format!(
                        "Instantiate from this template anytime with /agent fork <new_name> {}.",
                        tpl.name()
                    ))
                ))
            }

            "delete" | "del" | "rm" => {
                if rest.is_empty() {
                    return Ok(t.warn("Usage: /agent delete <#|name|uri>"));
                }
                let deleted_uri = mgr.delete_agent(rest).await?;
                Ok(t.ok(&format!(
                    "Deleted agent '{}' ({}).",
                    deleted_uri.file_name().unwrap_or_else(|| rest.to_string()),
                    t.dim(&deleted_uri.to_string())
                )))
            }

            "gc" | "clean" | "prune" => {
                let rep = mgr
                    .gc_agents(DEFAULT_AGENT_IDLE_TTL_SECS, DEFAULT_MAX_CUSTOM_AGENTS)
                    .await?;
                Ok([
                    t.section("Agent Garbage Collection Complete"),
                    t.kv("Dead Empty", &rep.dead_empty_removed.to_string()),
                    t.kv("Idle Expired", &rep.expired_removed.to_string()),
                    t.kv("Cap Evicted", &rep.capped_removed.to_string()),
                    t.kv("Remaining", &format!("{} agent(s) (defaults & templates protected)", rep.remaining_agents)),
                ]
                .join("\n"))
            }

            "tree" => {
                let _ = mgr.seed_default_specialists(&active);
                let mut lines = vec![t.section(&format!(
                    "Recursive Nested Agent Tree ({} · {} agents, depth {})",
                    active.name(),
                    active.total_agent_count(),
                    active.max_depth()
                ))];
                for row in active.render_tree_lines() {
                    lines.push(format!("  {row}"));
                }
                lines.push(t.tip(
                    "Route: /agent route <prompt> · Optimize: /agent optimize · Manage inner: /agent child <list|create|update|delete>",
                ));
                Ok(lines.join("\n"))
            }

            "route" | "test" => {
                if rest.is_empty() {
                    return Ok(t.warn("Usage: /agent route <prompt>  (e.g. /agent route Fix BaseURI hash)"));
                }
                let _ = mgr.seed_default_specialists(&active);
                let route = active.route_recursive(rest);
                let target_ctx = route.target.context().await;
                let profile = route.target.profile();
                Ok([
                    t.section("Recursive Inner-Agent Route"),
                    t.kv("Prompt", rest),
                    t.kv("Path", &t.bold_cyan(&route.path_names.join(" -> "))),
                    t.kv("Target", &format!("{} ({})", t.bold(&target_ctx.name), profile.topic)),
                    t.kv("Target URI", &t.dim(&target_ctx.uri.to_string())),
                    t.kv("Domain", &format!("{} (depth={})", route.domain.as_str(), route.depth)),
                    t.kv("Model", &t.bold_green(&target_ctx.model_id)),
                    t.kv("Confidence", &format!("{:.0}%", route.confidence * 100.0)),
                    t.kv("Directive", &t.dim(&profile.compact_directive)),
                    t.tip("Delegate this task via compact @A2A with /agent delegate <prompt>."),
                ]
                .join("\n"))
            }

            "optimize" | "opt" => {
                let rep = active.optimize_hierarchy();
                let _ = active.save().await;
                Ok([
                    t.section("Nested Agent Hierarchy Optimization Complete"),
                    t.kv("Tree Shape", &format!("{} agents · max depth {}", rep.total_agents, rep.max_depth)),
                    t.kv("Keywords Dedup", &rep.keywords_deduplicated.to_string()),
                    t.kv("Directives Shrunk", &rep.directives_compacted.to_string()),
                    t.kv("Degraded Pruned", &rep.degraded_pruned.to_string()),
                    t.tip("Run /agent tree to inspect the optimized hierarchy."),
                ]
                .join("\n"))
            }

            "child" | "inner" | "sub" => self.handle_child_command(&active, mgr, rest).await,

            "delegate" | "run" | "ask" => {
                if rest.is_empty() {
                    return Ok(t.warn(
                        "Usage: /agent delegate <task>  (e.g. /agent delegate What is Yggdryl?)",
                    ));
                }
                let res = mgr.delegate_a2a(&active, rest).await?;
                let _ = active.save().await;
                Ok([
                    t.section("@A2A Nested Specialist Delegation Result"),
                    t.kv(
                        "Worker",
                        &format!("{}  (model: {})", t.bold(&res.worker_name), t.cyan(&res.model_id)),
                    ),
                    t.kv("Worker URI", &t.dim(&res.worker_uri)),
                    t.kv("Route Path", &res.route_path.join(" -> ")),
                    t.kv("A2A Request", &t.dim(&truncate_str(&res.request_wire, 96))),
                    t.kv("A2A Reply", &t.dim(&truncate_str(&res.response_wire, 96))),
                    t.kv(
                        "Telemetry",
                        &format!(
                            "quality={:.2} · latency={} · {} tokens saved via @A2A",
                            res.quality_score,
                            format_duration_ms(res.latency_ms),
                            t.bold_green(&res.a2a_tokens_saved.to_string())
                        ),
                    ),
                    t.kv("Answer", &res.content),
                    t.tip("Run /reflections to view the live centralized reflection stream or /agent tree."),
                ]
                .join("\n"))
            }

            "replicate" | "spawn" => {
                let source = (!rest.is_empty()).then_some(rest);
                let replica = mgr.self_replicate(source).await?;
                let rctx = replica.context().await;
                Ok(format!(
                    "{}\n{}\n{}",
                    t.ok(&format!(
                        "Self-replicated agent '{}' (model: {}, {} nested inner).",
                        t.bold(&rctx.name),
                        t.cyan(&rctx.model_id),
                        rctx.child_count
                    )),
                    t.kv("URI", &t.dim(&rctx.uri.to_string())),
                    t.tip("Run /agents to see all agents or /reflections to inspect the @A2A REP event.")
                ))
            }

            // Otherwise treat the argument as an agent selector (`#|name|uri|prefix`)!
            _ => {
                let _ = active.save().await;
                let chosen = mgr.set_active(trimmed)?;
                let cctx = chosen.context().await;
                let mem_recs = chosen
                    .memory_store()
                    .map(|m| m.stats().total_records)
                    .unwrap_or(0);
                Ok(format!(
                    "{}\n{}\n{}",
                    t.ok(&format!(
                        "Switched active agent to '{}' [{}] (model: {}, {} msgs, {} Arrow mem).",
                        t.bold(&cctx.name),
                        cctx.kind,
                        t.cyan(&cctx.model_id),
                        cctx.message_count,
                        mem_recs
                    )),
                    t.kv("URI", &t.dim(&cctx.uri.to_string())),
                    t.tip("Type a prompt to continue with this agent, or /agent fork <name> to branch it.")
                ))
            }
        }
    }

    async fn handle_child_command(
        &self,
        parent: &Arc<yggdryl::agent::Agent>,
        mgr: &Arc<AgentManager>,
        rest: &str,
    ) -> Result<String> {
        let t = &self.theme;
        let trimmed = rest.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("list") || trimmed.eq_ignore_ascii_case("ls") {
            let kids = parent.children();
            let mut lines = vec![t.section(&format!(
                "Direct Nested Inner Agents of '{}' ({})",
                parent.name(),
                kids.len()
            ))];
            for k in &kids {
                let s = k.child_summary();
                lines.push(format!(
                    "  {} {:<16}  {:<12}  {:<18}  sub={}  q={:.2}  {}",
                    t.cyan("•"),
                    t.bold(&s.name),
                    s.domain.as_str(),
                    s.model_id,
                    s.child_count,
                    s.ema_quality,
                    t.dim(&s.topic)
                ));
            }
            lines.push(t.tip(
                "CRUD: /agent child create <name> <domain> [keywords...]  ·  update <name> <model|topic|directive> <val>  ·  delete <name>",
            ));
            return Ok(lines.join("\n"));
        }

        let mut parts = trimmed.splitn(2, char::is_whitespace);
        let op = parts.next().unwrap_or("").to_ascii_lowercase();
        let args = parts.next().map(str::trim).unwrap_or("");

        match op.as_str() {
            "create" | "add" | "new" => {
                let toks: Vec<&str> = args.split_whitespace().collect();
                if toks.is_empty() {
                    return Ok(t.warn(
                        "Usage: /agent child create <name> [domain] [keywords...]  (e.g. /agent child create sql coding sql select parquet)",
                    ));
                }
                let child_name = toks[0];
                let domain = toks
                    .get(1)
                    .and_then(|s| s.parse::<ContextCategory>().ok())
                    .unwrap_or(ContextCategory::Coding);
                let keywords: Vec<String> = if toks.len() > 2 {
                    toks[2..].iter().map(|s| s.to_string()).collect()
                } else {
                    vec![child_name.to_ascii_lowercase()]
                };
                let created = mgr
                    .create_nested_child(
                        parent,
                        child_name,
                        format!("Custom Specialist ({child_name})"),
                        domain,
                        None,
                        keywords.clone(),
                        format!("Specialized {child_name} inner agent. Be concise & exact."),
                    )
                    .await?;
                Ok(format!(
                    "{}\n{}",
                    t.ok(&format!(
                        "Created nested inner agent '{}' [{}] under '{}' (keywords: {}).",
                        t.bold(created.name()),
                        domain.as_str(),
                        parent.name(),
                        keywords.join(", ")
                    )),
                    t.kv("URI", &t.dim(&created.uri().to_string()))
                ))
            }
            "update" | "set" => {
                let mut toks = args.splitn(3, char::is_whitespace);
                let (Some(name), Some(field), Some(val)) = (toks.next(), toks.next(), toks.next())
                else {
                    return Ok(t.warn(
                        "Usage: /agent child update <name> <model|topic|directive|keywords> <value>",
                    ));
                };
                let val = val.trim();
                let mut patch = AgentChildUpdate::default();
                match field.to_ascii_lowercase().as_str() {
                    "model" => {
                        patch.model_id = Some(self.resolve_model_query(val).map_err(Error::Agent)?);
                    }
                    "topic" => patch.topic = Some(val.to_string()),
                    "directive" => patch.compact_directive = Some(val.to_string()),
                    "keywords" => {
                        patch.keywords = Some(
                            val.split(|c: char| c == ',' || c.is_whitespace())
                                .filter(|s| !s.is_empty())
                                .map(ToString::to_string)
                                .collect(),
                        );
                    }
                    other => {
                        return Ok(t.warn(&format!(
                            "Unknown child field '{other}'. Use: model, topic, directive, or keywords."
                        )));
                    }
                }
                let updated = parent.update_child(name, patch).await?;
                Ok(t.ok(&format!(
                    "Updated nested inner agent '{}' (model={}, topic='{}').",
                    t.bold(&updated.name),
                    updated.model_id,
                    updated.topic
                )))
            }
            "delete" | "del" | "rm" => {
                if args.is_empty() {
                    return Ok(t.warn("Usage: /agent child delete <name|uri>"));
                }
                if parent.delete_child(args).await? {
                    let _ = parent.save().await;
                    Ok(t.ok(&format!("Deleted nested inner agent '{args}'.")))
                } else {
                    Ok(t.warn(&format!("Nested inner agent '{args}' not found.")))
                }
            }
            other => Ok(t.warn(&format!(
                "Unknown /agent child op '{other}'. Use: list | create | update | delete"
            ))),
        }
    }

    async fn render_stats(&self) -> String {
        let t = &self.theme;
        let active = self.active_agent();
        let st = self
            .hub
            .as_ref()
            .map(|h| {
                let hs = h.stats();
                if hs.turns > 0 || hs.a2a_tokens_saved > 0 || hs.prompt_opt_tokens_saved > 0 {
                    hs
                } else {
                    active.stats()
                }
            })
            .unwrap_or_else(|| active.stats());
        let total_saved_toks = st.cached_tokens + st.prompt_opt_tokens_saved + st.a2a_tokens_saved;

        [
            t.section(&format!("Agent Token & Pricing Statistics ({})", active.name())),
            t.kv("Agent URI", &t.dim(&active.uri().to_string())),
            t.kv(
                "Turns",
                &format!(
                    "{} total ({} local · {} cloud · {} cache hits)",
                    st.turns, st.local_requests, st.cloud_requests, st.cache_hits
                ),
            ),
            t.kv(
                "Tokens Used",
                &format!(
                    "{} total ({} input + {} output)",
                    t.bold(&st.total_tokens().to_string()),
                    st.input_tokens,
                    st.output_tokens
                ),
            ),
            t.kv(
                "Tokens Saved",
                &format!(
                    "{} total (cache={}, prompt_opt={}, a2a={})",
                    t.bold_green(&total_saved_toks.to_string()),
                    st.cached_tokens,
                    st.prompt_opt_tokens_saved,
                    st.a2a_tokens_saved
                ),
            ),
            t.kv(
                "Throughput",
                &format!(
                    "{:.1} tok/s avg · {} total latency",
                    st.avg_tokens_per_sec(),
                    format_duration_ms(st.total_latency_ms)
                ),
            ),
            t.kv(
                "Self-Critic",
                &format!(
                    "{} checks · {} corrections stored in Arrow IPC",
                    st.critiques_run, st.corrections_recorded
                ),
            ),
            t.kv(
                "Actual Cost",
                &format!("{}  (local compute = $0.00)", t.bold_green(&format!("${:.6}", st.actual_cost_usd))),
            ),
            t.kv(
                "Sim Haiku",
                &format!(
                    "${:.6}  (saved {})",
                    st.simulated_haiku_usd,
                    t.green(&format!("${:.6}", st.saved_vs_haiku_usd()))
                ),
            ),
            t.kv(
                "Sim Sonnet",
                &format!(
                    "${:.6}  (saved {})",
                    st.simulated_sonnet_usd,
                    t.bold_green(&format!("${:.6}", st.saved_vs_sonnet_usd()))
                ),
            ),
            t.tip("Stats persist inside each agent's URI folder. Run /reflections to inspect token-saving events."),
        ]
        .join("\n")
    }

    fn render_reflections(&self, limit: usize) -> String {
        let t = &self.theme;
        let Some(hub) = &self.hub else {
            return "ReflectionHub requires Runtime initialization.".to_string();
        };
        let events = hub.recent(limit.max(1));
        if events.is_empty() {
            return format!(
                "{}\n{}",
                t.dim("No centralized reflections recorded yet."),
                t.tip("Chat normally or run /agents delegate <task> to stream live reflections.")
            );
        }
        let mut lines = vec![t.section(&format!("Centralized Reflections Stream (latest {})", events.len()))];
        for ev in &events {
            let kind_badge = match ev.kind {
                yggdryl::agent::ReflectionKind::CriticalAlert => t.bold_red(&format!("[{}]", ev.kind)),
                yggdryl::agent::ReflectionKind::A2ATransfer => t.bold_cyan(&format!("[{}]", ev.kind)),
                yggdryl::agent::ReflectionKind::Consolidated => t.bold_green(&format!("[{}]", ev.kind)),
                _ => t.cyan(&format!("[{}]", ev.kind)),
            };
            let saved_tag = if ev.tokens_saved > 0 {
                format!(" {}", t.green(&format!("(-{} tok)", ev.tokens_saved)))
            } else {
                String::new()
            };
            lines.push(format!(
                "  {} {:<14} {}  {}{}",
                kind_badge,
                t.bold(&truncate_str(&ev.agent_id, 14)),
                t.dim("·"),
                truncate_str(&ev.summary, 92),
                saved_tag
            ));
        }
        lines.push(t.tip("All root, spawned, and replicated agents stream here. View totals with /stats."));
        lines.join("\n")
    }

    fn render_benchmark_report(&self, rep: &yggdryl::agent::BenchmarkReport) -> String {
        let t = &self.theme;
        let base_acc = (rep.base.passed_cases as f32 / rep.base.total_cases.max(1) as f32) * 100.0;
        let ref_acc = (rep.refined.passed_cases as f32 / rep.refined.total_cases.max(1) as f32) * 100.0;
        let size_note = if rep.size_saved_bytes > 0 {
            t.bold_green(&format!(
                "-{} ({:.2}x smaller)",
                format_bytes(rep.size_saved_bytes as u64),
                rep.shrink_ratio
            ))
        } else {
            format!("{:.2}x ratio", rep.shrink_ratio)
        };
        let acc_delta_str = if rep.accuracy_delta >= 0.0 {
            t.bold_green(&format!("+{:.0}%", rep.accuracy_delta * 100.0))
        } else {
            t.yellow(&format!("{:.0}%", rep.accuracy_delta * 100.0))
        };

        let mut lines = vec![
            t.section("Model Rewrite & Project Fine-Tune Benchmark"),
            t.dim("  Metric         Raw Base                     Refined / Project-Tuned"),
            format!(
                "  {:<13}  {}  {}",
                "Model ID",
                t.dim(&format!("{:<28}", rep.base.model_id)),
                t.bold_cyan(&rep.refined.model_id)
            ),
            format!(
                "  {:<13}  {:<28}  {}  ({})",
                "GGUF Size",
                format_bytes(rep.base.artifact_bytes),
                t.bold(&format_bytes(rep.refined.artifact_bytes)),
                size_note
            ),
            format!(
                "  {:<13}  {:<28}  {}  ({})",
                "Accuracy",
                format!("{}/{} ({:.0}%)", rep.base.passed_cases, rep.base.total_cases, base_acc),
                t.bold(&format!("{}/{} ({:.0}%)", rep.refined.passed_cases, rep.refined.total_cases, ref_acc)),
                acc_delta_str
            ),
            format!(
                "  {:<13}  {:<28}  {:.1} tok/s  ({:.2}x)",
                "Speed",
                format!("{:.1} tok/s ({})", rep.base.tokens_per_sec, format_duration_ms(rep.base.total_latency_ms)),
                rep.refined.tokens_per_sec,
                rep.speed_ratio
            ),
            format!(
                "  {:<13}  {:<28}  {:.2}  (project_pack={})",
                "Quality",
                format!("{:.2}", rep.base.mean_quality),
                rep.refined.mean_quality,
                rep.refined.project_knowledge_embedded
            ),
        ];

        if !rep.base.sample_outputs.is_empty() {
            lines.push(String::new());
            lines.push(t.dim("  Sample Outputs:"));
            for ((name, base_out), (_, ref_out)) in rep
                .base
                .sample_outputs
                .iter()
                .zip(rep.refined.sample_outputs.iter())
            {
                lines.push(format!("    {} {}", t.cyan("•"), t.bold(name)));
                lines.push(format!("      base:    {}", t.dim(&truncate_str(base_out, 88))));
                lines.push(format!("      refined: {}", truncate_str(ref_out, 88)));
            }
        }

        lines.push(t.tip("Benchmark recorded in Arrow IPC memory. Run /consolidate to fold new learnings into weights."));
        lines.join("\n")
    }

    fn resolve_refinement_config(
        &self,
        override_str: Option<&str>,
        prefer_yggdryl_preset: bool,
    ) -> Result<RefinementConfig> {
        let mut cfg = self
            .config
            .read()
            .map(|c| c.refinement.clone())
            .unwrap_or_default();

        if let Some(raw) = override_str {
            if let Ok(preset) = raw.parse::<RefinementPreset>() {
                cfg = preset.to_config();
            } else if let Ok(bits) = raw.parse::<QuantBits>() {
                cfg.quant_bits = bits;
            } else {
                return Err(Error::Config(format!(
                    "unknown preset or quant '{raw}' (expected yggdryl_tuned, balanced, compact, ultra_shrink, high_fidelity, q4, q8, q3k, or q2k)"
                )));
            }
        } else if prefer_yggdryl_preset && cfg.preset == RefinementPreset::Balanced {
            cfg = RefinementPreset::YggdrylTuned.to_config();
        }
        Ok(cfg.sanitized())
    }

    fn render_refinement_report(
        &self,
        title: &str,
        rep: &RefinementReport,
        auto_activated: bool,
    ) -> String {
        let t = &self.theme;
        let mut lines = vec![
            t.section(title),
            t.kv(
                "Model ID",
                &format!(
                    "{}  {}",
                    t.bold(&rep.refined_model_id),
                    if rep.project_knowledge_embedded {
                        t.bold_cyan("⚡ project-tuned")
                    } else {
                        t.green("✓ runnable")
                    }
                ),
            ),
            t.kv("Preset", &t.cyan(&rep.preset.to_string())),
            t.kv("Source", &rep.source_url),
        ];
        if let Some(gguf) = &rep.gguf_url {
            lines.push(t.kv("GGUF URL", &t.bold_cyan(gguf)));
        }
        if rep.refined_bytes > 0 {
            lines.push(t.kv("Arrow URL", &t.dim(&rep.target_url)));
        }
        lines.push(t.kv(
            "Tensors",
            &format!(
                "{} refined ({} total GGUF tensors)",
                rep.tensors_refined,
                rep.total_gguf_tensors.max(rep.tensors_refined)
            ),
        ));
        if rep.original_gguf_bytes > 0 && rep.rewritten_gguf_bytes > 0 {
            lines.push(t.kv(
                "GGUF Size",
                &format!(
                    "{} -> {} ({})",
                    format_bytes(rep.original_gguf_bytes),
                    format_bytes(rep.rewritten_gguf_bytes),
                    t.bold_green(&format!("{:.2}x shrink", rep.gguf_shrink_ratio))
                ),
            ));
        }
        if rep.refined_bytes > 0 {
            lines.push(t.kv(
                "Arrow Size",
                &format!(
                    "{} f32 -> {} IPC ({:.2}x)",
                    format_bytes(rep.original_f32_bytes),
                    format_bytes(rep.refined_bytes),
                    rep.compression_ratio
                ),
            ));
        }
        lines.push(t.kv(
            "Fidelity",
            &format!(
                "cosine={:.4} · sparsity={:.1}% · rmse={:.5}",
                rep.mean_cosine_similarity,
                rep.mean_sparsity * 100.0,
                rep.mean_rmse
            ),
        ));
        if rep.project_knowledge_embedded {
            lines.push(t.kv(
                "Project Pack",
                &format!(
                    "embedded in GGUF metadata ({} domain tokens calibrated)",
                    rep.calibrated_tokens
                ),
            ));
        }
        if auto_activated {
            lines.push(t.tip(
                "Active now! Just type a question to chat with your fine-tuned model, or run /config save to persist as default.",
            ));
        } else {
            lines.push(t.tip(&format!(
                "Switch to it anytime with /model {} or run /models to compare.",
                rep.refined_model_id
            )));
        }
        lines.join("\n")
    }

    async fn handle_config_command(&self, arg: Option<&str>) -> Result<String> {
        let t = &self.theme;
        let trimmed = arg.unwrap_or("").trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("show") {
            let cfg = self
                .config
                .read()
                .map(|c| c.clone())
                .unwrap_or_default();
            let path_url = Config::default_url();
            return Ok([
                t.section("Unified Core Configuration"),
                t.kv("Config File", &t.dim(&path_url.to_string())),
                t.kv("Model", &format!("{} (auto_project={})", t.bold(&cfg.default_model), cfg.auto_activate_project_model)),
                t.kv(
                    "Scheduler",
                    &format!(
                        "goal={} · headroom={:.0}% · cpu_ratio={:.0}% · max_ctx={}",
                        t.cyan(&cfg.scheduler.goal.to_string()),
                        cfg.scheduler.ram_safety_headroom * 100.0,
                        cfg.scheduler.cpu_thread_ratio * 100.0,
                        cfg.scheduler.max_context_tokens
                    ),
                ),
                t.kv(
                    "Generation",
                    &format!(
                        "temp={:.2} · max_tokens={} · top_p={:.2} · repeat_pen={:.2}",
                        cfg.generation.temperature,
                        cfg.generation.max_tokens,
                        cfg.generation.top_p,
                        cfg.generation.repeat_penalty
                    ),
                ),
                t.kv(
                    "Refinement",
                    &format!(
                        "preset={} · quant={} · prune={:.3} · sigma={:.1} · gguf={} · project={}",
                        t.bold_cyan(&cfg.refinement.preset.to_string()),
                        cfg.refinement.quant_bits,
                        cfg.refinement.prune_threshold,
                        cfg.refinement.outlier_sigma_clip,
                        cfg.refinement.write_runnable_gguf,
                        cfg.refinement.embed_project_knowledge
                    ),
                ),
                t.kv(
                    "Storage",
                    &format!(
                        "cache_max={} · dram_disk={} · dram_ram_ratio={:.0}% · mem_max={}",
                        format_bytes(cfg.cache.max_disk_bytes),
                        format_bytes(cfg.dram.disk_cap_bytes),
                        cfg.dram.ram_soft_ratio * 100.0,
                        cfg.memory.max_records
                    ),
                ),
                t.tip("Edit with /config set <key> <val> (Tab completes keys) · persist with /config save · /config reset"),
            ]
            .join("\n"));
        }

        let mut parts = trimmed.splitn(2, char::is_whitespace);
        let sub = parts.next().unwrap_or("").to_ascii_lowercase();
        let rest = parts.next().map(str::trim).unwrap_or("");

        match sub.as_str() {
            "save" | "write" => {
                // Sync latest live agent/engine values before saving.
                let active = self.active_agent();
                let live_gen = active.generation_config();
                let live_ctx = active.context().await;
                let snapshot = {
                    let mut cfg = self
                        .config
                        .write()
                        .map_err(|_| Error::Config("config lock poisoned".to_string()))?;
                    cfg.default_model = live_ctx.model_id;
                    cfg.system_prompt = live_ctx.system_prompt;
                    cfg.generation = live_gen;
                    if let Some(engine) = &self.engine {
                        cfg.scheduler.goal = engine.goal();
                    }
                    cfg.clone()
                };
                let url = snapshot.save_default().await?;
                Ok(format!(
                    "{}\n{}",
                    t.ok(&format!("Saved unified configuration to {}", t.cyan(&url.to_string()))),
                    t.tip("These settings will load automatically on your next `yggdryl` launch.")
                ))
            }
            "reset" | "default" => {
                let fresh = Config::default();
                if let Some(engine) = &self.engine {
                    engine.set_goal(fresh.scheduler.goal);
                }
                self.active_agent().set_generation_config(fresh.generation.clone());
                if let Ok(mut cfg) = self.config.write() {
                    *cfg = fresh;
                }
                Ok(format!(
                    "{}\n{}",
                    t.ok("Reset live configuration to defaults."),
                    t.tip("Run /config save to overwrite ~/.cache/yggdryl/config.json.")
                ))
            }
            "set" => {
                let mut kv = rest.splitn(2, char::is_whitespace);
                let Some(key) = kv.next().filter(|s| !s.is_empty()) else {
                    return Ok(t.warn("Usage: /config set <key> <value>  (e.g. /config set refinement.preset compact)"));
                };
                let Some(val) = kv.next().map(str::trim).filter(|s| !s.is_empty()) else {
                    return Ok(t.warn(&format!("Missing value for '{key}'. Usage: /config set {key} <value>")));
                };

                let (summary, updated_goal, updated_gen, updated_model) = {
                    let mut cfg = self
                        .config
                        .write()
                        .map_err(|_| Error::Config("config lock poisoned".to_string()))?;
                    let msg = cfg.set_field(key, val)?;
                    (
                        msg,
                        cfg.scheduler.goal,
                        cfg.generation.clone(),
                        if key.eq_ignore_ascii_case("default_model") || key.eq_ignore_ascii_case("model") {
                            Some(cfg.default_model.clone())
                        } else {
                            None
                        },
                    )
                };

                // Propagate live changes immediately to Engine & active Agent!
                let active = self.active_agent();
                if let Some(engine) = &self.engine {
                    engine.set_goal(updated_goal);
                }
                active.set_generation_config(updated_gen);
                if let Some(m_id) = updated_model {
                    let _ = active.set_model(&m_id).await;
                }

                Ok(format!(
                    "{}\n{}",
                    t.ok(&format!("Updated {summary}")),
                    t.tip("Run /config save to persist across launches.")
                ))
            }
            other => Ok(t.warn(&format!(
                "Unknown /config action '{other}'. Use: /config [show | set <key> <val> | save | reset]"
            ))),
        }
    }

    async fn render_guide(&self) -> String {
        let t = &self.theme;
        let ctx = self.active_agent().context().await;
        let has_aws = std::env::var("AWS_ACCESS_KEY_ID").is_ok();
        let rec_model = self
            .engine
            .as_ref()
            .and_then(|e| {
                self.registry
                    .recommend_for_hardware(&e.hardware_profile(), 0.25, has_aws)
            })
            .map(|s| s.id)
            .unwrap_or_else(|| ctx.model_id.clone());
        let cloud_note = if has_aws {
            t.green("AWS credentials detected — cloud bursting is active.")
        } else {
            t.dim("Local-first mode active (set AWS_ACCESS_KEY_ID + AWS_SECRET_ACCESS_KEY to enable cloud bursting).")
        };

        [
            t.section("Yggdryl Guided Quick-Start (Engine / Agents / Models)"),
            format!("  {}", t.dim("Every model gets a default Agent; sessions ARE persisted URI-addressed Agents.")),
            String::new(),
            format!("  {} {}", t.bold_cyan("1."), t.bold("Choose, fork, or template any Agent")),
            format!("     {}  List custom agents, templates, tuned & raw model agents", t.cyan(&format!("{:<26}", "/agents"))),
            format!("     {}  Switch by #, name, or folder URI (e.g. /agent 1)", t.cyan(&format!("{:<26}", "/agent <#|name|uri>"))),
            format!("     {}  Copy/fork an agent with its prebuilt Arrow IPC memory", t.cyan(&format!("{:<26}", "/agent fork my-branch"))),
            format!("     {}  Save a GC-protected reusable template agent", t.cyan(&format!("{:<26}", "/agent template rust-tpl"))),
            String::new(),
            format!("  {} {}", t.bold_cyan("2."), t.bold("Recursive Nested Inner Agents & Compact @A2A")),
            format!("     {}  View recursive nested inner-agent hierarchy", t.cyan(&format!("{:<26}", "/agent tree"))),
            format!("     {}  Test live recursive routing · /agent optimize", t.cyan(&format!("{:<26}", "/agent route <prompt>"))),
            format!("     {}  CRUD nested inner agents (create|update|delete)", t.cyan(&format!("{:<26}", "/agent child list"))),
            format!("     {}  Delegate via zero-noise @A2A · /agent replicate", t.cyan(&format!("{:<26}", "/agent delegate <task>"))),
            String::new(),
            format!("  {} {}", t.bold_cyan("3."), t.bold("Autonomous Mode, Reflections & Simulated Pricing")),
            format!("     {}  Toggle Autonomous mode (critical-only escalations)", t.cyan(&format!("{:<26}", "/auto on"))),
            format!("     {}  Stream centralized reflections · /stats pricing ($)", t.cyan(&format!("{:<26}", "/reflections"))),
            String::new(),
            format!("  {} {}", t.bold_cyan("4."), t.bold("Models, Benchmarks & Memory -> Weight Consolidation")),
            format!("     {}  Build & activate pre-integrated yggdryl-local-q4 (rec: {})", t.cyan(&format!("{:<26}", "/finetune")), t.green(&rec_model)),
            format!("     {}  Benchmark raw base vs project-tuned model live", t.cyan(&format!("{:<26}", "/benchmark"))),
            format!("     {}  Distill Arrow memory into rewritten GGUF & purge", t.cyan(&format!("{:<26}", "/consolidate"))),
            format!("     {}  Unified config · /doctor · /uri <id>", t.cyan(&format!("{:<26}", "/config"))),
            String::new(),
            format!("  {} {cloud_note}", t.dim("Cloud:")),
            t.tip("Press Tab at any / prompt for live completion & ghost hints. Type /help <cmd> for details."),
        ]
        .join("\n")
    }

    async fn render_doctor(&self) -> String {
        let t = &self.theme;
        let ctx = self.active_agent().context().await;
        let mut lines = vec![t.section("Yggdryl System Doctor")];

        // 1. Hardware
        if let Some(engine) = &self.engine {
            let hw = engine.hardware_profile();
            let avail_gib = hw.available_memory_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
            let msg = format!(
                "Hardware     {} ({} cores, {} free RAM, {})",
                hw.tier,
                hw.logical_cores,
                format_bytes(hw.available_memory_bytes),
                hw.accelerator
            );
            if avail_gib < 1.0 {
                lines.push(format!("  {}", t.warn(&msg)));
            } else {
                lines.push(format!("  {}", t.ok(&msg)));
            }
        } else {
            lines.push(format!("  {}", t.warn("Hardware     Custom engine attached (no host probe)")));
        }

        // 2. Active Agent & Model
        match self.registry.get(&ctx.model_id) {
            Ok(m) => {
                let s = m.spec();
                if s.location.is_remote_endpoint() {
                    lines.push(format!(
                        "  {}",
                        t.ok(&format!(
                            "Active Agent '{}' -> '{}' (cloud endpoint via {})",
                            ctx.name,
                            s.id,
                            s.location.source_kind()
                        ))
                    ));
                } else if self.is_model_cached(s) {
                    lines.push(format!(
                        "  {}",
                        t.ok(&format!(
                            "Active Agent '{}' -> '{}' cached locally (~{})",
                            ctx.name,
                            s.id,
                            format_bytes(s.estimated_memory_bytes())
                        ))
                    ));
                } else {
                    lines.push(format!(
                        "  {}",
                        t.warn(&format!(
                            "Active Model '{}' not yet cached — will download on first chat or `yggdryl pull {}`",
                            s.id, s.id
                        ))
                    ));
                }
            }
            Err(_) => {
                lines.push(format!(
                    "  {}",
                    t.err(&format!("Active Model '{}' is not in registry — run /models to pick a valid model", ctx.model_id))
                ));
            }
        }

        // 3. Disk Cache
        match self.cache.stats() {
            Ok(s) => {
                let pct = if s.max_bytes > 0 {
                    (s.total_bytes as f64 / s.max_bytes as f64) * 100.0
                } else {
                    0.0
                };
                let label = format!(
                    "Disk Cache   {} entries ({} / {}, {:.0}%)",
                    s.entry_count,
                    format_bytes(s.total_bytes),
                    format_bytes(s.max_bytes),
                    pct
                );
                if pct > 90.0 {
                    lines.push(format!("  {}", t.warn(&format!("{label} — consider /cache clear"))));
                } else {
                    lines.push(format!("  {}", t.ok(&label)));
                }
            }
            Err(e) => lines.push(format!("  {}", t.err(&format!("Disk Cache   {e}")))),
        }

        // 4. Arrow AI Memory (active agent's isolated memory)
        if let Some(mem) = self.active_memory() {
            let s = mem.stats();
            lines.push(format!(
                "  {}",
                t.ok(&format!(
                    "AI Memory    {} records (~{} tokens, {} Arrow IPC)",
                    s.total_records,
                    s.total_tokens,
                    format_bytes(s.last_arrow_bytes as u64)
                ))
            ));
        } else {
            lines.push(format!("  {}", t.warn("AI Memory    Not attached in standalone Shell::new mode")));
        }

        // 5. Tiered DRAM Pool
        if let Some(dram) = &self.dram {
            let s = dram.stats();
            lines.push(format!(
                "  {}",
                t.ok(&format!(
                    "DRAM Pool    RAM {} / {}, Disk {} / {} ({} spills)",
                    format_bytes(s.ram_used_bytes),
                    format_bytes(s.ram_cap_bytes),
                    format_bytes(s.disk_used_bytes),
                    format_bytes(s.disk_cap_bytes),
                    s.total_spills
                ))
            ));
        } else {
            lines.push(format!("  {}", t.warn("DRAM Pool    Not attached in standalone Shell::new mode")));
        }

        // 6. AWS Cloud Bursting
        let aws_ready = std::env::var("AWS_ACCESS_KEY_ID").is_ok()
            && std::env::var("AWS_SECRET_ACCESS_KEY").is_ok();
        if aws_ready {
            let region = std::env::var("AWS_REGION").unwrap_or_else(|_| "us-east-1".to_string());
            lines.push(format!(
                "  {}",
                t.ok(&format!("AWS Cloud    Credentials configured (region: {region})"))
            ));
        } else {
            lines.push(format!(
                "  {}",
                t.warn("AWS Cloud    Not configured (local-only; set AWS_ACCESS_KEY_ID + AWS_SECRET_ACCESS_KEY to enable cloud bursting)")
            ));
        }

        lines.push(t.tip("All green? Just type a question, or run /guide for an interactive walkthrough."));
        lines.join("\n")
    }

    fn format_error_with_hint(&self, err: &Error) -> String {
        let t = &self.theme;
        let msg = err.to_string();
        let lower = msg.to_ascii_lowercase();
        let hint = if lower.contains("aws") || lower.contains("credential") || lower.contains("sigv4") {
            Some("Switch to a local agent with `/agent smollm2-135m-q4`, or set AWS_ACCESS_KEY_ID & AWS_SECRET_ACCESS_KEY.")
        } else if lower.contains("insufficient") || lower.contains("memory") || lower.contains("ram") {
            Some("Try a lighter agent (`/agent smollm2-135m-q4`) or run `/dram gc` and `/cache clear`.")
        } else if lower.contains("not found") && lower.contains("model") {
            Some("Run `/models` to see available model IDs and switch with `/model <id|#>`.")
        } else if lower.contains("not found") && lower.contains("agent") {
            Some("Run `/agents` to see available agents and switch with `/agent <#|name|uri>`.")
        } else {
            None
        };

        match hint {
            Some(h) => format!("{} {msg}\n{}", t.bold_red("error:"), t.tip(h)),
            None => format!("{} {msg}", t.bold_red("error:")),
        }
    }

    /// Launches the interactive Claude-CLI-like terminal loop (or clean batch loop when stdin is piped).
    pub async fn run_interactive(&self) -> Result<()> {
        self.recover_default_agent().await;

        if !io::stdin().is_terminal() {
            return self.run_piped().await;
        }

        println!("{}\n", self.banner().await);

        let rl_cfg = RlConfig::builder()
            .completion_type(CompletionType::List)
            .color_mode(if self.theme.color {
                ColorMode::Enabled
            } else {
                ColorMode::Disabled
            })
            .auto_add_history(false)
            .build();

        let mut rl: Editor<ShellHelper, DefaultHistory> = Editor::with_config(rl_cfg)
            .map_err(|e| Error::Shell(format!("failed to initialize terminal editor: {e}")))?;
        rl.set_helper(Some(ShellHelper::new(
            Arc::clone(&self.registry),
            self.theme.color,
        )));

        if let Some(hist) = &self.history_path {
            let _ = rl.load_history(hist);
        }

        loop {
            let prompt = self.prompt_string().await;
            match rl.readline(&prompt) {
                Ok(raw_line) => {
                    // Clean trailing backslash continuations smoothly
                    let cleaned = normalize_multiline_input(&raw_line);
                    let trimmed = cleaned.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let _ = rl.add_history_entry(trimmed);

                    let is_command = trimmed.starts_with('/') && !matches!(parse_command(trimmed), Some(ShellCommand::Retry));
                    let spinner = if is_command {
                        None
                    } else {
                        Some(Spinner::start("Thinking...", self.theme.color))
                    };
                    let streamed_any = Arc::new(AtomicBool::new(false));

                    let stream_cb: Option<StreamCallback> = if is_command {
                        None
                    } else {
                        let spin_flag = spinner.as_ref().map(Spinner::flag);
                        let streamed_flag = Arc::clone(&streamed_any);
                        let color = self.theme.color;
                        Some(Arc::new(move |chunk| {
                            if !chunk.delta.is_empty() {
                                if let Some(ref f) = spin_flag {
                                    if f.swap(false, Ordering::SeqCst) && color {
                                        eprint!("\r\x1b[2K");
                                        let _ = io::stderr().flush();
                                    }
                                }
                                streamed_flag.store(true, Ordering::Relaxed);
                                print!("{}", chunk.delta);
                                let _ = io::stdout().flush();
                            }
                        }))
                    };

                    let result = self.handle_line(trimmed, stream_cb).await;
                    if let Some(sp) = spinner {
                        sp.stop();
                    }

                    match result {
                        Ok(out) => {
                            if is_command {
                                if !out.text.is_empty() {
                                    println!("{}\n", out.text);
                                }
                            } else {
                                if !streamed_any.load(Ordering::Relaxed) && !out.text.is_empty() {
                                    print!("{}", out.text);
                                }
                                println!();
                                if let Some(footer) = out.footer {
                                    println!("{}\n", self.theme.dim(&footer));
                                }
                            }
                            if out.should_exit {
                                break;
                            }
                        }
                        Err(err) => {
                            eprintln!("{}\n", self.format_error_with_hint(&err));
                        }
                    }
                }
                Err(ReadlineError::Interrupted) => {
                    println!("{}", self.theme.dim("  ^C cancelled (type /exit or Ctrl+D to quit)"));
                }
                Err(ReadlineError::Eof) => {
                    self.persist_active_agent().await;
                    println!("{}", self.theme.dim("Goodbye — active agent saved."));
                    break;
                }
                Err(err) => {
                    return Err(Error::Shell(format!("readline failed: {err}")));
                }
            }
        }

        self.persist_active_agent().await;

        if let Some(hist) = &self.history_path {
            if let Some(parent) = hist.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = rl.save_history(hist);
        }

        Ok(())
    }

    /// Clean non-TTY piped execution mode (reads lines from stdin without ANSI/raw-mode clutter).
    async fn run_piped(&self) -> Result<()> {
        let stdin = io::stdin();
        for line_res in stdin.lock().lines() {
            let line = line_res.map_err(|e| Error::Shell(format!("stdin read failed: {e}")))?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            match self.handle_line(trimmed, None).await {
                Ok(out) => {
                    if !out.text.is_empty() {
                        println!("{}", out.text);
                    }
                    if let Some(footer) = out.footer {
                        eprintln!("{footer}");
                    }
                    if out.should_exit {
                        break;
                    }
                }
                Err(err) => {
                    eprintln!("{}", self.format_error_with_hint(&err));
                }
            }
        }
        self.persist_active_agent().await;
        Ok(())
    }
}

/// Cleans `\` line-continuation markers inserted during multi-line interactive editing.
fn normalize_multiline_input(raw: &str) -> String {
    if !raw.contains("\\\n") && !raw.contains("\\\r\n") {
        return raw.to_string();
    }
    raw.replace("\\\r\n", "\n").replace("\\\n", "\n")
}

/// Truncates a string cleanly on UTF-8 char boundaries for compact table rendering.
fn truncate_str(s: &str, max_chars: usize) -> String {
    let single = s.replace(['\r', '\n'], " ");
    let chars: Vec<char> = single.chars().collect();
    if chars.len() <= max_chars {
        single
    } else if max_chars <= 3 {
        chars.into_iter().take(max_chars).collect()
    } else {
        let mut out: String = chars.into_iter().take(max_chars - 3).collect();
        out.push_str("...");
        out
    }
}
