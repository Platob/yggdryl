//! Slash command catalog, parser, fuzzy typo suggester, and categorized help renderer
//! for the modern Claude-CLI-like Yggdryl `Shell`.

use yggdryl::config::OptimizationGoal;

use crate::style::Theme;

/// Logical group for organizing `/help` cleanly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandCategory {
    Chat,
    Models,
    System,
    Guidance,
}

impl CommandCategory {
    pub const fn title(&self) -> &'static str {
        match self {
            Self::Chat => "Chat & Session",
            Self::Models => "Models & Routing",
            Self::System => "System, Storage & URIs",
            Self::Guidance => "Guidance & Diagnostics",
        }
    }

    pub const ALL: &'static [Self] = &[
        Self::Chat,
        Self::Models,
        Self::System,
        Self::Guidance,
    ];
}

/// Metadata entry for each slash command (single source of truth for help, completion & hints).
#[derive(Debug, Clone, Copy)]
pub struct CommandSpec {
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    pub args: &'static str,
    pub summary: &'static str,
    pub example: &'static str,
    pub category: CommandCategory,
}

/// Complete catalog of Yggdryl slash commands.
pub const COMMAND_SPECS: &[CommandSpec] = &[
    // Chat & Session
    CommandSpec {
        name: "retry",
        aliases: &["again", "r"],
        args: "",
        summary: "Regenerate your last turn cleanly (handy after /model or /tune)",
        example: "/retry",
        category: CommandCategory::Chat,
    },
    CommandSpec {
        name: "undo",
        aliases: &["back"],
        args: "",
        summary: "Remove the last user + assistant turn from conversation history",
        example: "/undo",
        category: CommandCategory::Chat,
    },
    CommandSpec {
        name: "history",
        aliases: &["hist"],
        args: "",
        summary: "Show current conversation turns",
        example: "/history",
        category: CommandCategory::Chat,
    },
    CommandSpec {
        name: "clear",
        aliases: &["reset", "new"],
        args: "",
        summary: "Start a fresh conversation (clears history)",
        example: "/clear",
        category: CommandCategory::Chat,
    },
    CommandSpec {
        name: "compact",
        aliases: &[],
        args: "",
        summary: "Compact Arrow AI memory and reclaim context space",
        example: "/compact",
        category: CommandCategory::Chat,
    },
    CommandSpec {
        name: "system",
        aliases: &["sys"],
        args: "[prompt]",
        summary: "View or update the agent system prompt",
        example: "/system You are a concise Rust mentor.",
        category: CommandCategory::Chat,
    },
    CommandSpec {
        name: "agents",
        aliases: &["swarm"],
        args: "",
        summary: "List all agents (custom/forked, templates, tuned & raw model defaults)",
        example: "/agents",
        category: CommandCategory::Chat,
    },
    CommandSpec {
        name: "agent",
        aliases: &["use", "a"],
        args: "[#|name|uri|new|fork|tree|child|delegate]",
        summary: "Choose, create, fork/template, inspect tree, CRUD nested children or delegate via @A2A",
        example: "/agent 1   or   /agent fork my-branch   or   /agent tree   or   /agent delegate <task>",
        category: CommandCategory::Chat,
    },
    CommandSpec {
        name: "auto",
        aliases: &["autonomous", "mode"],
        args: "[on|off]",
        summary: "Toggle Autonomous vs Guided mode (critical-only escalations when on)",
        example: "/auto on",
        category: CommandCategory::Chat,
    },
    CommandSpec {
        name: "stats",
        aliases: &["cost", "usage"],
        args: "",
        summary: "Show token stats, A2A/prompt savings & simulated cloud pricing ($)",
        example: "/stats",
        category: CommandCategory::Chat,
    },
    CommandSpec {
        name: "tune",
        aliases: &["gen"],
        args: "[preset|key val]",
        summary: "Tune temperature/max_tokens live (precise|creative|temp|tokens|reset)",
        example: "/tune precise   or   /tune temp 0.2   or   /tune tokens 512",
        category: CommandCategory::Chat,
    },
    CommandSpec {
        name: "exit",
        aliases: &["quit", "q"],
        args: "",
        summary: "Exit the shell (saves active agent & command history)",
        example: "/exit",
        category: CommandCategory::Chat,
    },
    // Models & Routing
    CommandSpec {
        name: "models",
        aliases: &["ls"],
        args: "",
        summary: "List numbered raw (hf), rewritten/tuned & cloud (aws) binary models",
        example: "/models",
        category: CommandCategory::Models,
    },
    CommandSpec {
        name: "model",
        aliases: &["m"],
        args: "[id|#|prefix]",
        summary: "Show or switch the binary model backing the active agent",
        example: "/model 1   or   /model yggdryl",
        category: CommandCategory::Models,
    },
    CommandSpec {
        name: "reflections",
        aliases: &["rfl", "feed"],
        args: "[limit]",
        summary: "Show centralized streaming reflections, critiques & A2A exchanges",
        example: "/reflections 15",
        category: CommandCategory::Models,
    },
    CommandSpec {
        name: "goal",
        aliases: &["optimize", "route"],
        args: "[objective]",
        summary: "Show or set live routing goal (balanced|low_latency|low_cost|max_quality)",
        example: "/goal low_latency",
        category: CommandCategory::Models,
    },
    CommandSpec {
        name: "backends",
        aliases: &["pool"],
        args: "",
        summary: "Show live backend pool health, warm models, latency & speed",
        example: "/backends",
        category: CommandCategory::Models,
    },
    CommandSpec {
        name: "experts",
        aliases: &["moe"],
        args: "",
        summary: "Show Mixture-of-Experts routing profiles & telemetry",
        example: "/experts",
        category: CommandCategory::Models,
    },
    CommandSpec {
        name: "finetune",
        aliases: &["project-model", "ft"],
        args: "[base] [preset]",
        summary: "Build & activate pre-integrated Yggdryl local model (yggdryl-local-q4)",
        example: "/finetune smollm2-135m-q4 yggdryl_tuned",
        category: CommandCategory::Models,
    },
    CommandSpec {
        name: "consolidate",
        aliases: &["distill"],
        args: "[base_model]",
        summary: "Distill Arrow memory + corrections into rewritten model & purge heavy context",
        example: "/consolidate smollm2-135m-q4",
        category: CommandCategory::Models,
    },
    CommandSpec {
        name: "benchmark",
        aliases: &["bench"],
        args: "[base] [refined]",
        summary: "Benchmark raw base vs refined project model on live prompts & footprint",
        example: "/benchmark smollm2-135m-q4 yggdryl-local-q4",
        category: CommandCategory::Models,
    },
    CommandSpec {
        name: "improve",
        aliases: &["refine", "shrink"],
        args: "[model] [preset] [url]",
        summary: "Rewrite & shrink a model into runnable GGUF + Arrow IPC (local or AWS URL)",
        example: "/improve smollm2-135m-q4 compact",
        category: CommandCategory::Models,
    },
    // System, Storage & URIs
    CommandSpec {
        name: "config",
        aliases: &["cfg", "settings"],
        args: "[show|set|save|reset]",
        summary: "Inspect, modify, or persist unified core Config (~/.cache/yggdryl/config.json)",
        example: "/config set refinement.preset compact   or   /config save",
        category: CommandCategory::System,
    },
    CommandSpec {
        name: "status",
        aliases: &["st"],
        args: "",
        summary: "Show compact session, engine, hardware & cache overview",
        example: "/status",
        category: CommandCategory::System,
    },
    CommandSpec {
        name: "hardware",
        aliases: &["hw"],
        args: "",
        summary: "Show detected CPU, RAM, GPU accelerator & compute tier",
        example: "/hardware",
        category: CommandCategory::System,
    },
    CommandSpec {
        name: "cache",
        aliases: &[],
        args: "[clear]",
        summary: "Show disk & response cache usage (or clear unpinned entries)",
        example: "/cache clear",
        category: CommandCategory::System,
    },
    CommandSpec {
        name: "memory",
        aliases: &["mem", "ai"],
        args: "[compact]",
        summary: "Show categorized Arrow IPC AI memory (or run compaction)",
        example: "/memory compact",
        category: CommandCategory::System,
    },
    CommandSpec {
        name: "dram",
        aliases: &["spill"],
        args: "[gc]",
        summary: "Show tiered GPU/RAM/Disk DRAM pool stats (or run GC)",
        example: "/dram gc",
        category: CommandCategory::System,
    },
    CommandSpec {
        name: "uri",
        aliases: &["id", "inspect"],
        args: "<identifier>",
        summary: "Parse, normalize, hash & convert any URI, URL, URN, ARN or path",
        example: "/uri s3a://bucket/models//smol.gguf?b=2&a=1",
        category: CommandCategory::System,
    },
    // Guidance & Diagnostics
    CommandSpec {
        name: "guide",
        aliases: &["start", "tour", "quickstart"],
        args: "",
        summary: "Tailored quick-start guide for your machine & active session",
        example: "/guide",
        category: CommandCategory::Guidance,
    },
    CommandSpec {
        name: "doctor",
        aliases: &["check", "diag"],
        args: "",
        summary: "Run live health checks across hardware, cache, memory & cloud",
        example: "/doctor",
        category: CommandCategory::Guidance,
    },
    CommandSpec {
        name: "tools",
        aliases: &[],
        args: "",
        summary: "List autonomous tools available to the agent",
        example: "/tools",
        category: CommandCategory::Guidance,
    },
    CommandSpec {
        name: "help",
        aliases: &["h", "?"],
        args: "[command]",
        summary: "Show grouped commands or detailed usage for one command",
        example: "/help model",
        category: CommandCategory::Guidance,
    },
];

