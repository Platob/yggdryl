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
    BaseAgent, MoeRouter, QuantBits, RefinementConfig, RefinementPreset, RefinementReport,
    SelfImprover,
};
use yggdryl::cache::BaseCache;
use yggdryl::config::Config;
use yggdryl::engine::{BaseEngine, Engine, StreamCallback};
use yggdryl::error::{Error, Result};
use yggdryl::memory::{ArrowMemoryStore, DramPool};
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
    /// Optional status footer (model, target, tokens, latency).
    pub footer: Option<String>,
    /// `true` when the user requested exiting the shell.
    pub should_exit: bool,
}

/// Interactive Claude-CLI-like agent `Shell`.
pub struct Shell {
    config: Arc<RwLock<Config>>,
    agent: Arc<dyn BaseAgent>,
    registry: Arc<ModelRegistry>,
    cache: Arc<dyn BaseCache>,
    engine: Option<Arc<Engine>>,
    dram: Option<Arc<DramPool>>,
    memory: Option<Arc<ArrowMemoryStore>>,
    moe: Option<Arc<MoeRouter>>,
    improver: Option<Arc<SelfImprover>>,
    source: Option<Arc<SourceRouter>>,
    theme: Theme,
    history_path: Option<PathBuf>,
    last_prompt: RwLock<Option<String>>,
}

impl Shell {
    /// Creates a new `Shell` from core trait objects (plain theme by default for clean programmatic/test use).
    pub fn new(
        agent: Arc<dyn BaseAgent>,
        registry: Arc<ModelRegistry>,
        cache: Arc<dyn BaseCache>,
        engine: Option<Arc<Engine>>,
    ) -> Self {
        Self {
            config: Arc::new(RwLock::new(Config::default())),
            agent,
            registry,
            cache,
            engine,
            dram: None,
            memory: None,
            moe: None,
            improver: None,
            source: None,
            theme: Theme::plain(),
            history_path: None,
            last_prompt: RwLock::new(None),
        }
    }

