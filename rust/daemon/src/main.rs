//! Headless service binary `yggdryl-daemon` supporting:
//! - `yggdryl-daemon [serve] [--addr 127.0.0.1:8787] [--state-file <path>] [--print-ready-json] [--no-runtime]`
//! - `yggdryl-daemon rpc --method <method> [--params <json>]`
//! - `yggdryl-daemon stdio-rpc`
//! - `yggdryl-daemon mcp-stdio`

use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

use clap::{Args, Parser, Subcommand};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use yggdryl::memory::yggdryl_home_cache_root;
use yggdryl_daemon::{DaemonService, start_http_server};

#[derive(Debug, Parser)]
#[command(
    name = "yggdryl-daemon",
    version,
    about = "Headless HTTP/1.1, SSE, OpenAI-compatible, MCP, and JSON-RPC service daemon for Yggdryl"
)]
struct Cli {
    #[command(flatten)]
    serve_opts: ServeArgs,

    #[command(subcommand)]
    command: Option<DaemonCommand>,
}

#[derive(Debug, Clone, Args)]
struct ServeArgs {
    /// Bind address for the HTTP/1.1 + SSE server.
    #[arg(long, default_value = "127.0.0.1:8787")]
    addr: String,

    /// Path to write the live daemon state JSON file (removed on graceful shutdown).
    #[arg(long)]
    state_file: Option<PathBuf>,

    /// Print a single ready JSON line to stdout immediately once listening.
    #[arg(long)]
    print_ready_json: bool,

    /// Disable lazy LLM/Agent `Runtime` initialization (pure data/SQL/Iceberg/topology mode).
    #[arg(long)]
    no_runtime: bool,
}

#[derive(Debug, Subcommand)]
enum DaemonCommand {
    /// Start the Tokio HTTP/1.1 + SSE service daemon (default when no subcommand is given).
    Serve(ServeArgs),

    /// Execute a single JSON-RPC method directly in-process and print the JSON result.
    Rpc {
        /// RPC method name (e.g. `system.status`, `models.recommend`, `sql.query`, `data.read`).
        #[arg(long, short = 'm')]
        method: String,

        /// JSON object parameters string (default: `{}`).
        #[arg(long, short = 'p', default_value = "{}")]
        params: String,
    },

    /// Run a persistent newline-delimited JSON-RPC 2.0 loop over stdin/stdout.
    StdioRpc {
        /// Disable lazy LLM/Agent `Runtime` initialization.
        #[arg(long)]
        no_runtime: bool,
    },

    /// Run the standard Model Context Protocol (MCP) stdio server for Claude Desktop / Cursor / Cline / Codex.
    McpStdio,
}

#[tokio::main]
async fn main() {
    init_stderr_tracing();
    let cli = Cli::parse();

    match cli.command {
        None => {
            if let Err(e) = run_serve(cli.serve_opts).await {
                eprintln!("{}", json!({ "error": e.to_string() }));
                std::process::exit(1);
            }
        }
        Some(DaemonCommand::Serve(opts)) => {
            if let Err(e) = run_serve(opts).await {
                eprintln!("{}", json!({ "error": e.to_string() }));
                std::process::exit(1);
            }
        }
        Some(DaemonCommand::Rpc { method, params }) => {
            let parsed_params: Value = match serde_json::from_str(&params) {
                Ok(v) => v,
                Err(e) => {
                    println!(
                        "{}",
                        json!({
                            "jsonrpc": "2.0",
                            "id": 1,
                            "error": {
                                "code": -32602,
                                "message": format!("invalid --params JSON: {e}"),
                            },
                            "method": method,
                        })
                    );
                    std::process::exit(1);
                }
            };
            let service = DaemonService::new(false);
            match service.dispatch_rpc(&method, parsed_params).await {
                Ok(result) => {
                    println!(
                        "{}",
                        serde_json::to_string(&result).unwrap_or_else(|_| "null".to_string())
                    );
                    let _ = std::io::stdout().flush();
                }
                Err(e) => {
                    let msg = e.to_string();
                    let code = if msg.contains("unknown RPC method") {
                        -32601
                    } else {
                        -32000
                    };
                    println!(
                        "{}",
                        json!({
                            "jsonrpc": "2.0",
                            "id": 1,
                            "error": {
                                "code": code,
                                "message": msg,
                            },
                            "method": method,
                        })
                    );
                    let _ = std::io::stdout().flush();
                    std::process::exit(1);
                }
            }
        }
        Some(DaemonCommand::StdioRpc { no_runtime }) => {
            if let Err(e) = run_stdio_rpc(no_runtime).await {
                eprintln!("{}", json!({ "error": e.to_string() }));
                std::process::exit(1);
            }
        }
        Some(DaemonCommand::McpStdio) => {
            let service = DaemonService::new(false);
            let mcp = service.mcp_server().await;
            if let Err(e) = mcp.serve_stdio().await {
                eprintln!("{}", json!({ "error": e.to_string() }));
                std::process::exit(1);
            }
        }
    }
}