/// Structured slash commands recognized by `Shell`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellCommand {
    /// Bare `/` launcher showing the most useful commands at a glance.
    QuickMenu,
    /// Display command reference (or focused help for a single command).
    Help(Option<String>),
    /// Tailored interactive quick-start guide.
    Guide,
    /// Live 6-point health & readiness diagnostics.
    Doctor,
    /// Re-run the last user prompt cleanly (replacing the previous turn).
    Retry,
    /// Remove the last user + assistant turn from conversation history.
    Undo,
    /// Show active model or switch to another model ID, 1-based number, or prefix.
    Model(Option<String>),
    /// List all registered `hf` and `aws` models.
    Models,
    /// Show detected host hardware profile and compute tier.
    Hardware,
    /// Show live backend pool telemetry, warmness, EMA speed, and cooldown status.
    Backends,
    /// Show disk & response cache stats, or clear (`/cache [clear]`).
    Cache { clear: bool },
    /// Show Arrow IPC AI memory stats or trigger async auto-compaction (`/memory [compact]`).
    Memory { compact: bool },
    /// Show GPU/RAM/Disk DRAM pool stats or trigger garbage collection (`/dram [gc]`).
    Dram { gc: bool },
    /// Inspect, normalize, hash, and convert any URI/URL/URN/path (`/uri <id>`).
    Uri(Option<String>),
    /// List Mixture-of-Experts profiles and live per-category telemetry (`/experts`).
    Experts,
    /// List all agents (custom/forked, templates, tuned & raw model defaults).
    Agents,
    /// Choose, create, fork/template, inspect tree, CRUD nested children, route, optimize, or delegate via @A2A.
    Agent(Option<String>),
    /// Toggle Autonomous vs Guided mode (`/auto [on|off]`).
    Auto(Option<String>),
    /// Show token stats & simulated cloud pricing (`/stats`).
    Stats,
    /// Show centralized streaming reflections & A2A exchanges (`/reflections [limit]`).
    Reflections(Option<usize>),
    /// Distill Arrow memory + corrections into rewritten GGUF model & purge heavy context.
    Consolidate(Option<String>),
    /// Benchmark raw base vs refined project-tuned model (`/benchmark [base] [refined]`).
    Benchmark {
        base_model: Option<String>,
        refined_model: Option<String>,
    },
    /// Build & activate the pre-integrated Yggdryl project-optimized local model (`/finetune [base] [preset]`).
    FineTune {
        base_model: Option<String>,
        preset: Option<String>,
    },
    /// Self-improve, rewrite & shrink a model (`/improve [model_id] [preset] [target_url]`).
    Improve {
        model_id: Option<String>,
        preset: Option<String>,
        target_url: Option<String>,
    },
    /// Inspect, modify, or persist unified core `Config` (`/config [show|set <k> <v>|save|reset]`).
    Config(Option<String>),
    /// Show or set live optimization goal (`/goal [balanced|low_latency|low_cost|max_quality]`).
    Goal(Option<OptimizationGoal>),
    /// Show or update the agent system prompt (`/system [prompt]`).
    System(Option<String>),
    /// Show or tune live generation settings (`/tune [precise|balanced|creative|temp|tokens|reset]`).
    Tune(Option<String>),
    /// Display conversation history.
    History,
    /// Clear conversation history.
    Clear,
    /// List registered autonomous tools.
    Tools,
    /// Show session, live engine, hardware, and cache summary.
    Status,
    /// Exit the shell.
    Exit,
    /// Unrecognized slash command or invalid argument (with smart suggestions).
    Unknown(String),
}