    /// Creates a `Shell` directly from a core `Runtime`, auto-detecting terminal theme & history file.
    pub fn from_runtime(runtime: Runtime) -> Self {
        let history_path = yggdryl::memory::yggdryl_home_cache_root().join("shell_history.txt");
        Self {
            config: runtime.config,
            agent: runtime.agent,
            registry: runtime.registry,
            cache: runtime.cache,
            engine: Some(runtime.engine),
            dram: Some(runtime.dram),
            memory: Some(runtime.memory),
            moe: Some(runtime.moe),
            improver: Some(runtime.improver),
            source: Some(runtime.source),
            theme: Theme::detect(),
            history_path: Some(history_path),
            last_prompt: RwLock::new(None),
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

    /// Builds the compact, context-aware prompt (`yggdryl (smollm2-135m-q4 · balanced) ❯ `).
    pub async fn prompt_string(&self) -> String {
        let ctx = self.agent.context().await;
        let goal = self
            .engine
            .as_ref()
            .map(|e| e.goal().to_string())
            .unwrap_or_else(|| "custom".to_string());

        let turns = ctx.message_count / 2;
        let badge = if turns > 0 {
            format!("{} · {} · {}t", ctx.model_id, goal, turns)
        } else {
            format!("{} · {}", ctx.model_id, goal)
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

    /// Renders the clean modern startup card summarizing model, hardware, and guided quick actions.
    pub async fn banner(&self) -> String {
        let t = &self.theme;
        let ctx = self.agent.context().await;
        let cached_tag = self.model_cache_badge(&ctx.model_id);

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
            "{} chat  {}  {} tour  {}  {} models  {}  {} autocomplete",
            t.bold("Type"),
            t.dim("·"),
            t.cyan("/guide"),
            t.dim("·"),
            t.cyan("/models"),
            t.dim("·"),
            t.cyan("Tab")
        );

        t.card(
            "Yggdryl",
            "Live Auto-Adaptive Local + Cloud Agent",
            &[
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

        let resp = match stream {
            Some(cb) => self.agent.respond_stream(prompt, cb).await?,
            None => self.agent.respond(prompt).await?,
        };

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
            "[{} · {} · {}+{} tok · {}{}{}]",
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
                let popped = self.agent.pop_last_turn().await;
                let prompt = popped.or_else(|| self.last_prompt.read().ok().and_then(|g| g.clone()));
                match prompt {
                    Some(prompt) => return self.run_chat_turn(&prompt, stream).await,
                    None => format!(
                        "{}\n{}",
                        t.warn("No previous prompt to retry yet."),
                        t.tip("Send any message first, then use /retry after changing /model, /goal, or /tune.")
                    ),
                }
            }

            ShellCommand::Undo => match self.agent.pop_last_turn().await {
                Some(prev_prompt) => {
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
                let ctx = self.agent.context().await;
                let badge = self.model_cache_badge(&ctx.model_id);
                let mut lines = vec![
                    t.section("Active Model"),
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
                lines.push(t.tip("Run /models to browse, or switch with /model <id|#|prefix>."));
                lines.join("\n")
            }

            ShellCommand::Model(Some(query)) => match self.resolve_model_query(&query) {
                Ok(resolved_id) => {
                    let switched = self.agent.set_model(&resolved_id).await?;
                    if let Ok(mut cfg) = self.config.write() {
                        cfg.default_model = switched.clone();
                    }
                    let badge = self.model_cache_badge(&switched);
                    let mut lines = vec![format!(
                        "{}  {badge}",
                        t.ok(&format!("Switched active model to '{}'", t.bold(&switched)))
                    )];
                    if let Some(manifest) = SelfImprover::load_manifest(&switched) {
                        if let Some(prompt) = manifest.project_system_prompt {
                            self.agent.set_system_prompt(prompt).await;
                            lines.push(format!(
                                "  {}",
                                t.cyan("⚡ Pre-integrated Yggdryl project knowledge activated from model metadata.")
                            ));
                        }
                    }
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
                    lines.push(t.tip("Type a prompt or run /retry to test your last prompt with this model."));
                    lines.join("\n")
                }
                Err(msg) => t.warn(&msg),
            },

            ShellCommand::Models => {
                let active = self.agent.context().await.model_id;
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
                if let Some(mem) = &self.memory {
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
                        let current = self.agent.context().await.model_id;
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

                // Automatically activate the freshly built project-tuned local model & its embedded prompt!
                let _ = self.agent.set_model(&rep.refined_model_id).await;
                if let Some(manifest) = SelfImprover::load_manifest(&rep.refined_model_id) {
                    if let Some(prompt) = manifest.project_system_prompt {
                        self.agent.set_system_prompt(prompt).await;
                    }
                }
                if let Ok(mut cfg) = self.config.write() {
                    cfg.default_model = rep.refined_model_id.clone();
                    cfg.refinement = ref_cfg;
                }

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
                    None => self.agent.context().await.model_id,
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
                if let Some(prompt) = prompt_opt {
                    self.agent.set_system_prompt(prompt).await;
                    t.ok("System prompt updated.")
                } else {
                    let ctx = self.agent.context().await;
                    format!("{}\n  {}", t.section("System Prompt"), ctx.system_prompt)
                }
            }

            ShellCommand::Tune(arg_opt) => {
                let mut cfg = self.agent.generation_config();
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
                                self.agent.set_generation_config(cfg.clone());
                                t.ok(&format!(
                                    "Applied 'precise' preset (temp={:.2}, top_p={:.2}, max_tokens={}).",
                                    cfg.temperature, cfg.top_p, cfg.max_tokens
                                ))
                            }
                            "balanced" | "default" | "reset" => {
                                let fresh = yggdryl::llm::GenerationConfig::default();
                                self.agent.set_generation_config(fresh.clone());
                                t.ok(&format!(
                                    "Reset generation settings to balanced defaults (temp={:.2}, top_p={:.2}, max_tokens={}).",
                                    fresh.temperature, fresh.top_p, fresh.max_tokens
                                ))
                            }
                            "creative" | "brainstorm" => {
                                cfg.temperature = 0.9;
                                cfg.top_p = 0.95;
                                self.agent.set_generation_config(cfg.clone());
                                t.ok(&format!(
                                    "Applied 'creative' preset (temp={:.2}, top_p={:.2}, max_tokens={}).",
                                    cfg.temperature, cfg.top_p, cfg.max_tokens
                                ))
                            }
                            "temp" | "temperature" => match val.and_then(|v| v.parse::<f64>().ok()) {
                                Some(temp) => {
                                    cfg.temperature = temp;
                                    let clamped = cfg.sanitized();
                                    self.agent.set_generation_config(clamped.clone());
                                    t.ok(&format!("Temperature set to {:.2}.", clamped.temperature))
                                }
                                None => t.warn("Usage: /tune temp <0.0..2.0>  (e.g. /tune temp 0.2)"),
                            },
                            "tokens" | "max_tokens" | "len" => match val.and_then(|v| v.parse::<usize>().ok()) {
                                Some(toks_n) => {
                                    cfg.max_tokens = toks_n;
                                    let clamped = cfg.sanitized();
                                    self.agent.set_generation_config(clamped.clone());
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
                let hist = self.agent.history().await;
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
                self.agent.clear_history().await;
                t.ok("Conversation history cleared. Ready for a fresh topic.")
            }

            ShellCommand::Tools => {
                let tools = self.agent.available_tools();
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
                let ctx = self.agent.context().await;
                let mut lines = vec![
                    t.section("Session Status"),
                    t.kv("Session ID", &ctx.session_id),
                    t.kv("Agent", self.agent.name()),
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
                lines.push(t.tip("Run /doctor for full health checks or /guide for a walkthrough."));
                lines.join("\n")
            }

            ShellCommand::Exit => {
                return Ok(ShellOutput {
                    text: t.dim("Goodbye — session history saved.").to_string(),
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
                let live_gen = self.agent.generation_config();
                let live_ctx = self.agent.context().await;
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
                self.agent.set_generation_config(fresh.generation.clone());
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

                // Propagate live changes immediately to Engine & Agent!
                if let Some(engine) = &self.engine {
                    engine.set_goal(updated_goal);
                }
                self.agent.set_generation_config(updated_gen);
                if let Some(m_id) = updated_model {
                    let _ = self.agent.set_model(&m_id).await;
                }

                Ok(format!(
                    "{}\n{}",
                    t.ok(&format!("Updated {summary}")),
                    t.tip("Run /config save to persist across sessions.")
                ))
            }
            other => Ok(t.warn(&format!(
                "Unknown /config action '{other}'. Use: /config [show | set <key> <val> | save | reset]"
            ))),
        }
    }

    async fn render_guide(&self) -> String {
        let t = &self.theme;
        let ctx = self.agent.context().await;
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
            t.section("Yggdryl Guided Quick-Start"),
            format!("  {}", t.dim("Everything adapts live to your machine — no manual mode switching needed.")),
            String::new(),
            format!("  {} {}", t.bold_cyan("1."), t.bold("Just start chatting")),
            format!("     Type any question directly. End a line with {} or use {} for multi-line prompts.", t.cyan("\\"), t.cyan("```")),
            String::new(),
            format!("  {} {}", t.bold_cyan("2."), t.bold("Build your pre-integrated fine-tuned local model")),
            format!("     {}  Rewrite, shrink & embed Yggdryl knowledge into yggdryl-local-q4", t.cyan(&format!("{:<26}", "/finetune"))),
            format!("     {}  Browse numbered local, tuned & cloud models", t.cyan(&format!("{:<26}", "/models"))),
            format!("     {}  Switch by ID, number, or prefix (recommended: {})", t.cyan(&format!("{:<26}", "/model 1")), t.green(&rec_model)),
            String::new(),
            format!("  {} {}", t.bold_cyan("3."), t.bold("Configure, tune & inspect resources")),
            format!("     {}  View, edit & persist unified core Config", t.cyan(&format!("{:<26}", "/config"))),
            format!("     {}  Switch generation presets (precise|balanced|creative)", t.cyan(&format!("{:<26}", "/tune precise"))),
            format!("     {}  Run a live 6-point system health check", t.cyan(&format!("{:<26}", "/doctor"))),
            format!("     {}  Normalize, hash & convert any URI/URL/URN/path", t.cyan(&format!("{:<26}", "/uri s3a://b/a//f.gguf"))),
            String::new(),
            format!("  {} {}", t.bold_cyan("4."), t.bold("Self-improve & manage memory")),
            format!("     {}  Rewrite & shrink any model (balanced|compact|ultra_shrink)", t.cyan(&format!("{:<26}", "/improve compact"))),
            format!("     {}  Compact categorized Arrow AI memory · /undo · /retry", t.cyan(&format!("{:<26}", "/compact"))),
            String::new(),
            format!("  {} {cloud_note}", t.dim("Cloud:")),
            t.tip("Press Tab at any / prompt for live completion & ghost hints. Type /help <cmd> for details."),
        ]
        .join("\n")
    }

    async fn render_doctor(&self) -> String {
        let t = &self.theme;
        let ctx = self.agent.context().await;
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

        // 2. Active Model
        match self.registry.get(&ctx.model_id) {
            Ok(m) => {
                let s = m.spec();
                if s.location.is_remote_endpoint() {
                    lines.push(format!(
                        "  {}",
                        t.ok(&format!("Active Model '{}' (cloud endpoint via {})", s.id, s.location.source_kind()))
                    ));
                } else if self.is_model_cached(s) {
                    lines.push(format!(
                        "  {}",
                        t.ok(&format!("Active Model '{}' cached locally (~{})", s.id, format_bytes(s.estimated_memory_bytes())))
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

        // 4. Arrow AI Memory
        if let Some(mem) = &self.memory {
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
            Some("Switch to a local model with `/model smollm2-135m-q4`, or set AWS_ACCESS_KEY_ID & AWS_SECRET_ACCESS_KEY.")
        } else if lower.contains("insufficient") || lower.contains("memory") || lower.contains("ram") {
            Some("Try a lighter model (`/model smollm2-135m-q4`) or run `/dram gc` and `/cache clear`.")
        } else if lower.contains("not found") && lower.contains("model") {
            Some("Run `/models` to see available model IDs and switch with `/model <id|#>`.")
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
                    println!("{}", self.theme.dim("Goodbye — session history saved."));
                    break;
                }
                Err(err) => {
                    return Err(Error::Shell(format!("readline failed: {err}")));
                }
            }
        }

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
