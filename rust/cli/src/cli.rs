//! Command-line argument definitions for the `yggdryl` binary.

use clap::{Parser, Subcommand};

/// Yggdryl — Autonomous live-adaptive local & cloud AI agent shell.
#[derive(Debug, Parser)]
#[command(name = "yggdryl", version, about)]
pub struct Cli {
    /// Model ID to use (e.g. `smollm2-135m-q4`, `qwen2.5-0.5b-q4`, `aws-claude-haiku`).
    #[arg(short, long, global = true)]
    pub model: Option<String>,

    /// Live optimization goal (`balanced`, `low_latency`, `low_cost`, `max_quality`).
    #[arg(short, long, global = true)]
    pub goal: Option<String>,

    /// Custom local cache directory.
    #[arg(long, global = true)]
    pub cache_dir: Option<std::path::PathBuf>,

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

    /// Inspect host hardware profile and compute tier.
    Hardware,

    /// List registered local (`hf`) and remote (`aws`) models.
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