/// Finds a `CommandSpec` by canonical name or alias.
pub fn find_command_spec(raw: &str) -> Option<&'static CommandSpec> {
    let needle = raw.trim().trim_start_matches('/').to_ascii_lowercase();
    COMMAND_SPECS.iter().find(|s| {
        s.name == needle || s.aliases.iter().any(|a| *a == needle)
    })
}

/// Returns up to 3 closest command names for typo recovery (`Did you mean ...?`).
pub fn suggest_commands(raw: &str) -> Vec<&'static str> {
    let needle = raw.trim().trim_start_matches('/').to_ascii_lowercase();
    if needle.is_empty() {
        return vec!["help", "guide", "models"];
    }
    let mut scored: Vec<(usize, &'static str)> = COMMAND_SPECS
        .iter()
        .map(|s| {
            let dist = if s.name.starts_with(&needle) {
                0
            } else {
                levenshtein(&needle, s.name)
            };
            (dist, s.name)
        })
        .filter(|(d, _)| *d <= 3)
        .collect();
    scored.sort_by_key(|(d, name)| (*d, *name));
    scored.into_iter().take(3).map(|(_, n)| n).collect()
}

/// Parses a line starting with `/` into a `ShellCommand`. Returns `None` for normal chat prompts.
pub fn parse_command(input: &str) -> Option<ShellCommand> {
    let trimmed = input.trim();
    if !trimmed.starts_with('/') {
        return None;
    }

    let rest = trimmed[1..].trim();
    if rest.is_empty() {
        return Some(ShellCommand::QuickMenu);
    }

    let mut parts = rest.splitn(2, char::is_whitespace);
    let cmd = parts.next().unwrap_or("").to_ascii_lowercase();
    let arg = parts.next().map(str::trim).filter(|s| !s.is_empty());

    let parsed = match cmd.as_str() {
        "help" | "h" | "?" => ShellCommand::Help(arg.map(ToString::to_string)),
        "guide" | "start" | "tour" | "quickstart" => ShellCommand::Guide,
        "doctor" | "check" | "diag" => ShellCommand::Doctor,
        "retry" | "again" | "r" => ShellCommand::Retry,
        "undo" | "back" => ShellCommand::Undo,
        "agents" | "swarm" => match arg {
            None => ShellCommand::Agents,
            Some(rest) => ShellCommand::Agent(Some(rest.to_string())),
        },
        "agent" | "use" | "a" => ShellCommand::Agent(arg.map(ToString::to_string)),
        "auto" | "autonomous" | "mode" => ShellCommand::Auto(arg.map(ToString::to_string)),
        "stats" | "cost" | "usage" => ShellCommand::Stats,
        "reflections" | "rfl" | "feed" => {
            ShellCommand::Reflections(arg.and_then(|s| s.parse::<usize>().ok()))
        }
        "consolidate" | "distill" => ShellCommand::Consolidate(arg.map(ToString::to_string)),
        "benchmark" | "bench" => {
            let mut toks = arg.unwrap_or("").split_whitespace();
            ShellCommand::Benchmark {
                base_model: toks.next().map(ToString::to_string),
                refined_model: toks.next().map(ToString::to_string),
            }
        }
        "model" | "m" => ShellCommand::Model(arg.map(ToString::to_string)),
        "models" | "ls" => ShellCommand::Models,
        "hardware" | "hw" => ShellCommand::Hardware,
        "backends" | "pool" => ShellCommand::Backends,
        "cache" => ShellCommand::Cache {
            clear: arg
                .map(|a| matches!(a.to_ascii_lowercase().as_str(), "clear" | "purge" | "reset"))
                .unwrap_or(false),
        },
        "compact" => ShellCommand::Memory { compact: true },
        "memory" | "mem" | "ai" => ShellCommand::Memory {
            compact: arg
                .map(|a| matches!(a.to_ascii_lowercase().as_str(), "compact" | "compress"))
                .unwrap_or(false),
        },
        "dram" | "spill" => ShellCommand::Dram {
            gc: arg
                .map(|a| matches!(a.to_ascii_lowercase().as_str(), "gc" | "clean" | "sweep"))
                .unwrap_or(false),
        },
        "uri" | "id" | "inspect" => ShellCommand::Uri(arg.map(ToString::to_string)),
        "experts" | "moe" => ShellCommand::Experts,
        "finetune" | "project-model" | "ft" => {
            let mut toks = arg.unwrap_or("").split_whitespace();
            let first = toks.next().map(ToString::to_string);
            let second = toks.next().map(ToString::to_string);
            // Allow `/finetune compact` (preset-only) or `/finetune smollm2-135m-q4 compact`
            let (base_model, preset) = match (&first, &second) {
                (Some(f), None)
                    if f.parse::<yggdryl::agent::RefinementPreset>().is_ok()
                        || f.parse::<yggdryl::agent::QuantBits>().is_ok() =>
                {
                    (None, Some(f.clone()))
                }
                _ => (first, second),
            };
            ShellCommand::FineTune { base_model, preset }
        }
        "improve" | "refine" | "shrink" => {
            let toks: Vec<&str> = arg.unwrap_or("").split_whitespace().collect();
            let mut model_id: Option<String> = None;
            let mut preset: Option<String> = None;
            let mut target_url: Option<String> = None;
            for tok in toks {
                if tok.contains("://") || tok.ends_with(".arrow") || tok.ends_with(".gguf") {
                    target_url = Some(tok.to_string());
                } else if preset.is_none()
                    && (tok.parse::<yggdryl::agent::RefinementPreset>().is_ok()
                        || tok.parse::<yggdryl::agent::QuantBits>().is_ok())
                {
                    preset = Some(tok.to_string());
                } else if model_id.is_none() {
                    model_id = Some(tok.to_string());
                } else if target_url.is_none() {
                    target_url = Some(tok.to_string());
                }
            }
            ShellCommand::Improve {
                model_id,
                preset,
                target_url,
            }
        }
        "config" | "cfg" | "settings" => ShellCommand::Config(arg.map(ToString::to_string)),
        "goal" | "optimize" | "route" => match arg {
            None => ShellCommand::Goal(None),
            Some(raw) => match raw.parse::<OptimizationGoal>() {
                Ok(goal) => ShellCommand::Goal(Some(goal)),
                Err(msg) => ShellCommand::Unknown(format!(
                    "{msg}\n  Valid goals: balanced · low_latency · low_cost · max_quality"
                )),
            },
        },
        "system" | "sys" => ShellCommand::System(arg.map(ToString::to_string)),
        "tune" | "gen" => ShellCommand::Tune(arg.map(ToString::to_string)),
        "history" | "hist" => ShellCommand::History,
        "clear" | "reset" | "new" => ShellCommand::Clear,
        "tools" => ShellCommand::Tools,
        "status" | "st" => ShellCommand::Status,
        "exit" | "quit" | "q" => ShellCommand::Exit,
        other => {
            let suggestions = suggest_commands(other);
            if suggestions.is_empty() {
                ShellCommand::Unknown(format!(
                    "Unknown command '/{other}'. Type /help for all commands or /guide for a tour."
                ))
            } else {
                let joined = suggestions
                    .iter()
                    .map(|s| format!("/{s}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                ShellCommand::Unknown(format!(
                    "Unknown command '/{other}'. Did you mean {joined}? (Type /help for all commands)"
                ))
            }
        }
    };

    Some(parsed)
}

