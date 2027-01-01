//! Binary entry point for the isolated `yggdryl-cli` crate (`yggdryl` executable).

use std::io::{self, Write};
use std::sync::Arc;

use clap::Parser;
use tracing_subscriber::EnvFilter;

use yggdryl::Runtime;
use yggdryl::agent::BaseAgent;
use yggdryl::config::{Config, OptimizationGoal};
use yggdryl::engine::StreamCallback;
use yggdryl::error::{Error, Result};
use yggdryl::llm::GenerationConfig;
use yggdryl::source::ProgressCallback;
use yggdryl::uri::URI;
use yggdryl_cli::{Cli, Commands, Shell};

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn")),
        )
        .with_target(false)
        .init();

    if let Err(err) = run().await {
        eprintln!("\x1b[1;31merror:\x1b[0m {err}");
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    let cli = Cli::parse();

    if let Some(Commands::InspectId { identifier }) = &cli.command {
        use yggdryl::uri::BaseURI;
        let parsed = URI::parse(identifier)?;
        println!("Input     : {identifier}");
        println!("Display   : {parsed}");
        println!("Canonical : {}", parsed.canonical_string());
        println!("Scheme    : {:?} ({})", parsed.scheme_kind(), parsed.scheme());
        println!("Hash      : {} (u64={:#018x})", parsed.hash_short(), parsed.hash_u64());
        println!("Parts     : {:?}", parsed.path_parts());
        if let Some(name) = parsed.file_name() {
            println!("File      : {} (stem={:?}, ext={:?})", name, parsed.file_stem(), parsed.extension());
        }
        println!("Cache Path: {}", parsed.to_cache_subpath().display());
        if let Ok(url) = parsed.to_url() {
            println!("As URL    : {url}");
        }
        if let Ok(urn) = parsed.to_urn() {
            println!("As URN    : {urn}");
        }
        return Ok(());
    }

    let mut config = Config::default();

    if let Some(model) = cli.model {
        config.default_model = model;
    }
    if let Some(goal_str) = cli.goal {
        config.scheduler.goal = goal_str
            .parse::<OptimizationGoal>()
            .map_err(Error::Config)?;
    }
    if let Some(cache_dir) = cli.cache_dir {
        config.cache.root_dir = cache_dir;
    }

    let progress: ProgressCallback = Arc::new(|p| {
        if let Some(total) = p.total_bytes {
            let pct = (p.downloaded_bytes as f64 / total.max(1) as f64) * 100.0;
            eprint!(
                "\rDownloading model artifact: {:.1} / {:.1} MiB ({:.0}%)   ",
                p.downloaded_bytes as f64 / (1024.0 * 1024.0),
                total as f64 / (1024.0 * 1024.0),
                pct
            );
            let _ = io::stderr().flush();
            if p.downloaded_bytes >= total {
                eprintln!();
            }
        }
    });

    let runtime = Runtime::build(config, Some(progress.clone()))?;

    match cli.command.unwrap_or(Commands::Chat) {
        Commands::Chat => {
            Shell::from_runtime(runtime).run_interactive().await?;
        }
        Commands::Ask {
            prompt,
            max_tokens,
            temperature,
        } => {
            let mut gen_cfg = GenerationConfig::default();
            gen_cfg.max_tokens = max_tokens;
            gen_cfg.temperature = temperature;
            runtime.agent.set_generation_config(gen_cfg);

            let cb: StreamCallback = Arc::new(|chunk| {
                if !chunk.delta.is_empty() {
                    print!("{}", chunk.delta);
                    let _ = io::stdout().flush();
                }
            });
            let resp = runtime.agent.respond_stream(&prompt, cb).await?;
            println!();
            eprintln!(
                "\x1b[2m[{} | {} | {}+{} tok | {} ms{}]\x1b[0m",
                resp.model_id,
                resp.target,
                resp.usage.prompt_tokens,
                resp.usage.completion_tokens,
                resp.latency_ms,
                if resp.cached { " | cached" } else { "" }
            );
        }
        Commands::Hardware => {
            let out = Shell::from_runtime(runtime)
                .handle_line("/hardware", None)
                .await?;
            println!("{}", out.text);
        }
        Commands::Models => {
            let out = Shell::from_runtime(runtime)
                .handle_line("/models", None)
                .await?;
            println!("{}", out.text);
        }
        Commands::Pull { model_id } => {
            let model = runtime.registry.get(&model_id)?;
            let artifact = runtime
                .source
                .resolve_any(model.spec(), Some(progress))
                .await?;
            println!(
                "Resolved '{}' (cached: {})",
                artifact.spec.id, artifact.from_cache
            );
            if let Some(p) = artifact.weights_path {
                println!("  Weights  : {}", p.display());
            }
            if let Some(t) = artifact.tokenizer_path {
                println!("  Tokenizer: {}", t.display());
            }
        }
        Commands::Cache { clear } => {
            let cmd = if clear { "/cache clear" } else { "/cache" };
            let out = Shell::from_runtime(runtime).handle_line(cmd, None).await?;
            println!("{}", out.text);
        }
        Commands::InspectId { .. } => unreachable!(),
    }

    Ok(())
}
