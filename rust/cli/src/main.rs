//! Binary entry point for the isolated `yggdryl-cli` crate (`yggdryl` executable).

use std::io::{self, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use clap::Parser;
use tracing_subscriber::EnvFilter;

use yggdryl::Runtime;
use yggdryl::agent::BaseAgent;
use yggdryl::config::{Config, OptimizationGoal};
use yggdryl::engine::StreamCallback;
use yggdryl::error::{Error, Result};
use yggdryl::llm::GenerationConfig;
use yggdryl::source::ProgressCallback;
use yggdryl::uri::{BaseURI, URI};
use yggdryl_cli::{Cli, Commands, Shell, Spinner, Theme, format_bytes, format_duration_ms};

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn")),
        )
        .with_target(false)
        .init();

    if let Err(err) = run().await {
        let theme = Theme::detect();
        eprintln!("{} {err}", theme.bold_red("error:"));
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    let cli = Cli::parse();
    let theme = if cli.no_color {
        Theme::plain()
    } else {
        Theme::detect()
    };

    if let Some(Commands::InspectId { identifier }) = &cli.command {
        let parsed = URI::parse(identifier)?;
        println!("{}", theme.section("URI / URL / URN Inspector"));
        println!("{}", theme.kv("Input", identifier));
        println!("{}", theme.kv("Display", &parsed.to_string()));
        println!("{}", theme.kv("Canonical", &theme.bold_cyan(&parsed.canonical_string())));
        println!(
            "{}",
            theme.kv("Scheme", &format!("{:?} ({})", parsed.scheme_kind(), parsed.scheme()))
        );
        println!(
            "{}",
            theme.kv(
                "Hash",
                &format!("{}  (u64={:#018x})", parsed.hash_short(), parsed.hash_u64())
            )
        );
        println!("{}", theme.kv("Parts", &format!("{:?}", parsed.path_parts())));
        if let Some(name) = parsed.file_name() {
            println!(
                "{}",
                theme.kv(
                    "File",
                    &format!(
                        "{name}  (stem={}, ext={})",
                        parsed.file_stem().as_deref().unwrap_or("—"),
                        parsed.extension().as_deref().unwrap_or("—")
                    )
                )
            );
        }
        println!(
            "{}",
            theme.kv("Cache Path", &parsed.to_cache_subpath().display().to_string())
        );
        if let Ok(url) = parsed.to_url() {
            println!("{}", theme.kv("As URL", &url.to_string()));
        }
        if let Ok(urn) = parsed.to_urn() {
            println!("{}", theme.kv("As URN", &urn.to_string()));
        }
        return Ok(());
    }

    // Load persisted unified core Config (`~/.cache/yggdryl/config.json`) + env overrides.
    let mut config = Config::load_or_default();

    if let Some(model) = cli.model {
        config.default_model = model;
        config.auto_activate_project_model = false;
    }
    if let Some(goal_str) = cli.goal {
        config.scheduler.goal = goal_str
            .parse::<OptimizationGoal>()
            .map_err(Error::Config)?;
    }
    if let Some(cache_dir) = cli.cache_dir {
        config.cache.root_dir = cache_dir;
    }

    let progress_theme = theme;
    let progress: ProgressCallback = Arc::new(move |p| {
        if let Some(total) = p.total_bytes {
            let bar = progress_theme.bar(p.downloaded_bytes, total, 18);
            eprint!(
                "\rDownloading artifact: {} / {}  [{bar}]   ",
                format_bytes(p.downloaded_bytes),
                format_bytes(total)
            );
            let _ = io::stderr().flush();
            if p.downloaded_bytes >= total {
                eprintln!();
            }
        }
    });

    let runtime = Runtime::build(config, Some(progress.clone()))?;
    if let Some(agent_query) = cli.agent.as_deref() {
        runtime.agents.set_active(agent_query)?;
    }
    if cli.auto {
        runtime.agents.set_mode(yggdryl::agent::AgentMode::Autonomous);
    }

    match cli.command.unwrap_or(Commands::Chat) {
        Commands::Chat => {
            Shell::from_runtime(runtime)
                .with_theme(theme)
                .run_interactive()
                .await?;
        }
        Commands::Ask {
            prompt,
            max_tokens,
            temperature,
        } => {
            let active = runtime.agents.active();
            let mut gen_cfg = GenerationConfig::default();
            gen_cfg.max_tokens = max_tokens;
            gen_cfg.temperature = temperature;
            active.set_generation_config(gen_cfg);

            let spinner = Spinner::start("Thinking...", theme.color);
            let spin_flag = spinner.flag();
            let streamed_any = Arc::new(AtomicBool::new(false));
            let streamed_flag = Arc::clone(&streamed_any);
            let color = theme.color;

            let cb: StreamCallback = Arc::new(move |chunk| {
                if !chunk.delta.is_empty() {
                    if spin_flag.swap(false, Ordering::SeqCst) && color {
                        eprint!("\r\x1b[2K");
                        let _ = io::stderr().flush();
                    }
                    streamed_flag.store(true, Ordering::Relaxed);
                    print!("{}", chunk.delta);
                    let _ = io::stdout().flush();
                }
            });
            let resp = active.respond_stream(&prompt, cb).await?;
            let _ = active.save().await;
            spinner.stop();
            if !streamed_any.load(Ordering::Relaxed) && !resp.content.is_empty() {
                print!("{}", resp.content);
            }
            println!();
            let footer = format!(
                "[{} · {} · {} · {}+{} tok · {}{}]",
                active.name(),
                resp.model_id,
                resp.target,
                resp.usage.prompt_tokens,
                resp.usage.completion_tokens,
                format_duration_ms(resp.latency_ms),
                if resp.cached { " · cached" } else { "" }
            );
            eprintln!("{}", theme.dim(&footer));
        }
        Commands::Agents => {
            let out = Shell::from_runtime(runtime)
                .with_theme(theme)
                .handle_line("/agents", None)
                .await?;
            println!("{}", out.text);
        }
        Commands::Agent { args } => {
            let shell = Shell::from_runtime(runtime).with_theme(theme);
            let cmd = if args.is_empty() {
                "/agent".to_string()
            } else {
                format!("/agent {}", args.join(" "))
            };
            let out = shell.handle_line(&cmd, None).await?;
            println!("{}", out.text);
        }
        Commands::Benchmark {
            base_model,
            refined_model,
        } => {
            let spinner = Spinner::start(
                format!("Benchmarking '{base_model}' vs '{refined_model}'..."),
                theme.color,
            );
            let shell = Shell::from_runtime(runtime).with_theme(theme);
            let cmd = format!("/benchmark {base_model} {refined_model}");
            let out = shell.handle_line(&cmd, None).await?;
            spinner.stop();
            println!("{}", out.text);
        }
        Commands::Finetune {
            base_model,
            preset,
            save,
        } => {
            let spinner = Spinner::start(
                format!("Rewriting, shrinking & pre-integrating '{base_model}' ({preset})..."),
                theme.color,
            );
            let shell = Shell::from_runtime(runtime).with_theme(theme);
            let cmd = format!("/finetune {base_model} {preset}");
            let out = shell.handle_line(&cmd, None).await?;
            spinner.stop();
            println!("{}", out.text);
            if save {
                let saved = shell.handle_line("/config save", None).await?;
                println!("{}", saved.text);
            }
        }
        Commands::Config { args } => {
            let cmd = if args.is_empty() {
                "/config".to_string()
            } else {
                format!("/config {}", args.join(" "))
            };
            let out = Shell::from_runtime(runtime)
                .with_theme(theme)
                .handle_line(&cmd, None)
                .await?;
            println!("{}", out.text);
        }
        Commands::Doctor => {
            let out = Shell::from_runtime(runtime)
                .with_theme(theme)
                .handle_line("/doctor", None)
                .await?;
            println!("{}", out.text);
        }
        Commands::Guide => {
            let out = Shell::from_runtime(runtime)
                .with_theme(theme)
                .handle_line("/guide", None)
                .await?;
            println!("{}", out.text);
        }
        Commands::Hardware => {
            let out = Shell::from_runtime(runtime)
                .with_theme(theme)
                .handle_line("/hardware", None)
                .await?;
            println!("{}", out.text);
        }
        Commands::Models => {
            let out = Shell::from_runtime(runtime)
                .with_theme(theme)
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
                "{}",
                theme.ok(&format!(
                    "Resolved '{}' (from_cache: {})",
                    artifact.spec.id, artifact.from_cache
                ))
            );
            if let Some(p) = artifact.weights_path {
                println!("{}", theme.kv("Weights", &p.display().to_string()));
            }
            if let Some(t) = artifact.tokenizer_path {
                println!("{}", theme.kv("Tokenizer", &t.display().to_string()));
            }
        }
        Commands::Cache { clear } => {
            let cmd = if clear { "/cache clear" } else { "/cache" };
            let out = Shell::from_runtime(runtime)
                .with_theme(theme)
                .handle_line(cmd, None)
                .await?;
            println!("{}", out.text);
        }
        Commands::InspectId { .. } => unreachable!(),
    }

    Ok(())
}