fn init_stderr_tracing() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .try_init();
}

async fn run_serve(opts: ServeArgs) -> yggdryl::error::Result<()> {
    let service = Arc::new(DaemonService::new(opts.no_runtime));
    let shutdown_notify = service.shutdown_notify();
    let mut handle = start_http_server(Arc::clone(&service), &opts.addr).await?;

    let bound_addr = handle.local_addr().to_string();
    let endpoint = handle.endpoint_url();
    let openai_endpoint = handle.openai_endpoint_url();
    let mcp_endpoint = handle.mcp_endpoint_url();
    let pid = std::process::id();
    let started_at_ns = service.started_at_ns();

    let state_path = opts
        .state_file
        .unwrap_or_else(|| yggdryl_home_cache_root().join("daemon.json"));
    if let Some(parent) = state_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let state_json = json!({
        "pid": pid,
        "version": env!("CARGO_PKG_VERSION"),
        "address": bound_addr,
        "endpoint": endpoint,
        "openaiEndpoint": openai_endpoint,
        "mcpEndpoint": mcp_endpoint,
        "startedAtNs": started_at_ns,
    });
    if let Ok(bytes) = serde_json::to_vec_pretty(&state_json) {
        let _ = std::fs::write(&state_path, bytes);
    }

    if opts.print_ready_json {
        let ready = json!({
            "status": "ready",
            "pid": pid,
            "address": bound_addr,
            "endpoint": endpoint,
            "openaiEndpoint": openai_endpoint,
            "mcpEndpoint": mcp_endpoint,
        });
        println!("{ready}");
        let _ = std::io::stdout().flush();
    }

    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = shutdown_notify.notified() => {}
    }

    handle.shutdown().await;
    if let Some(rt) = service.try_runtime().await {
        let _ = rt.agents.stop_and_flush_autosave().await;
    }
    let _ = std::fs::remove_file(&state_path);
    Ok(())
}

async fn run_stdio_rpc(no_runtime: bool) -> yggdryl::error::Result<()> {
    let service = DaemonService::new(no_runtime);
    let stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let mut reader = BufReader::new(stdin);
    let mut line = String::new();

    loop {
        line.clear();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let out_line = match serde_json::from_str::<Value>(trimmed) {
            Ok(req_val) => {
                let is_shutdown = req_val
                    .get("method")
                    .and_then(|v| v.as_str())
                    .is_some_and(|m| m == "system.shutdown");
                let resp = service.handle_jsonrpc_value(req_val).await;
                let s = serde_json::to_string(&resp)?;
                if is_shutdown {
                    stdout.write_all(s.as_bytes()).await?;
                    stdout.write_all(b"\n").await?;
                    stdout.flush().await?;
                    break;
                }
                s
            }
            Err(e) => serde_json::to_string(&json!({
                "jsonrpc": "2.0",
                "id": null,
                "error": {
                    "code": -32700,
                    "message": format!("parse error: {e}"),
                }
            }))?,
        };
        stdout.write_all(out_line.as_bytes()).await?;
        stdout.write_all(b"\n").await?;
        stdout.flush().await?;
    }
    Ok(())
}
