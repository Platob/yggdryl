//! Slash command parser for the Claude-CLI-like Yggdryl `Shell`.

use yggdryl::config::OptimizationGoal;

/// Structured slash commands recognized by `Shell`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellCommand {
    /// Display command reference.
    Help,
    /// Show active model or switch to another model ID (`/model [id]`).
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
    /// List Mixture-of-Experts profiles and live per-category telemetry (`/experts`).
    Experts,
    /// Self-improve & shrink a model into a target URL (`/improve [model_id] [target_url]`).
    Improve {
        model_id: Option<String>,
        target_url: Option<String>,
    },
    /// Show or set live optimization goal (`/goal [balanced|low_latency|low_cost|max_quality]`).
    Goal(Option<OptimizationGoal>),
    /// Show or update the agent system prompt (`/system [prompt]`).
    System(Option<String>),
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
    /// Unrecognized slash command or invalid argument.
    Unknown(String),
}

/// Parses a line starting with `/` into a `ShellCommand`. Returns `None` for normal chat prompts.
pub fn parse_command(input: &str) -> Option<ShellCommand> {
    let trimmed = input.trim();
    if !trimmed.starts_with('/') {
        return None;
    }

    let mut parts = trimmed[1..].splitn(2, char::is_whitespace);
    let cmd = parts.next().unwrap_or("").to_ascii_lowercase();
    let arg = parts.next().map(str::trim).filter(|s| !s.is_empty());

    let parsed = match cmd.as_str() {
        "help" | "h" | "?" => ShellCommand::Help,
        "model" => ShellCommand::Model(arg.map(ToString::to_string)),
        "models" => ShellCommand::Models,
        "hardware" | "hw" => ShellCommand::Hardware,
        "backends" | "pool" => ShellCommand::Backends,
        "cache" => ShellCommand::Cache {
            clear: arg
                .map(|a| matches!(a.to_ascii_lowercase().as_str(), "clear" | "purge" | "reset"))
                .unwrap_or(false),
        },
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
        "experts" | "moe" => ShellCommand::Experts,
        "improve" | "refine" | "shrink" => {
            let mut toks = arg.unwrap_or("").split_whitespace();
            let model_id = toks.next().map(ToString::to_string);
            let target_url = toks.next().map(ToString::to_string);
            ShellCommand::Improve {
                model_id,
                target_url,
            }
        }
        "goal" | "optimize" | "route" => match arg {
            None => ShellCommand::Goal(None),
            Some(raw) => match raw.parse::<OptimizationGoal>() {
                Ok(goal) => ShellCommand::Goal(Some(goal)),
                Err(msg) => ShellCommand::Unknown(msg),
            },
        },
        "system" => ShellCommand::System(arg.map(ToString::to_string)),
        "history" => ShellCommand::History,
        "clear" | "reset" => ShellCommand::Clear,
        "tools" => ShellCommand::Tools,
        "status" => ShellCommand::Status,
        "exit" | "quit" | "q" => ShellCommand::Exit,
        other => {
            ShellCommand::Unknown(format!("unknown command '/{other}'. Type /help for options."))
        }
    };

    Some(parsed)
}

/// Renders the formatted `/help` reference table.
pub fn help_text() -> String {
    concat!(
        "Yggdryl Shell Commands:\n",
        "  /help                       Show this command reference\n",
        "  /model [id]                 Show active model or switch to another model\n",
        "  /models                     List available local (hf) & cloud (aws) models\n",
        "  /hardware                   Show detected host hardware profile & compute tier\n",
        "  /backends                   Show live backend pool telemetry, warmness & speed\n",
        "  /goal [objective]           Show or set live optimization (balanced|low_latency|low_cost|max_quality)\n",
        "  /cache [clear]              Show disk & response cache stats (or clear cache)\n",
        "  /memory [compact]           Show Arrow IPC categorized AI memory stats (or compact)\n",
        "  /dram [gc]                  Show tiered GPU/RAM/Disk DRAM pool stats (or run GC)\n",
        "  /experts                    Show Mixture-of-Experts profiles & live telemetry\n",
        "  /improve [model] [url]      Refine & shrink a model into a local or AWS URL\n",
        "  /tools                      List available autonomous agent tools\n",
        "  /system [prompt]            View or update the agent system prompt\n",
        "  /history                    Show current conversation turns\n",
        "  /clear                      Clear conversation history\n",
        "  /status                     Show full runtime, engine, hardware & cache summary\n",
        "  /exit                       Exit the shell\n"
    )
    .to_string()
}