/// Renders the plain-text grouped `/help` reference (backwards-compatible public API).
pub fn help_text() -> String {
    render_help(&Theme::plain(), None)
}

/// Renders categorized `/help` or detailed single-command help (`/help <cmd>`).
pub fn render_help(theme: &Theme, topic: Option<&str>) -> String {
    if let Some(raw) = topic {
        if let Some(spec) = find_command_spec(raw) {
            let aliases = if spec.aliases.is_empty() {
                "none".to_string()
            } else {
                spec.aliases
                    .iter()
                    .map(|a| format!("/{a}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let usage = if spec.args.is_empty() {
                format!("/{}", spec.name)
            } else {
                format!("/{} {}", spec.name, spec.args)
            };
            return [
                theme.section(&format!("Command /{}", spec.name)),
                theme.kv("Usage", &theme.bold_cyan(&usage)),
                theme.kv("Summary", spec.summary),
                theme.kv("Aliases", &aliases),
                theme.kv("Example", &theme.green(spec.example)),
            ]
            .join("\n");
        }
        let suggestions = suggest_commands(raw);
        let hint = if suggestions.is_empty() {
            "Type /help to see all commands.".to_string()
        } else {
            format!(
                "Did you mean {}?",
                suggestions
                    .iter()
                    .map(|s| format!("/{s}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        return format!("No help entry for '{raw}'. {hint}");
    }

    let mut lines = Vec::new();
    for (idx, cat) in CommandCategory::ALL.iter().enumerate() {
        if idx > 0 {
            lines.push(String::new());
        }
        lines.push(theme.section(cat.title()));
        for spec in COMMAND_SPECS.iter().filter(|s| s.category == *cat) {
            let cmd_col = if spec.args.is_empty() {
                format!("/{}", spec.name)
            } else {
                format!("/{} {}", spec.name, spec.args)
            };
            lines.push(format!(
                "  {}  {}",
                theme.cyan(&format!("{cmd_col:<24}")),
                spec.summary
            ));
        }
    }
    lines.push(String::new());
    lines.push(theme.tip(
        "Press Tab to autocomplete commands & models · /help <cmd> for examples · /guide for a tour",
    ));
    lines.join("\n")
}

/// Renders a compact quick-command palette when the user types bare `/`.
pub fn render_quick_menu(theme: &Theme) -> String {
    [
        theme.section("Quick Commands"),
        format!(
            "  {}  List models       {}  Switch model     {}  Guided tour",
            theme.cyan(&format!("{:<8}", "/models")),
            theme.cyan(&format!("{:<13}", "/model <id|#>")),
            theme.cyan(&format!("{:<10}", "/guide"))
        ),
        format!(
            "  {}  Set routing goal  {}  System health    {}  Inspect URI",
            theme.cyan(&format!("{:<8}", "/goal")),
            theme.cyan(&format!("{:<13}", "/doctor")),
            theme.cyan(&format!("{:<10}", "/uri <id>"))
        ),
        format!(
            "  {}  Tune temp/tokens  {}  Re-run prompt    {}  All commands",
            theme.cyan(&format!("{:<8}", "/tune")),
            theme.cyan(&format!("{:<13}", "/retry")),
            theme.cyan(&format!("{:<10}", "/help"))
        ),
        theme.tip("Type /<prefix> and press Tab to autocomplete any command or model."),
    ]
    .join("\n")
}

/// Simple Levenshtein edit distance for friendly command & model typo recovery.
pub(crate) fn levenshtein(a: &str, b: &str) -> usize {
    let av: Vec<char> = a.chars().collect();
    let bv: Vec<char> = b.chars().collect();
    let m = av.len();
    let n = bv.len();
    if m == 0 {
        return n;
    }
    if n == 0 {
        return m;
    }
    let mut prev: Vec<usize> = (0..=n).collect();
    let mut curr = vec![0usize; n + 1];
    for i in 1..=m {
        curr[0] = i;
        for j in 1..=n {
            let cost = usize::from(av[i - 1] != bv[j - 1]);
            curr[j] = (prev[j] + 1)
                .min(curr[j - 1] + 1)
                .min(prev[j - 1] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[n]
}
