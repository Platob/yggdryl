//! Interactive Claude-CLI-like terminal `Shell` backed by `yggdryl` core.

use std::io::{self, Write};
use std::sync::Arc;

use rustyline::DefaultEditor;
use rustyline::error::ReadlineError;

use yggdryl::Runtime;
use yggdryl::agent::{BaseAgent, MoeRouter, RefinementConfig, SelfImprover};
use yggdryl::cache::BaseCache;
use yggdryl::engine::{BaseEngine, Engine, StreamCallback};
use yggdryl::error::{Error, Result};
use yggdryl::memory::{ArrowMemoryStore, DramPool};
use yggdryl::model::ModelRegistry;
use yggdryl::source::SourceRouter;
use yggdryl::uri::URL;

use crate::commands::{ShellCommand, help_text, parse_command};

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
}

impl Shell {
    /// Creates a new `Shell` from core trait objects.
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
        }
    }

    /// Creates a `Shell` directly from a core `Runtime`.
    pub fn from_runtime(runtime: Runtime) -> Self {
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
        }
    }

    /// Renders the startup banner summarizing active model, hardware tier, and live goal.
    pub async fn banner(&self) -> String {
        let ctx = self.agent.context().await;
        let hw_line = if let Some(engine) = &self.engine {
            let hw = engine.hardware_profile();
            format!(
                "{} | {} ({}P/{}L) | {:.1}/{:.1} GiB RAM free | Goal: {}",
                hw.tier,
                hw.cpu_brand,
                hw.physical_cores,
                hw.logical_cores,
                hw.available_memory_bytes as f64 / (1024.0 * 1024.0 * 1024.0),
                hw.total_memory_bytes as f64 / (1024.0 * 1024.0 * 1024.0),
                engine.goal()
            )
        } else {
            "Custom Engine".to_string()
        };

        format!(
            concat!(
                "\x1b[1;36m╭──────────────────────────────────────────────────────────────╮\x1b[0m\n",
                "\x1b[1;36m│\x1b[0m  \x1b[1mYggdryl\x1b[0m — Live Auto-Adaptive Local + Cloud Agent Shell      \x1b[1;36m│\x1b[0m\n",
                "\x1b[1;36m╰──────────────────────────────────────────────────────────────╯\x1b[0m\n",
                "  Model   : {}\n",
                "  Hardware: {}\n",
                "  Tips    : Type a message to chat, or /help for slash commands.\n"
            ),
            ctx.model_id, hw_line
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
            return self.execute_command(cmd).await;
        }

        let resp = match stream {
            Some(cb) => self.agent.respond_stream(trimmed, cb).await?,
            None => self.agent.respond(trimmed).await?,
        };

        let cache_tag = if resp.cached { " [cached]" } else { "" };
        let footer = format!(
            "[{} | {} | {}+{} tok | {} ms{}]",
            resp.model_id,
            resp.target,
            resp.usage.prompt_tokens,
            resp.usage.completion_tokens,
            resp.latency_ms,
            cache_tag
        );

        Ok(ShellOutput {
            text: resp.content,
            footer: Some(footer),
            should_exit: false,
        })
    }

    async fn execute_command(&self, cmd: ShellCommand) -> Result<ShellOutput> {
        let text = match cmd {
            ShellCommand::Help => help_text(),

            ShellCommand::Model(None) => {
                let ctx = self.agent.context().await;
                format!("Active model: {}", ctx.model_id)
            }
            ShellCommand::Model(Some(model_id)) => {
                let switched = self.agent.set_model(&model_id).await?;
                format!("Switched active model to '{switched}'.")
            }

            ShellCommand::Models => {
                let active = self.agent.context().await.model_id;
                let mut lines = vec!["Registered Models:".to_string()];
                for spec in self.registry.list() {
                    let marker = if spec.id == active { "*" } else { " " };
                    let mem = if spec.location.is_remote_endpoint() {
                        "cloud".to_string()
                    } else {
                        format!("~{} MiB", spec.estimated_memory_bytes() / (1024 * 1024))
                    };
                    lines.push(format!(
                        "  {marker} {:<20} {:<12} {:<10} {}",
                        spec.id,
                        spec.location.source_kind().to_string(),
                        mem,
                        spec.display_name
                    ));
                }
                lines.join("\n")
            }

            ShellCommand::Hardware => {
                if let Some(engine) = &self.engine {
                    let hw = engine.hardware_profile();
                    format!(
                        "Hardware Profile:\n  OS/Arch    : {}/{}\n  CPU        : {} ({} physical / {} logical)\n  Memory     : {:.2} GiB available / {:.2} GiB total\n  Accelerator: {}\n  Tier       : {}",
                        hw.os,
                        hw.arch,
                        hw.cpu_brand,
                        hw.physical_cores,
                        hw.logical_cores,
                        hw.available_memory_bytes as f64 / (1024.0 * 1024.0 * 1024.0),
                        hw.total_memory_bytes as f64 / (1024.0 * 1024.0 * 1024.0),
                        hw.accelerator,
                        hw.tier
                    )
                } else {
                    "Hardware telemetry requires generic Engine.".to_string()
                }
            }

            ShellCommand::Backends => {
                if let Some(engine) = &self.engine {
                    let snaps = engine.live_snapshots().await;
                    let mut lines = vec!["Live Backend Pool:".to_string()];
                    for s in snaps {
                        let lat = s
                            .ema_latency_ms
                            .map(|v| format!("{v:.0}ms"))
                            .unwrap_or_else(|| "-".to_string());
                        let tps = s
                            .ema_tokens_per_sec
                            .map(|v| format!("{v:.1} tok/s"))
                            .unwrap_or_else(|| "-".to_string());
                        lines.push(format!(
                            "  - {:<10} ({:<5}) status={:?} reqs={} lat={} speed={} warm={:?} cooldown={}",
                            s.name,
                            s.kind.to_string(),
                            s.status,
                            s.total_requests,
                            lat,
                            tps,
                            s.warm_models,
                            s.in_cooldown
                        ));
                    }
                    if let Some(last) = engine.last_placement() {
                        lines.push(format!("  Last Decision: {}", last.rationale));
                    }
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
                    format!("Cleared {removed} unpinned disk cache artifact(s) and response cache.")
                } else {
                    let d = self.cache.stats()?;
                    let mut out = format!(
                        "Disk Cache:\n  Entries  : {}\n  Usage    : {:.1} MiB / {:.1} MiB\n  Hits/Miss: {}/{} ({:.0}%)\n  Evictions: {}",
                        d.entry_count,
                        d.total_bytes as f64 / (1024.0 * 1024.0),
                        d.max_bytes as f64 / (1024.0 * 1024.0),
                        d.hits,
                        d.misses,
                        d.hit_rate() * 100.0,
                        d.evictions
                    );
                    if let Some(engine) = &self.engine {
                        let r = engine.response_cache().stats();
                        out.push_str(&format!(
                            "\nResponse Cache:\n  Entries  : {}/{}\n  Hits/Miss: {}/{}\n  Tokens Saved: {}",
                            r.entries, r.capacity, r.hits, r.misses, r.tokens_saved
                        ));
                    }
                    out
                }
            }

            ShellCommand::Memory { compact } => {
                if let Some(mem) = &self.memory {
                    if compact {
                        let rep = mem.compact_async().await?;
                        format!(
                            "Arrow IPC Memory Compacted:\n  Records : {} -> {} (dedup={}, condensed={})\n  DRAM Arc: {}\n  Written : {} bytes",
                            rep.records_before,
                            rep.records_after,
                            rep.deduplicated,
                            rep.condensed,
                            rep.archived_to_dram,
                            rep.arrow_bytes_written
                        )
                    } else {
                        let s = mem.stats();
                        let cats = if s.by_category.is_empty() {
                            "none".to_string()
                        } else {
                            s.by_category
                                .iter()
                                .map(|(k, v)| format!("{k}={v}"))
                                .collect::<Vec<_>>()
                                .join(", ")
                        };
                        format!(
                            "Arrow IPC AI Memory:\n  URI        : {}\n  Records    : {} (~{} tokens)\n  Categories : {}\n  Compactions: {}\n  Arrow File : {} bytes",
                            s.storage_uri,
                            s.total_records,
                            s.total_tokens,
                            cats,
                            s.compactions,
                            s.last_arrow_bytes
                        )
                    }
                } else {
                    "Arrow IPC memory requires Runtime initialization.".to_string()
                }
            }

            ShellCommand::Dram { gc } => {
                if let Some(dram) = &self.dram {
                    if gc {
                        let rep = dram.gc().await?;
                        format!(
                            "DRAM GC Complete:\n  Expired  : {}\n  Evicted  : {}\n  Orphans  : {}\n  Reclaimed: {} bytes",
                            rep.expired_removed,
                            rep.evicted_for_budget,
                            rep.orphans_swept,
                            rep.reclaimed_bytes
                        )
                    } else {
                        let s = dram.stats();
                        format!(
                            "Tiered Auto-Spilling DRAM Pool:\n  Dir       : {}\n  GPU Budget: {:.1} MiB\n  RAM Tier  : {:.2} MiB / {:.1} MiB ({} entries)\n  Disk DRAM : {:.2} MiB / {:.1} MiB ({} entries)\n  Spills/Pro: {}/{} | GC Runs: {} ({} bytes reclaimed)",
                            dram.dram_dir().display(),
                            s.gpu_budget_bytes as f64 / (1024.0 * 1024.0),
                            s.ram_used_bytes as f64 / (1024.0 * 1024.0),
                            s.ram_cap_bytes as f64 / (1024.0 * 1024.0),
                            s.ram_entries,
                            s.disk_used_bytes as f64 / (1024.0 * 1024.0),
                            s.disk_cap_bytes as f64 / (1024.0 * 1024.0),
                            s.disk_entries,
                            s.total_spills,
                            s.total_promotions,
                            s.gc_runs,
                            s.gc_reclaimed_bytes
                        )
                    }
                } else {
                    "DRAM pool requires Runtime initialization.".to_string()
                }
            }

            ShellCommand::Experts => {
                if let Some(moe) = &self.moe {
                    let mut lines = vec!["Mixture-of-Experts Router:".to_string()];
                    for snap in moe.snapshots() {
                        lines.push(format!(
                            "  - {:<17} expert={:<16} reqs={:<4} ema_lat={:>6.0}ms qual={:.2} models={:?}",
                            snap.profile.category.as_str(),
                            snap.profile.name,
                            snap.telemetry.requests,
                            snap.telemetry.ema_latency_ms,
                            snap.telemetry.ema_quality,
                            snap.profile.preferred_models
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
                    Some(m) => m,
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
                format!(
                    "Self-Improvement Model Refinement Complete:\n  Model ID   : {}\n  Source     : {}\n  Target URL : {}\n  Tensors    : {}\n  Footprint  : {:.2} MiB f32 -> {:.2} MiB Arrow IPC ({:.2}x shrink)\n  Sparsity   : {:.1}% | Cosine Sim: {:.4} | RMSE: {:.5}",
                    rep.refined_model_id,
                    rep.source_url,
                    rep.target_url,
                    rep.tensors_refined,
                    rep.original_f32_bytes as f64 / (1024.0 * 1024.0),
                    rep.refined_bytes as f64 / (1024.0 * 1024.0),
                    rep.compression_ratio,
                    rep.mean_sparsity * 100.0,
                    rep.mean_cosine_similarity,
                    rep.mean_rmse
                )
            }

            ShellCommand::Goal(goal_opt) => {
                if let Some(engine) = &self.engine {
                    if let Some(goal) = goal_opt {
                        engine.set_goal(goal);
                        format!("Live optimization goal updated to '{goal}'.")
                    } else {
                        format!("Current live optimization goal: {}", engine.goal())
                    }
                } else {
                    "Optimization goal control requires generic Engine.".to_string()
                }
            }

            ShellCommand::System(prompt_opt) => {
                if let Some(prompt) = prompt_opt {
                    self.agent.set_system_prompt(prompt).await;
                    "System prompt updated.".to_string()
                } else {
                    let ctx = self.agent.context().await;
                    format!("System prompt:\n{}", ctx.system_prompt)
                }
            }

            ShellCommand::History => {
                let hist = self.agent.history().await;
                if hist.is_empty() {
                    "Conversation history is empty.".to_string()
                } else {
                    hist.iter()
                        .enumerate()
                        .map(|(i, m)| format!("[{}] {}: {}", i + 1, m.role, m.content))
                        .collect::<Vec<_>>()
                        .join("\n")
                }
            }

            ShellCommand::Clear => {
                self.agent.clear_history().await;
                "Conversation history cleared.".to_string()
            }

            ShellCommand::Tools => {
                let tools = self.agent.available_tools();
                if tools.is_empty() {
                    "No tools registered.".to_string()
                } else {
                    let mut lines = vec!["Registered Tools:".to_string()];
                    for (name, desc) in tools {
                        lines.push(format!("  - {:<16} {}", name, desc));
                    }
                    lines.join("\n")
                }
            }

            ShellCommand::Status => {
                let ctx = self.agent.context().await;
                let mut out = format!(
                    "Session Status:\n  Session ID : {}\n  Agent      : {}\n  Model      : {}\n  Context    : {} msgs (~{}/{} tokens)",
                    ctx.session_id,
                    self.agent.name(),
                    ctx.model_id,
                    ctx.message_count,
                    ctx.estimated_tokens,
                    ctx.max_context_tokens
                );
                if let Some(engine) = &self.engine {
                    let m = engine.metrics();
                    out.push_str(&format!(
                        "\n  Goal       : {}\n  Requests   : {} total ({} local, {} cloud, {} cache)\n  Tokens Gen : {}",
                        engine.goal(),
                        m.total_requests,
                        m.local_requests,
                        m.remote_requests,
                        m.cache_hits,
                        m.total_tokens_generated
                    ));
                }
                out
            }

            ShellCommand::Exit => {
                return Ok(ShellOutput {
                    text: "Goodbye.".to_string(),
                    footer: None,
                    should_exit: true,
                });
            }

            ShellCommand::Unknown(msg) => msg,
        };

        Ok(ShellOutput {
            text,
            footer: None,
            should_exit: false,
        })
    }

    /// Launches the interactive Claude-CLI-like terminal loop using `rustyline`.
    pub async fn run_interactive(&self) -> Result<()> {
        println!("{}", self.banner().await);

        let mut rl = DefaultEditor::new()
            .map_err(|e| Error::Shell(format!("failed to initialize terminal editor: {e}")))?;

        loop {
            let prompt = "\x1b[1;32myggdryl\x1b[0m \x1b[1;36m❯\x1b[0m ";
            match rl.readline(prompt) {
                Ok(line) => {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let _ = rl.add_history_entry(trimmed);

                    let is_command = trimmed.starts_with('/');
                    let stream_cb: Option<StreamCallback> = if is_command {
                        None
                    } else {
                        Some(Arc::new(|chunk| {
                            if !chunk.delta.is_empty() {
                                print!("{}", chunk.delta);
                                let _ = io::stdout().flush();
                            }
                        }))
                    };

                    match self.handle_line(trimmed, stream_cb).await {
                        Ok(out) => {
                            if is_command {
                                if !out.text.is_empty() {
                                    println!("{}", out.text);
                                }
                            } else {
                                println!();
                                if let Some(footer) = out.footer {
                                    println!("\x1b[2m{footer}\x1b[0m");
                                }
                            }
                            if out.should_exit {
                                break;
                            }
                        }
                        Err(err) => {
                            eprintln!("\x1b[1;31merror:\x1b[0m {err}");
                        }
                    }
                }
                Err(ReadlineError::Interrupted) => {
                    println!("^C (type /exit to quit)");
                }
                Err(ReadlineError::Eof) => {
                    println!("Goodbye.");
                    break;
                }
                Err(err) => {
                    return Err(Error::Shell(format!("readline failed: {err}")));
                }
            }
        }
        Ok(())
    }
}
