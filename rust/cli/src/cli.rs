//! Command-line argument definitions for the `yggdryl` binary.

use clap::{Parser, Subcommand};

/// Yggdryl — Autonomous live-adaptive local & cloud AI agent shell.
#[derive(Debug, Parser)]
#[command(
    name = "yggdryl",
    version,
    about = "Yggdryl — Modern live-adaptive local + cloud AI agent shell",
    after_help = "Quick start:\n  yggdryl                     Launch the interactive guided shell (Tab autocompletes)\n  yggdryl finetune --save     Build, shrink & activate pre-integrated yggdryl-local-q4 model\n  yggdryl doctor              Check hardware, local cache, AI memory, DRAM & cloud readiness\n  yggdryl config              Inspect or edit unified core Config (~/.cache/yggdryl/config.json)\n  yggdryl ask \"hello\"         Run a single streamed prompt non-interactively\n  echo \"/status\" | yggdryl    Pipe prompts or slash commands cleanly"
)]
pub struct Cli {
    /// Active agent name, `#`, or folder `URI` (default: auto-resumes last active agent or project-tuned model agent).
    #[arg(short, long, global = true)]
    pub agent: Option<String>,

    /// Model ID to use (e.g. `yggdryl-local-q4`, `smollm2-135m-q4`, `qwen2.5-0.5b-q4`, `aws-claude-haiku`).
    #[arg(short, long, global = true)]
    pub model: Option<String>,

    /// Live optimization goal (`balanced`, `low_latency`, `low_cost`, `max_quality`).
    #[arg(short, long, global = true)]
    pub goal: Option<String>,

    /// Custom local cache directory.
    #[arg(long, global = true)]
    pub cache_dir: Option<std::path::PathBuf>,

    /// Disable ANSI color & spinner styling (also honors `NO_COLOR`).
    #[arg(long, global = true)]
    pub no_color: bool,

    /// Start in Autonomous mode (self-improving without user confirmation except critical errors).
    #[arg(long, global = true)]
    pub auto: bool,

    /// Subcommand to execute (defaults to launching the interactive shell).
    #[command(subcommand)]
    pub command: Option<Commands>,
}

/// Top-level CLI subcommands.
#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Launch the interactive Claude-CLI-like agent shell (default).
    Chat,

    /// Execute a single prompt non-interactively and print the response.
    Ask {
        /// Prompt text to send to the agent.
        prompt: String,
        /// Maximum tokens to generate.
        #[arg(long, default_value_t = 192)]
        max_tokens: usize,
        /// Sampling temperature (`0.0` = deterministic).
        #[arg(long, default_value_t = 0.7)]
        temperature: f64,
    },

    /// List all agents (custom/forked, templates, tuned & raw default model agents).
    Agents,

    /// Manage unified URI-addressed agents (`list`, `new`, `fork`, `template`, `tree`, `route`, `child`, `delegate`, `gc`).
    Agent {
        /// Agent subcommand tokens.
        args: Vec<String>,
    },

    /// Benchmark raw base model vs rewritten project-tuned local model live.
    Benchmark {
        /// Base model ID (default: `smollm2-135m-q4`).
        #[arg(default_value = "smollm2-135m-q4")]
        base_model: String,
        /// Refined/project-tuned model ID (default: `yggdryl-local-q4`).
        #[arg(default_value = "yggdryl-local-q4")]
        refined_model: String,
    },

    /// Build, rewrite, shrink & pre-integrate the Yggdryl project-optimized local GGUF model.
    Finetune {
        /// Base local model ID to refine & shrink (default: `smollm2-135m-q4`).
        #[arg(default_value = "smollm2-135m-q4")]
        base_model: String,
        /// Refinement & shrink preset (`yggdryl_tuned`, `balanced`, `compact`, `ultra_shrink`, `high_fidelity`).
        #[arg(short, long, default_value = "yggdryl_tuned")]
        preset: String,
        /// Save the newly built model as default in `~/.cache/yggdryl/config.json`.
        #[arg(long)]
        save: bool,
    },

    /// Inspect or modify unified core configuration (`~/.cache/yggdryl/config.json`).
    Config {
        /// Optional action tokens (e.g. `show`, `set refinement.preset compact`, `save`, `reset`).
        args: Vec<String>,
    },

    /// Run live 6-point health diagnostics across hardware, cache, memory & cloud.
    Doctor,

    /// Show a tailored quick-start guide for your machine.
    Guide,

    /// Inspect host hardware profile and compute tier.
    Hardware,

    /// List registered local (`hf`), tuned & remote (`aws`) models.
    Models,

    /// Pre-download and locally cache a model artifact from `hf` or `aws`.
    Pull {
        /// Registered model ID (e.g. `smollm2-135m-q4`).
        model_id: String,
    },

    /// Inspect or clear the local cache.
    Cache {
        /// Clear unpinned disk cache artifacts.
        #[arg(long)]
        clear: bool,
    },

    /// Parse and inspect any URI, URL, URN, ARN, or local path.
    InspectId {
        /// Identifier string (`hf://...`, `s3://...`, `file://...`, `urn:...`, `arn:aws:...`, or path).
        identifier: String,
    },
}
