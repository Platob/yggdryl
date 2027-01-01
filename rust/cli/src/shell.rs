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
use yggdryl::agent::{BaseAgent, MoeRouter, RefinementConfig, SelfImprover};
use yggdryl::cache::BaseCache;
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
        match spec.location.to_uri("us-east-1") {
            Ok(key) => matches!(self.cache.get(&key), Ok(Some(_))),
            Err(_) => false,
        }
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
        if self.is_model_cached(spec) {
            t.green("✓ cached")
        } else {
            t.dim("↓ downloads on first use")
        }
    }

    /// Returns registered models sorted ergonomically:
    /// 1. Cached local models (ready instantly)
    /// 2. Uncached local models (ascending memory footprint)
    /// 3. Remote cloud endpoints (alphabetical)
    fn ordered_models(&self) -> Vec<yggdryl::model::ModelSpec> {
        let mut specs = self.registry.list();
        specs.sort_by(|a, b| {
            let rank = |s: &yggdryl::model::ModelSpec| -> (u8, u64) {
                if s.location.is_remote_endpoint() {
                    (2, u64::MAX)
                } else if self.is_model_cached(s) {
                    (0, s.estimated_memory_bytes())
                } else {
                    (1, s.estimated_memory_bytes())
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
                    let badge = self.model_cache_badge(&switched);
                    let mut lines = vec![format!(
                        "{}  {badge}",
                        t.ok(&format!("Switched active model to '{}'", t.bold(&switched)))
                    )];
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

            ShellCommand::Improve {
                model_id,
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
                let model = self.registry.get(&id)?;
                let artifact = source.resolve_any(model.spec(), None).await?;
                let weights_path = artifact.weights_path.ok_or_else(|| {
                    Error::Engine(format!("model '{id}' has no local weight artifact to refine"))
                })?;
                let src_url = URL::from_local_path(&weights_path);
                let dst_url = match target_url {
                    Some(u) => URL::parse(&u)?,
                    None => SelfImprover::default_refined_url(&id),
                };
                let rep = improver
                    .refine_gguf_model(&id, &src_url, &dst_url, &RefinementConfig::default())
                    .await?;
                [
                    t.section("Self-Improvement Model Refinement Complete"),
                    t.kv("Model ID", &t.bold(&rep.refined_model_id)),
                    t.kv("Source", &rep.source_url.to_string()),
                    t.kv("Target URL", &t.cyan(&rep.target_url.to_string())),
                    t.kv("Tensors", &rep.tensors_refined.to_string()),
                    t.kv(
                        "Footprint",
                        &format!(
                            "{} f32 -> {} Arrow IPC ({})",
                            format_bytes(rep.original_f32_bytes),
                            format_bytes(rep.refined_bytes),
                            t.bold_green(&format!("{:.2}x shrink", rep.compression_ratio))
                        ),
                    ),
                    t.kv(
                        "Quality",
                        &format!(
                            "sparsity={:.1}% · cosine={:.4} · rmse={:.5}",
                            rep.mean_sparsity * 100.0,
                            rep.mean_cosine_similarity,
                            rep.mean_rmse
                        ),
                    ),
                ]
                .join("\n")
            }

            ShellCommand::Goal(goal_opt) => {
                if let Some(engine) = &self.engine {
                    if let Some(goal) = goal_opt {
                        engine.set_goal(goal);
                        format!(
                            "{}\n{}",
                            t.ok(&format!("Live optimization goal set to '{}'", t.bold_cyan(&goal.to_string()))),
                            t.tip("Run /backends to inspect pool ranking or /retry to re-run your last prompt.")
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
            format!("  {} {}", t.bold_cyan("2."), t.bold("Explore & switch models effortlessly")),
            format!("     {}  Browse numbered local & cloud models", t.cyan(&format!("{:<26}", "/models"))),
            format!("     {}  Switch by ID, number, or prefix (recommended: {})", t.cyan(&format!("{:<26}", "/model 1")), t.green(&rec_model)),
            format!("     {}  Re-run your last prompt on the newly selected model", t.cyan(&format!("{:<26}", "/retry"))),
            String::new(),
            format!("  {} {}", t.bold_cyan("3."), t.bold("Tune live routing, sampling & URIs")),
            format!("     {}  Optimize for speed, cost, balance, or quality", t.cyan(&format!("{:<26}", "/goal low_latency"))),
            format!("     {}  Switch generation presets (precise|balanced|creative)", t.cyan(&format!("{:<26}", "/tune precise"))),
            format!("     {}  Run a live 6-point system health check", t.cyan(&format!("{:<26}", "/doctor"))),
            format!("     {}  Normalize, hash & convert any URI/URL/URN/path", t.cyan(&format!("{:<26}", "/uri s3a://b/a//f.gguf"))),
            String::new(),
            format!("  {} {}", t.bold_cyan("4."), t.bold("Self-improve & manage memory")),
            format!("     {}  Refine & shrink a local model into Arrow IPC", t.cyan(&format!("{:<26}", format!("/improve {}", ctx.model_id)))),
            format!("     {}  Compact categorized Arrow AI memory", t.cyan(&format!("{:<26}", "/compact"))),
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
