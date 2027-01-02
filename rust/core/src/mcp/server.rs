//! Standards-compliant Model Context Protocol (`BaseMcpServer`, `YggdrylMcpServer`) server
//! exposing Yggdryl's DuckDB 2.0 SQL engine, Universal Arrow `Table` / `URI` / `MediaType` I/O,
//! Compression & `.zip#entry`, Apache Iceberg v3, Arrow AI `ArrowMemoryStore`, UUIDv7 `Agent`s,
//! and Hardware Telemetry over **stdio**, **HTTP/1.1 JSON-RPC + SSE**, and in-process invocation.

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, oneshot};

use crate::Runtime;
use crate::agent::{AgentManager, BaseAgent, BaseTool};
use crate::compression::{
    CompressionCodec, CompressionLevel, CompressionOptions, ZipUriSpec, compress_with_report,
    zip_list_entries,
};
use crate::config::Config;
use crate::duckdb_ext::YggdrylDuckDb;
use crate::engine::EngineSupervisor;
use crate::error::{Error, Result};
use crate::expr::Expression;
use crate::hardware::{PhysicalStoreKind, SystemProbe};
use crate::iceberg::{IcebergConfig, IcebergTable, MAIN_BRANCH, PartitionTransform};
use crate::mcp::protocol::{
    JSONRPC_INVALID_REQUEST, JSONRPC_PARSE_ERROR, JsonRpcError, JsonRpcId, JsonRpcRequest,
    JsonRpcResponse, MCP_DEFAULT_PROTOCOL_VERSION, MCP_STREAMABLE_PROTOCOL_VERSION,
    McpCallToolResult, McpCapabilities, McpContentBlock, McpGetPromptResult, McpInitializeResult,
    McpPromptArgument, McpPromptDefinition, McpPromptMessage, McpResourceContents,
    McpResourceDefinition, McpResourceTemplate, McpServerInfo, McpToolDefinition,
    read_next_stdio_frame, write_stdio_frame,
};
use crate::media::{BaseMediaType, MimeType};
use crate::memory::{ArrowMemoryStore, ContextCategory, DramPool, MemoryLimits};
use crate::model::{
    GgufHeaderSummary, ModelPresets, ModelRegistry, ModelSpec, SafetensorsHeaderSummary,
};
use crate::table::{
    AdaptiveComputeBudget, ArrowDisplay, BaseTable, ByKeepStrategy, BySelector, DisplayOptions,
    DisplayStyle, GenericArrowReader, Table, TableCompression, TableFormat, TableReadOptions,
    TableWriteOptions, WriteMode, formats::is_not_found_error, global_spill_dram_pool,
};
use crate::uri::{BaseURI, URI, URL};

/// Configuration for [`YggdrylMcpServer`].
#[derive(Debug, Clone)]
pub struct McpServerConfig {
    /// Advertised MCP server name (default: `"yggdryl"`).
    pub name: String,
    /// Advertised MCP server version (default: `env!("CARGO_PKG_VERSION")`).
    pub version: String,
    /// Backing Yggdryl [`Config`].
    pub config: Config,
    /// Default row preview cap when a read/SQL tool call omits `max_rows` / `limit`.
    pub default_row_limit: usize,
    /// Whether mutating tools (`yggdryl_data_write`, `yggdryl_data_convert`, `yggdryl_compress`,
    /// Iceberg/memory writes, SQL `output_uri`) are permitted (`true` by default).
    pub enable_writes: bool,
}

impl Default for McpServerConfig {
    fn default() -> Self {
        Self {
            name: "yggdryl".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            config: Config::default(),
            default_row_limit: 100,
            enable_writes: true,
        }
    }
}

/// Domain-owned `Base*` trait for Model Context Protocol (MCP) servers in Yggdryl.
#[async_trait]
pub trait BaseMcpServer: Send + Sync {
    /// Server name & version advertised during `initialize`.
    fn server_info(&self) -> McpServerInfo;

    /// Lists all exposed MCP tools (`tools/list`).
    fn list_tools(&self) -> Vec<McpToolDefinition>;

    /// Executes a named MCP tool (`tools/call`).
    async fn call_tool(&self, name: &str, arguments: Value) -> Result<McpCallToolResult>;

    /// Lists static MCP resources (`resources/list`).
    fn list_resources(&self) -> Vec<McpResourceDefinition>;

    /// Lists parameterized URI resource templates (`resources/templates/list`).
    fn list_resource_templates(&self) -> Vec<McpResourceTemplate>;

    /// Reads an MCP resource by URI (`resources/read`).
    async fn read_resource(&self, uri: &str) -> Result<Vec<McpResourceContents>>;

    /// Lists available MCP prompt templates (`prompts/list`).
    fn list_prompts(&self) -> Vec<McpPromptDefinition>;

    /// Renders an MCP prompt template with `arguments` (`prompts/get`).
    async fn get_prompt(
        &self,
        name: &str,
        arguments: BTreeMap<String, String>,
    ) -> Result<McpGetPromptResult>;

    /// Dispatches a single JSON-RPC 2.0 request/notification (`Ok(None)` for notifications).
    async fn handle_request(&self, req: JsonRpcRequest) -> Option<JsonRpcResponse>;
}

/// Running HTTP/1.1 + SSE MCP server handle returned by [`YggdrylMcpServer::serve_http`].
pub struct McpHttpServerHandle {
    local_addr: SocketAddr,
    shutdown_tx: Option<oneshot::Sender<()>>,
    join_handle: Option<tokio::task::JoinHandle<()>>,
}

impl McpHttpServerHandle {
    /// Bound `SocketAddr` (useful when binding `"127.0.0.1:0"` in tests or dynamic sessions).
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Base HTTP endpoint URL (e.g. `"http://127.0.0.1:8765/mcp"`).
    pub fn endpoint_url(&self) -> String {
        format!("http://{}/mcp", self.local_addr)
    }

    /// Signals graceful shutdown and awaits termination of the listener loop.
    pub async fn shutdown(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(jh) = self.join_handle.take() {
            let _ = jh.await;
        }
    }
}

impl Drop for McpHttpServerHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(jh) = self.join_handle.take() {
            jh.abort();
        }
    }
}

/// Production Yggdryl MCP server supporting both instant `<5ms` standalone data/SQL/Iceberg mode
/// and full live [`Runtime`] / [`AgentManager`] attachment!
pub struct YggdrylMcpServer {
    mcp_config: McpServerConfig,
    shared_config: Arc<RwLock<Config>>,
    supervisor: Arc<EngineSupervisor>,
    registry: Option<Arc<ModelRegistry>>,
    agents: Option<Arc<AgentManager>>,
    fallback_agent: Option<Arc<dyn BaseAgent>>,
    memory: Option<Arc<ArrowMemoryStore>>,
    dram: Option<Arc<DramPool>>,
    extra_tools: RwLock<HashMap<String, Arc<dyn BaseTool>>>,
}

impl Default for YggdrylMcpServer {
    fn default() -> Self {
        Self::new(McpServerConfig::default())
    }
}

impl YggdrylMcpServer {
    /// Creates an instant lightweight [`YggdrylMcpServer`] without booting local GGUF model weights.
    pub fn new(mcp_config: McpServerConfig) -> Self {
        crate::aws::configure_global_aws(mcp_config.config.aws.clone());
        let shared_config = Arc::new(RwLock::new(mcp_config.config.clone()));
        Self {
            mcp_config,
            shared_config,
            supervisor: Arc::new(EngineSupervisor::discover()),
            registry: None,
            agents: None,
            fallback_agent: None,
            memory: None,
            dram: global_spill_dram_pool().ok(),
            extra_tools: RwLock::new(HashMap::new()),
        }
    }

    /// Creates a [`YggdrylMcpServer`] wired to a full live [`Runtime`] (exposing UUIDv7 agents,
    /// active `ArrowMemoryStore`, `DramPool`, `EngineSupervisor`, and live `Config`).
    pub fn from_runtime(runtime: &Runtime) -> Self {
        let cfg_snapshot = runtime
            .config
            .read()
            .map(|c| c.clone())
            .unwrap_or_default();
        Self {
            mcp_config: McpServerConfig {
                config: cfg_snapshot,
                ..McpServerConfig::default()
            },
            shared_config: Arc::clone(&runtime.config),
            supervisor: Arc::clone(&runtime.supervisor),
            registry: Some(Arc::clone(&runtime.registry)),
            agents: Some(Arc::clone(&runtime.agents)),
            fallback_agent: Some(Arc::clone(&runtime.agent) as Arc<dyn BaseAgent>),
            memory: Some(Arc::clone(&runtime.memory)),
            dram: Some(Arc::clone(&runtime.dram)),
            extra_tools: RwLock::new(HashMap::new()),
        }
    }

    /// Attaches an explicit [`EngineSupervisor`] and optional [`ModelRegistry`] to this MCP server.
    pub fn with_supervisor(
        mut self,
        supervisor: Arc<EngineSupervisor>,
        registry: Option<Arc<ModelRegistry>>,
    ) -> Self {
        self.supervisor = supervisor;
        if registry.is_some() {
            self.registry = registry;
        }
        self
    }

    /// Returns a reference to the attached [`EngineSupervisor`].
    pub fn supervisor(&self) -> &Arc<EngineSupervisor> {
        &self.supervisor
    }

    /// Attaches optional live shell components (`AgentManager`, fallback `BaseAgent`, `ArrowMemoryStore`, `DramPool`).
    pub fn with_components(
        mut self,
        shared_config: Arc<RwLock<Config>>,
        agents: Option<Arc<AgentManager>>,
        fallback_agent: Option<Arc<dyn BaseAgent>>,
        memory: Option<Arc<ArrowMemoryStore>>,
        dram: Option<Arc<DramPool>>,
    ) -> Self {
        self.shared_config = shared_config;
        self.agents = agents;
        self.fallback_agent = fallback_agent;
        self.memory = memory;
        if dram.is_some() {
            self.dram = dram;
        }
        self
    }

    /// Registers an additional custom [`BaseTool`] onto this MCP server.
    pub fn register_tool(&self, tool: Arc<dyn BaseTool>) {
        if let Ok(mut guard) = self.extra_tools.write() {
            guard.insert(tool.name().to_string(), tool);
        }
    }

    pub fn config(&self) -> &McpServerConfig {
        &self.mcp_config
    }

    fn check_writes_enabled(&self, op: &str) -> Result<()> {
        if !self.mcp_config.enable_writes {
            return Err(Error::Config(format!(
                "MCP server is running in read-only mode (operation '{op}' rejected)"
            )));
        }
        Ok(())
    }

    /// Processes a raw UTF-8 JSON-RPC 2.0 payload (supporting single request, notification -> `Ok(None)`,
    /// and JSON-RPC 2.0 batch arrays `[...]`) and returns the serialized JSON response bytes.
    pub async fn handle_jsonrpc_bytes(&self, payload: &[u8]) -> Result<Option<Vec<u8>>> {
        let parsed: Value = match serde_json::from_slice(payload) {
            Ok(v) => v,
            Err(e) => {
                let err_resp = JsonRpcResponse::err(
                    JsonRpcId::Null,
                    JsonRpcError::new(JSONRPC_PARSE_ERROR, format!("invalid JSON: {e}")),
                );
                return Ok(Some(serde_json::to_vec(&err_resp)?));
            }
        };

        if let Some(batch) = parsed.as_array() {
            if batch.is_empty() {
                let err_resp = JsonRpcResponse::err(
                    JsonRpcId::Null,
                    JsonRpcError::new(JSONRPC_INVALID_REQUEST, "empty JSON-RPC batch"),
                );
                return Ok(Some(serde_json::to_vec(&err_resp)?));
            }
            let mut responses = Vec::with_capacity(batch.len());
            for item in batch {
                match serde_json::from_value::<JsonRpcRequest>(item.clone()) {
                    Ok(req) => {
                        if let Some(resp) = self.handle_request(req).await {
                            responses.push(resp);
                        }
                    }
                    Err(e) => {
                        responses.push(JsonRpcResponse::err(
                            JsonRpcId::Null,
                            JsonRpcError::new(
                                JSONRPC_INVALID_REQUEST,
                                format!("invalid JSON-RPC batch item: {e}"),
                            ),
                        ));
                    }
                }
            }
            if responses.is_empty() {
                return Ok(None);
            }
            return Ok(Some(serde_json::to_vec(&responses)?));
        }

        let req: JsonRpcRequest = match serde_json::from_value(parsed) {
            Ok(r) => r,
            Err(e) => {
                let err_resp = JsonRpcResponse::err(
                    JsonRpcId::Null,
                    JsonRpcError::new(JSONRPC_INVALID_REQUEST, format!("invalid request: {e}")),
                );
                return Ok(Some(serde_json::to_vec(&err_resp)?));
            }
        };

        match self.handle_request(req).await {
            Some(resp) => Ok(Some(serde_json::to_vec(&resp)?)),
            None => Ok(None),
        }
    }

    /// Serves MCP over arbitrary async `reader` / `writer` streams (auto-detecting newline-delimited
    /// JSON-RPC and `Content-Length:` LSP headers per frame!).
    pub async fn serve_stdio_streams<R, W>(&self, mut reader: R, mut writer: W) -> Result<()>
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        while let Some((frame, mode)) = read_next_stdio_frame(&mut reader).await? {
            if let Some(resp_bytes) = self.handle_jsonrpc_bytes(&frame).await? {
                write_stdio_frame(&mut writer, &resp_bytes, mode).await?;
            }
        }
        Ok(())
    }

    /// Serves MCP over process `stdin` / `stdout`.
    pub async fn serve_stdio(&self) -> Result<()> {
        let stdin = BufReader::new(tokio::io::stdin());
        let stdout = tokio::io::stdout();
        self.serve_stdio_streams(stdin, stdout).await
    }

    /// Starts an asynchronous HTTP/1.1 + SSE MCP server bound to `bind_addr` (e.g. `"127.0.0.1:8765"`
    /// or `"127.0.0.1:0"`), supporting:
    /// - `POST /mcp`, `POST /`, `POST /message` (JSON-RPC 2.0 streamable HTTP & SSE message endpoint)
    /// - `GET /sse` (Server-Sent Events transport emitting `event: endpoint` + broadcast `event: message`)
    /// - `GET /health` (health & capability JSON probe)
    /// - `OPTIONS *` (CORS preflight)
    pub async fn serve_http(self: Arc<Self>, bind_addr: &str) -> Result<McpHttpServerHandle> {
        let listener = TcpListener::bind(bind_addr).await?;
        let local_addr = listener.local_addr()?;
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
        let (sse_tx, _) = broadcast::channel::<String>(64);

        let server_arc = Arc::clone(&self);
        let join_handle = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => {
                        break;
                    }
                    accept_res = listener.accept() => {
                        let Ok((stream, _peer)) = accept_res else {
                            continue;
                        };
                        let srv = Arc::clone(&server_arc);
                        let sse_broadcaster = sse_tx.clone();
                        let bound = local_addr;
                        tokio::spawn(async move {
                            let _ = handle_http_connection(stream, srv, sse_broadcaster, bound).await;
                        });
                    }
                }
            }
        });

        Ok(McpHttpServerHandle {
            local_addr,
            shutdown_tx: Some(shutdown_tx),
            join_handle: Some(join_handle),
        })
    }

    /// Generates a ready-to-paste `mcpServers` JSON configuration snippet for MCP clients
    /// (Claude Desktop, Cursor, Antigravity, VS Code, etc.).
    pub fn client_config_json(server_name: &str, http_endpoint: Option<&str>) -> Value {
        if let Some(url) = http_endpoint {
            json!({
                "mcpServers": {
                    server_name: {
                        "url": url
                    }
                }
            })
        } else {
            let exe = std::env::current_exe()
                .ok()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|| "yggdryl-daemon".to_string());
            json!({
                "mcpServers": {
                    server_name: {
                        "command": exe,
                        "args": ["mcp-stdio"]
                    }
                }
            })
        }
    }

    // =========================================================================
    // Built-in MCP Tool Execution Implementations
    // =========================================================================

    async fn exec_sql_tool(&self, args: &Value) -> Result<McpCallToolResult> {
        let sql = required_str(args, "sql")?;
        let uri_opt = opt_str(args, "uri");
        let out_opt = opt_str(args, "output_uri");
        let max_rows = args
            .get("max_rows")
            .and_then(|v| v.as_u64())
            .map(|n| n as usize)
            .unwrap_or(self.mcp_config.default_row_limit);
        let style_str = opt_str(args, "style").unwrap_or("markdown");
        let style = style_str
            .parse::<DisplayStyle>()
            .unwrap_or(DisplayStyle::Markdown);
        let show_stats = args
            .get("stats")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        if out_opt.is_some() {
            self.check_writes_enabled("yggdryl_sql.output_uri")?;
        }

        // High-volume streaming export path when `output_uri` is provided without a single-table `--uri` override!
        let mut export_report_json = Value::Null;
        if let (None, Some(out_uri)) = (uri_opt, out_opt) {
            let out_tbl = Table::open(out_uri).await?;
            let mut wopts = TableWriteOptions {
                mode: parse_write_mode_opt(opt_str(args, "write_mode"), WriteMode::Overwrite)?,
                by: parse_mcp_by_selector(args, false)?,
                ..Default::default()
            };
            wopts.format.compression = parse_compression_opt(opt_str(args, "compression"));
            let rep = YggdrylDuckDb::global()?
                .stream_sql_to_table(sql, &out_tbl, &wopts)
                .await?;
            export_report_json = json!({
                "output_uri": out_uri,
                "mode": wopts.mode.to_string(),
                "rows_written": rep.rows_written,
                "rows_inserted": rep.rows_inserted,
                "rows_updated": rep.rows_updated,
                "rows_deleted": rep.rows_deleted,
                "rows_skipped": rep.rows_skipped,
                "files_written": rep.files_written,
                "batches_written": rep.batches_written,
                "created_table": rep.created_table,
            });
            // Read back a small bounded preview from `out_tbl` without holding the full query in RAM!
            let preview_opts = TableReadOptions {
                limit: Some(max_rows.clamp(1, 50)),
                ..Default::default()
            };
            let preview_batches = out_tbl.read_batches(&preview_opts).await.unwrap_or_default();
            let rendered = ArrowDisplay::render_batches(
                &preview_batches,
                &DisplayOptions::default()
                    .with_style(style)
                    .with_max_rows(max_rows.clamp(1, 50))
                    .with_stats(show_stats),
            );
            return Ok(McpCallToolResult::success_json(
                format!(
                    "Streamed {} row(s) [mode={}, inserted={}, updated={}, deleted={}, skipped={}] across {} file(s) to '{out_uri}'.\n\n{rendered}",
                    rep.rows_written,
                    wopts.mode,
                    rep.rows_inserted,
                    rep.rows_updated,
                    rep.rows_deleted,
                    rep.rows_skipped,
                    rep.files_written
                ),
                export_report_json,
            ));
        }

        let batches = if let Some(u) = uri_opt {
            let tbl = Table::open(u).await?;
            tbl.query_sql_batches(sql).await?
        } else {
            let sql_owned = sql.to_string();
            tokio::task::spawn_blocking(move || YggdrylDuckDb::global()?.query_batches(&sql_owned))
                .await
                .map_err(|e| Error::Engine(format!("MCP DuckDB task join error: {e}")))??
        };

        if let Some(out_uri) = out_opt {
            let out_tbl = Table::open(out_uri).await?;
            let mut wopts = TableWriteOptions {
                mode: parse_write_mode_opt(opt_str(args, "write_mode"), WriteMode::Overwrite)?,
                by: parse_mcp_by_selector(args, false)?,
                ..Default::default()
            };
            wopts.format.compression = parse_compression_opt(opt_str(args, "compression"));
            let rep = out_tbl.write_batches(batches.clone(), &wopts).await?;
            export_report_json = json!({
                "output_uri": out_uri,
                "mode": wopts.mode.to_string(),
                "rows_written": rep.rows_written,
                "rows_inserted": rep.rows_inserted,
                "rows_updated": rep.rows_updated,
                "rows_deleted": rep.rows_deleted,
                "rows_skipped": rep.rows_skipped,
                "files_written": rep.files_written,
            });
        }

        let total_rows: usize = batches.iter().map(|b| b.num_rows()).sum();
        let columns: Vec<Value> = batches
            .first()
            .map(|b| {
                b.schema()
                    .fields()
                    .iter()
                    .map(|f| json!({ "name": f.name(), "type": format!("{}", f.data_type()), "nullable": f.is_nullable() }))
                    .collect()
            })
            .unwrap_or_default();

        let rendered = ArrowDisplay::render_batches(
            &batches,
            &DisplayOptions::default()
                .with_style(style)
                .with_max_rows(max_rows)
                .with_stats(show_stats),
        );

        Ok(McpCallToolResult::success_json(
            rendered,
            json!({
                "row_count": total_rows,
                "columns": columns,
                "export": export_report_json,
            }),
        ))
    }

    async fn exec_data_read_tool(&self, args: &Value) -> Result<McpCallToolResult> {
        let uri_str = required_str(args, "uri")?;
        let limit = args
            .get("limit")
            .and_then(|v| v.as_u64())
            .map(|n| n as usize)
            .unwrap_or(self.mcp_config.default_row_limit);
        let projection = opt_string_vec(args, "columns");
        let filter = match opt_str(args, "filter") {
            Some(w) if !w.trim().is_empty() => Some(Expression::parse_sql(w)?),
            _ => None,
        };
        let by = parse_mcp_by_selector(args, true)?;
        let style = opt_str(args, "style")
            .and_then(|s| s.parse::<DisplayStyle>().ok())
            .unwrap_or(DisplayStyle::Markdown);

        let mut opts = TableReadOptions {
            projection,
            filter,
            by,
            limit: if limit == 0 { None } else { Some(limit) },
            collect_stats: args.get("stats").and_then(|v| v.as_bool()).unwrap_or(false),
            ..Default::default()
        };
        opts.format.iceberg_branch = opt_str(args, "branch").map(ToString::to_string);

        // Graceful non-existent source semantics: yields 0 batches instead of hard error!
        let batches = GenericArrowReader::read_uri_batches(uri_str, &opts).await?;
        let row_count: usize = batches.iter().map(|b| b.num_rows()).sum();
        if batches.is_empty() || row_count == 0 {
            return Ok(McpCallToolResult::success_json(
                format!("0 rows returned from '{uri_str}'."),
                json!({
                    "uri": uri_str,
                    "row_count": 0,
                    "rows": [],
                }),
            ));
        }

        let json_rows_str = ArrowDisplay::render_batches(
            &batches,
            &DisplayOptions {
                style: DisplayStyle::Json,
                max_rows: limit,
                show_footer: false,
                show_stats: false,
                ..Default::default()
            },
        );
        let rows_val: Value = serde_json::from_str(&json_rows_str).unwrap_or_else(|_| json!([]));
        let rendered = ArrowDisplay::render_batches(
            &batches,
            &DisplayOptions::default()
                .with_style(style)
                .with_max_rows(limit)
                .with_stats(opts.collect_stats),
        );

        Ok(McpCallToolResult::success_json(
            rendered,
            json!({
                "uri": uri_str,
                "row_count": row_count,
                "rows": rows_val,
            }),
        ))
    }

    async fn exec_data_write_tool(&self, args: &Value) -> Result<McpCallToolResult> {
        self.check_writes_enabled("yggdryl_data_write")?;
        let uri_str = required_str(args, "uri")?;
        let rows_val = args
            .get("rows")
            .ok_or_else(|| Error::Config("missing required array 'rows'".to_string()))?;
        let rows_arr = rows_val
            .as_array()
            .ok_or_else(|| Error::Config("'rows' must be a JSON array of objects".to_string()))?;

        // Encode incoming JSON objects via temporary in-memory JSONL -> `GenericArrowReader` -> target `Table`!
        let mut ndjson = Vec::with_capacity(rows_arr.len() * 64);
        for item in rows_arr {
            serde_json::to_writer(&mut ndjson, item)?;
            ndjson.push(b'\n');
        }
        let staging_uri = URI::parse(&format!(
            "mem://mcp_staging/{}.jsonl",
            crate::uuid_ext::uuid_v7_now().simple()
        ))?;
        staging_uri.write_bytes(&ndjson).await?;
        let stream_res =
            GenericArrowReader::read_uri_stream(staging_uri.clone(), &TableReadOptions::default())
                .await;
        let stream = match stream_res {
            Ok(s) => s,
            Err(e) => {
                let _ = staging_uri.delete().await;
                return Err(e);
            }
        };

        let tbl = Table::open(uri_str).await?;
        let mut wopts = TableWriteOptions {
            mode: parse_write_mode_opt(opt_str(args, "mode"), WriteMode::Append)?,
            by: parse_mcp_by_selector(args, false)?,
            merge_preserve_unmentioned_columns: args
                .get("preserve_unmentioned_columns")
                .and_then(|v| v.as_bool())
                .unwrap_or(true),
            auto_cast: args.get("auto_cast").and_then(|v| v.as_bool()).unwrap_or(true),
            auto_add_columns: args
                .get("auto_add_columns")
                .and_then(|v| v.as_bool())
                .unwrap_or(true),
            ..Default::default()
        };
        wopts.format.compression = parse_compression_opt(opt_str(args, "compression"));
        wopts.format.iceberg_branch = opt_str(args, "branch").map(ToString::to_string);

        let write_res = tbl.write_arrow_stream(stream, &wopts).await;
        let _ = staging_uri.delete().await;
        let rep = write_res?;

        let payload = json!({
            "uri": uri_str,
            "format": tbl.format().to_string(),
            "mode": wopts.mode.to_string(),
            "rows_written": rep.rows_written,
            "rows_inserted": rep.rows_inserted,
            "rows_updated": rep.rows_updated,
            "rows_deleted": rep.rows_deleted,
            "rows_skipped": rep.rows_skipped,
            "files_written": rep.files_written,
            "batches_written": rep.batches_written,
            "created_table": rep.created_table,
            "added_columns": rep.added_columns,
            "casted_columns": rep.casted_columns,
        });
        Ok(McpCallToolResult::success_json(
            format!(
                "Wrote {} row(s) [mode={}, inserted={}, updated={}, deleted={}, skipped={}] across {} file(s) to '{uri_str}' ({}).",
                rep.rows_written,
                wopts.mode,
                rep.rows_inserted,
                rep.rows_updated,
                rep.rows_deleted,
                rep.rows_skipped,
                rep.files_written,
                tbl.format()
            ),
            payload,
        ))
    }

    async fn exec_data_convert_tool(&self, args: &Value) -> Result<McpCallToolResult> {
        self.check_writes_enabled("yggdryl_data_convert")?;
        let src_uri = required_str(args, "src_uri")?;
        let dst_uri = required_str(args, "dst_uri")?;

        let filter = match opt_str(args, "filter") {
            Some(w) if !w.trim().is_empty() => Some(Expression::parse_sql(w)?),
            _ => None,
        };
        let ropts = TableReadOptions {
            projection: opt_string_vec(args, "columns"),
            filter,
            limit: args
                .get("limit")
                .and_then(|v| v.as_u64())
                .map(|n| n as usize),
            ..Default::default()
        };

        let src_stream = GenericArrowReader::read_uri_stream(src_uri, &ropts).await?;
        let dst_tbl = Table::open(dst_uri).await?;
        let mut wopts = TableWriteOptions {
            mode: parse_write_mode_opt(opt_str(args, "mode"), WriteMode::Overwrite)?,
            by: parse_mcp_by_selector(args, false)?,
            merge_preserve_unmentioned_columns: args
                .get("preserve_unmentioned_columns")
                .and_then(|v| v.as_bool())
                .unwrap_or(true),
            ..Default::default()
        };
        wopts.format.compression = parse_compression_opt(opt_str(args, "compression"));

        let rep = dst_tbl.write_arrow_stream(src_stream, &wopts).await?;
        let payload = json!({
            "src_uri": src_uri,
            "dst_uri": dst_uri,
            "dst_format": dst_tbl.format().to_string(),
            "mode": wopts.mode.to_string(),
            "rows_written": rep.rows_written,
            "rows_inserted": rep.rows_inserted,
            "rows_updated": rep.rows_updated,
            "rows_deleted": rep.rows_deleted,
            "rows_skipped": rep.rows_skipped,
            "files_written": rep.files_written,
            "batches_written": rep.batches_written,
        });
        Ok(McpCallToolResult::success_json(
            format!(
                "Converted {} row(s) [mode={}, inserted={}, updated={}, deleted={}, skipped={}] from '{src_uri}' -> '{dst_uri}' ({}, {} file(s)).",
                rep.rows_written,
                wopts.mode,
                rep.rows_inserted,
                rep.rows_updated,
                rep.rows_deleted,
                rep.rows_skipped,
                dst_tbl.format(),
                rep.files_written
            ),
            payload,
        ))
    }

    async fn exec_uri_inspect_tool(&self, args: &Value) -> Result<McpCallToolResult> {
        let raw = required_str(args, "uri")?;
        let parsed = URI::parse(raw)?;
        let mt = parsed.media_type();
        let compressions: Vec<String> = parsed
            .compression_mime_types()
            .into_iter()
            .map(|c| c.as_str().to_string())
            .collect();

        let do_ls = args.get("ls").and_then(|v| v.as_bool()).unwrap_or(false);
        let recursive = args
            .get("recursive")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let glob_pat = opt_str(args, "glob");
        let inspect_table = args
            .get("inspect_table")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);

        let mut entries: Vec<String> = Vec::new();
        if let Some(pat) = glob_pat {
            if let Ok(mut st) = parsed.glob(pat).await {
                while let Some(Ok(child)) = st.next().await {
                    entries.push(child.to_string());
                }
            }
        } else if do_ls {
            if let Ok(mut st) = parsed.ls(recursive).await {
                while let Some(Ok(child)) = st.next().await {
                    entries.push(child.to_string());
                }
            }
        }

        let mut schema_fields = Value::Null;
        let mut table_exists = false;
        if inspect_table {
            if let Ok(Some(sch)) = GenericArrowReader::try_infer_uri_schema(parsed.clone()).await {
                table_exists = true;
                let fields_json: Vec<Value> = sch
                    .fields()
                    .iter()
                    .map(|f| {
                        let meta_map: BTreeMap<String, String> = f
                            .metadata()
                            .iter()
                            .map(|(k, v)| (k.clone(), v.clone()))
                            .collect();
                        json!({
                            "name": f.name(),
                            "type": format!("{}", f.data_type()),
                            "nullable": f.is_nullable(),
                            "metadata": meta_map,
                        })
                    })
                    .collect();
                schema_fields = Value::Array(fields_json);
            }
        }

        let structured = json!({
            "input": raw,
            "canonical": parsed.canonical_string(),
            "display": parsed.to_string(),
            "scheme": parsed.scheme(),
            "scheme_kind": format!("{:?}", parsed.scheme_kind()),
            "effective_target_path": parsed.effective_target_path(),
            "file_name": parsed.file_name(),
            "file_stem": parsed.file_stem(),
            "extension": parsed.extension(),
            "full_extensions": parsed.full_extensions(),
            "media_type": mt.to_string(),
            "encoding_mime": mt.encoding().as_str(),
            "compression_mimes": compressions,
            "is_compressed": mt.is_compressed(),
            "is_tabular": mt.encoding.is_tabular(),
            "hash_short": parsed.hash_short(),
            "hash_u64": format!("{:#018x}", parsed.hash_u64()),
            "table_detected": table_exists,
            "schema_fields": schema_fields,
            "entries": entries,
        });

        let summary = serde_json::to_string_pretty(&structured)?;
        Ok(McpCallToolResult::success_json(summary, structured))
    }

    async fn exec_compress_tool(&self, args: &Value) -> Result<McpCallToolResult> {
        let action = opt_str(args, "action").unwrap_or("compress");
        let src_raw = required_str(args, "src_uri")?;
        let src_uri = URI::parse(src_raw)?;

        if action.eq_ignore_ascii_case("zip_list") {
            let spec = ZipUriSpec::parse_from_uri(&src_uri)?
                .or(ZipUriSpec::from_archive_root(&src_uri)?)
                .ok_or_else(|| Error::Config(format!("'{src_raw}' is not a .zip archive URI")))?;
            let mut items = Vec::new();
            match zip_list_entries(&spec, true).await {
                Ok(mut st) => {
                    while let Some(Ok(u)) = st.next().await {
                        items.push(u.to_string());
                    }
                }
                Err(e) if is_not_found_error(&e) => {}
                Err(e) => return Err(e),
            }
            let payload = json!({ "archive": src_raw, "entries": items });
            return Ok(McpCallToolResult::success_json(
                serde_json::to_string_pretty(&payload)?,
                payload,
            ));
        }

        self.check_writes_enabled("yggdryl_compress")?;
        let dst_raw = required_str(args, "dst_uri")?;
        let dst_uri = URI::parse(dst_raw)?;

        if action.eq_ignore_ascii_case("decompress") {
            let raw_bytes = src_uri.read_bytes().await?;
            dst_uri.write_bytes(&raw_bytes).await?;
            let payload = json!({
                "action": "decompress",
                "src_uri": src_raw,
                "dst_uri": dst_raw,
                "decompressed_bytes": raw_bytes.len(),
            });
            return Ok(McpCallToolResult::success_json(
                format!(
                    "Decompressed '{}' -> '{}' ({} bytes).",
                    src_raw,
                    dst_raw,
                    raw_bytes.len()
                ),
                payload,
            ));
        }

        let codec = match opt_str(args, "codec")
            .unwrap_or("auto")
            .to_ascii_lowercase()
            .as_str()
        {
            "gzip" | "gz" => CompressionCodec::Gzip,
            "zstd" | "zst" => CompressionCodec::Zstd,
            "lz4" => CompressionCodec::Lz4,
            "deflate" => CompressionCodec::Deflate,
            _ => CompressionCodec::Auto,
        };
        let raw_bytes = src_uri.read_bytes().await?;
        let (compressed, rep) = compress_with_report(
            &raw_bytes,
            &CompressionOptions {
                codec,
                level: CompressionLevel::Default,
                ..Default::default()
            },
        )?;
        // Write raw compressed bytes directly via `URL` / filesystem when dst has `.gz`/`.zst` or `write_bytes`!
        let dst_mt = dst_uri.media_type();
        if dst_mt.is_compressed() {
            // `URI::write_bytes` auto-compresses when the target URI carries a compression suffix, so pass `raw_bytes`!
            dst_uri.write_bytes(&raw_bytes).await?;
        } else {
            dst_uri.write_bytes(&compressed).await?;
        }

        let payload = json!({
            "action": "compress",
            "codec": format!("{:?}", rep.codec),
            "input_bytes": rep.input_bytes,
            "output_bytes": rep.output_bytes,
            "ratio": rep.ratio(),
            "dst_uri": dst_raw,
        });
        Ok(McpCallToolResult::success_json(
            format!(
                "Compressed '{}' -> '{}' ({:?}, {} -> {} bytes, ratio {:.2}x).",
                src_raw,
                dst_raw,
                rep.codec,
                rep.input_bytes,
                rep.output_bytes,
                rep.ratio()
            ),
            payload,
        ))
    }

    async fn exec_iceberg_tool(&self, args: &Value) -> Result<McpCallToolResult> {
        let action = opt_str(args, "action").unwrap_or("stats");
        let uri_str = required_str(args, "uri")?;
        let parsed = URI::parse(uri_str)?;
        let root_url = match &parsed {
            URI::Url(URL::Iceberg(ice)) => ice.resolve_storage_url()?,
            URI::Url(u) => u.clone(),
            other => other.to_url()?,
        };

        let tbl = match IcebergTable::open_existing(root_url, IcebergConfig::default()).await {
            Ok(t) => t,
            Err(e) if is_not_found_error(&e) => {
                let payload = json!({
                    "uri": uri_str,
                    "exists": false,
                    "message": "Iceberg v3 table has not been created yet",
                });
                return Ok(McpCallToolResult::success_json(
                    format!("Iceberg v3 table '{uri_str}' does not exist yet."),
                    payload,
                ));
            }
            Err(e) => return Err(e),
        };

        let payload = match action.to_ascii_lowercase().as_str() {
            "stats" | "status" => {
                let st = tbl.stats();
                let eff = tbl.effective_properties();
                json!({
                    "uri": uri_str,
                    "exists": true,
                    "table_uuid": st.table_uuid,
                    "format_version": st.format_version,
                    "snapshot_count": st.snapshot_count,
                    "current_snapshot_id": tbl.metadata().current_snapshot_id,
                    "last_sequence_number": st.last_sequence_number,
                    "next_row_id": st.next_row_id,
                    "branches": st.branches,
                    "tags": st.tags,
                    "isolation_level": eff.isolation_level.as_str(),
                    "partition_spec": tbl.partition_spec(),
                })
            }
            "schema" => {
                let fields: Vec<Value> = tbl
                    .arrow_schema()
                    .fields()
                    .iter()
                    .map(|f| {
                        let meta_map: BTreeMap<String, String> = f
                            .metadata()
                            .iter()
                            .map(|(k, v)| (k.clone(), v.clone()))
                            .collect();
                        json!({
                            "name": f.name(),
                            "type": format!("{}", f.data_type()),
                            "nullable": f.is_nullable(),
                            "metadata": meta_map,
                        })
                    })
                    .collect();
                json!({
                    "uri": uri_str,
                    "fields": fields,
                    "iceberg_schema": tbl.metadata().active_iceberg_schema(),
                })
            }
            "properties" => {
                let eff = tbl.effective_properties();
                json!({
                    "uri": uri_str,
                    "raw_properties": tbl.properties(),
                    "effective": {
                        "isolation_level": eff.isolation_level.as_str(),
                        "commit_num_retries": eff.commit_num_retries,
                        "read_num_retries": eff.read_num_retries,
                        "write_target_file_size_bytes": eff.write_target_file_size_bytes,
                    }
                })
            }
            "set_properties" => {
                self.check_writes_enabled("yggdryl_iceberg.set_properties")?;
                let props_obj = args
                    .get("properties")
                    .and_then(|v| v.as_object())
                    .ok_or_else(|| {
                        Error::Config("set_properties requires 'properties' object".to_string())
                    })?;
                let mut updates = BTreeMap::new();
                for (k, v) in props_obj {
                    let val_str = v
                        .as_str()
                        .map(ToString::to_string)
                        .unwrap_or_else(|| v.to_string());
                    updates.insert(k.clone(), val_str);
                }
                tbl.set_properties(updates).await?;
                json!({ "uri": uri_str, "properties": tbl.properties() })
            }
            "remove_properties" => {
                self.check_writes_enabled("yggdryl_iceberg.remove_properties")?;
                let keys = opt_string_vec(args, "keys").unwrap_or_default();
                tbl.remove_properties(&keys).await?;
                json!({ "uri": uri_str, "properties": tbl.properties() })
            }
            "partition_spec" => {
                json!({
                    "uri": uri_str,
                    "default_spec_id": tbl.metadata().default_spec_id,
                    "active_spec": tbl.partition_spec(),
                    "all_specs": tbl.metadata().partition_specs,
                })
            }
            "update_partition_spec" => {
                self.check_writes_enabled("yggdryl_iceberg.update_partition_spec")?;
                let arr = args
                    .get("partitions")
                    .and_then(|v| v.as_array())
                    .ok_or_else(|| {
                        Error::Config(
                            "update_partition_spec requires 'partitions' array of {column, transform}"
                                .to_string(),
                        )
                    })?;
                let mut cols = Vec::with_capacity(arr.len());
                for item in arr {
                    let col = required_str(item, "column")?.to_string();
                    let tf_raw = opt_str(item, "transform").unwrap_or("identity");
                    let tf = tf_raw.parse::<PartitionTransform>()?;
                    cols.push((col, tf));
                }
                let new_spec_id = tbl.update_partition_spec(cols).await?;
                json!({
                    "uri": uri_str,
                    "new_spec_id": new_spec_id,
                    "active_spec": tbl.partition_spec(),
                })
            }
            "branches" => {
                let st = tbl.stats();
                json!({ "uri": uri_str, "branches": st.branches, "tags": st.tags })
            }
            "create_branch" => {
                self.check_writes_enabled("yggdryl_iceberg.create_branch")?;
                let bname = required_str(args, "branch")?;
                let from_b = opt_str(args, "from_branch");
                let snap = tbl.create_branch(bname, from_b).await?;
                json!({ "uri": uri_str, "branch": bname, "snapshot_id": snap })
            }
            "create_tag" => {
                self.check_writes_enabled("yggdryl_iceberg.create_tag")?;
                let tname = required_str(args, "tag")?;
                let snap_opt = args.get("snapshot_id").and_then(|v| v.as_i64());
                let snap_id = tbl.create_tag(tname, snap_opt).await?;
                json!({ "uri": uri_str, "tag": tname, "snapshot_id": snap_id })
            }
            "snapshots" => {
                json!({
                    "uri": uri_str,
                    "current_snapshot_id": tbl.metadata().current_snapshot_id,
                    "snapshots": tbl.metadata().snapshots,
                })
            }
            "compact" => {
                self.check_writes_enabled("yggdryl_iceberg.compact")?;
                let branch = opt_str(args, "branch").unwrap_or(MAIN_BRANCH);
                let rep = tbl.compact_branch(branch).await?;
                json!({ "uri": uri_str, "compaction": rep })
            }
            "expire_snapshots" => {
                self.check_writes_enabled("yggdryl_iceberg.expire_snapshots")?;
                let rep = tbl.expire_snapshots_default().await?;
                json!({ "uri": uri_str, "cleanup": rep })
            }
            "delete_where" => {
                self.check_writes_enabled("yggdryl_iceberg.delete_where")?;
                let filter_sql = required_str(args, "filter")?;
                let expr = Expression::parse_sql(filter_sql)?;
                let unified = Table::open_with_format(parsed, TableFormat::Iceberg)?;
                let deleted = unified.delete_where(&expr).await?;
                json!({ "uri": uri_str, "deleted_rows": deleted })
            }
            other => {
                return Err(Error::Config(format!(
                    "unknown yggdryl_iceberg action '{other}' (expected stats|schema|properties|set_properties|remove_properties|partition_spec|update_partition_spec|branches|create_branch|create_tag|snapshots|compact|expire_snapshots|delete_where)"
                )));
            }
        };

        Ok(McpCallToolResult::success_json(
            serde_json::to_string_pretty(&payload)?,
            payload,
        ))
    }

    fn resolve_memory_store(&self, custom_uri: Option<&str>) -> Result<Arc<ArrowMemoryStore>> {
        if let Some(u_str) = custom_uri {
            let u = URI::parse(u_str)?;
            let cfg = self
                .shared_config
                .read()
                .map(|c| c.memory.clone())
                .unwrap_or_default();
            return Ok(Arc::new(ArrowMemoryStore::open_sync(
                u,
                cfg,
                self.dram.clone(),
            )?));
        }
        if let Some(ref mem) = self.memory {
            return Ok(Arc::clone(mem));
        }
        let cfg = self
            .shared_config
            .read()
            .map(|c| c.memory.clone())
            .unwrap_or_default();
        Ok(Arc::new(ArrowMemoryStore::open_default_sync_with_config(
            cfg,
            self.dram.clone(),
        )?))
    }

    async fn exec_memory_tool(&self, args: &Value) -> Result<McpCallToolResult> {
        let action = opt_str(args, "action").unwrap_or("stats");
        let mem = self.resolve_memory_store(opt_str(args, "uri"))?;

        let payload = match action.to_ascii_lowercase().as_str() {
            "stats" => serde_json::to_value(mem.stats())?,
            "branches" => json!({
                "active_branch": mem.active_branch(),
                "branches": mem.list_branches(),
            }),
            "remember" | "append" => {
                self.check_writes_enabled("yggdryl_memory.remember")?;
                let content = required_str(args, "content")?;
                let category = opt_str(args, "category")
                    .and_then(|s| s.parse::<ContextCategory>().ok());
                let importance = args
                    .get("importance")
                    .and_then(|v| v.as_f64())
                    .map(|f| f as f32)
                    .unwrap_or(0.75);
                let rec = mem.remember(content, category, importance, None).await?;
                json!({
                    "id": rec.id,
                    "branch": rec.branch,
                    "category": rec.category.as_str(),
                    "created_at_ns": rec.created_at_ns,
                    "summary": rec.summary,
                })
            }
            "recall" | "search" => {
                let query = opt_str(args, "query").unwrap_or("");
                let category = opt_str(args, "category")
                    .and_then(|s| s.parse::<ContextCategory>().ok());
                let top_k = args
                    .get("top_k")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize)
                    .unwrap_or(5);
                let hits = mem.recall(query, category, top_k);
                let items: Vec<Value> = hits
                    .into_iter()
                    .map(|r| {
                        json!({
                            "id": r.id,
                            "category": r.category.as_str(),
                            "importance": r.importance,
                            "created_at_ns": r.created_at_ns,
                            "summary": r.summary,
                            "content": r.content,
                        })
                    })
                    .collect();
                json!({ "count": items.len(), "records": items })
            }
            "compact" => {
                self.check_writes_enabled("yggdryl_memory.compact")?;
                let rep = mem.compact_async().await?;
                serde_json::to_value(rep)?
            }
            other => {
                return Err(Error::Config(format!(
                    "unknown yggdryl_memory action '{other}' (expected stats|branches|remember|recall|compact)"
                )));
            }
        };

        Ok(McpCallToolResult::success_json(
            serde_json::to_string_pretty(&payload)?,
            payload,
        ))
    }

    async fn exec_agent_tool(&self, args: &Value) -> Result<McpCallToolResult> {
        let action = opt_str(args, "action").unwrap_or("list");
        match action.to_ascii_lowercase().as_str() {
            "list" => {
                if let Some(ref mgr) = self.agents {
                    let summaries = mgr.list_agents().await;
                    let payload = json!({
                        "attached": true,
                        "count": summaries.len(),
                        "agents": summaries,
                    });
                    Ok(McpCallToolResult::success_json(
                        serde_json::to_string_pretty(&payload)?,
                        payload,
                    ))
                } else if let Some(ref fb) = self.fallback_agent {
                    let ctx = fb.context().await;
                    let payload = json!({
                        "attached": true,
                        "count": 1,
                        "agents": [{
                            "uuid": ctx.uuid,
                            "name": ctx.name,
                            "uri": ctx.uri.to_string(),
                            "model_id": ctx.model_id,
                            "kind": ctx.kind,
                        }],
                    });
                    Ok(McpCallToolResult::success_json(
                        serde_json::to_string_pretty(&payload)?,
                        payload,
                    ))
                } else {
                    let payload = json!({
                        "attached": false,
                        "count": 0,
                        "agents": [],
                        "hint": "Start MCP with `yggdryl mcp serve --with-agents` or `/mcp serve` inside the interactive Shell to attach live LLM agents.",
                    });
                    Ok(McpCallToolResult::success_json(
                        serde_json::to_string_pretty(&payload)?,
                        payload,
                    ))
                }
            }
            "inspect" => {
                if let Some(ref mgr) = self.agents {
                    let target = match opt_str(args, "agent") {
                        Some(q) => mgr.resolve_agent(q)?,
                        None => mgr.active(),
                    };
                    let ctx = target.context().await;
                    let payload = serde_json::to_value(&ctx)?;
                    Ok(McpCallToolResult::success_json(
                        serde_json::to_string_pretty(&payload)?,
                        payload,
                    ))
                } else if let Some(ref fb) = self.fallback_agent {
                    let ctx = fb.context().await;
                    let payload = serde_json::to_value(&ctx)?;
                    Ok(McpCallToolResult::success_json(
                        serde_json::to_string_pretty(&payload)?,
                        payload,
                    ))
                } else {
                    Err(Error::Config(
                        "no live AgentManager attached (launch with `--with-agents` or `/mcp`)"
                            .to_string(),
                    ))
                }
            }
            "ask" => {
                let prompt = required_str(args, "prompt")?;
                let target: Arc<dyn BaseAgent> = if let Some(ref mgr) = self.agents {
                    match opt_str(args, "agent") {
                        Some(q) => mgr.resolve_agent(q)? as Arc<dyn BaseAgent>,
                        None => mgr.active() as Arc<dyn BaseAgent>,
                    }
                } else if let Some(ref fb) = self.fallback_agent {
                    Arc::clone(fb)
                } else {
                    return Err(Error::Config(
                        "no live Agent runtime attached (launch with `yggdryl mcp serve --with-agents`)"
                            .to_string(),
                    ));
                };
                let resp = target.respond(prompt).await?;
                let payload = json!({
                    "agent_uuid": target.uuid(),
                    "agent_name": target.name(),
                    "agent_uri": target.uri().to_string(),
                    "model_id": resp.model_id,
                    "content": resp.content,
                    "latency_ms": resp.latency_ms,
                    "cached": resp.cached,
                });
                Ok(McpCallToolResult::success_json(
                    resp.content.clone(),
                    payload,
                ))
            }
            other => Err(Error::Config(format!(
                "unknown yggdryl_agent action '{other}' (expected list|inspect|ask)"
            ))),
        }
    }

    fn candidate_model_specs(&self) -> Vec<ModelSpec> {
        let mut specs: Vec<ModelSpec> = match &self.registry {
            Some(reg) => reg.list(),
            None => Vec::new(),
        };
        for ext in ModelPresets::extended_all() {
            let s = ext.into_spec();
            if !specs.iter().any(|existing| existing.id == s.id) {
                specs.push(s);
            }
        }
        specs
    }

    fn resolve_candidate_model(&self, query: &str) -> Result<ModelSpec> {
        let q = query.trim();
        if let Some(ref reg) = self.registry {
            if let Ok(m) = reg.get(q) {
                return Ok(m.spec().clone());
            }
        }
        let lower = q.to_ascii_lowercase();
        let specs = self.candidate_model_specs();
        if let Some(exact) = specs.iter().find(|s| s.id.to_ascii_lowercase() == lower) {
            return Ok(exact.clone());
        }
        let prefix: Vec<&ModelSpec> = specs
            .iter()
            .filter(|s| s.id.to_ascii_lowercase().starts_with(&lower))
            .collect();
        if prefix.len() == 1 {
            return Ok(prefix[0].clone());
        }
        let substr: Vec<&ModelSpec> = specs
            .iter()
            .filter(|s| s.id.to_ascii_lowercase().contains(&lower))
            .collect();
        if substr.len() == 1 {
            return Ok(substr[0].clone());
        }
        Err(Error::ModelNotFound(format!("unknown model '{q}'")))
    }

    async fn exec_models_tool(&self, args: &Value) -> Result<McpCallToolResult> {
        let action = opt_str(args, "action").unwrap_or("recommend");
        let payload = match action.to_ascii_lowercase().as_str() {
            "recommend" | "recommendations" | "rank" => {
                let mut candidates = self.candidate_model_specs();
                if let Some(fam) = opt_str(args, "family") {
                    let fam_l = fam.to_ascii_lowercase();
                    candidates.retain(|s| s.family.to_string().to_ascii_lowercase().contains(&fam_l));
                }
                let mut recs = self.supervisor.recommend_models(&candidates);
                if let Some(min_speed) = args.get("min_speed").and_then(|v| v.as_f64()) {
                    recs.retain(|r| r.plan.estimated_decode_tok_per_sec >= min_speed);
                }
                if let Some(limit) = args.get("limit").and_then(|v| v.as_u64()).map(|n| n as usize)
                {
                    recs.truncate(limit);
                }
                let topo = self.supervisor.topology();
                json!({
                    "action": "recommend",
                    "topology_summary": {
                        "is_unified_memory": topo.is_unified_memory,
                        "device_vram_available_bytes": topo.device_vram_available_bytes(),
                        "host_ram_available_bytes": topo.host_ram_available_bytes(),
                        "ssd_available_bytes": topo.ssd_available_bytes(),
                    },
                    "count": recs.len(),
                    "recommendations": recs,
                })
            }
            "plan" | "inspect" => {
                let model_id = opt_str(args, "model_id")
                    .or_else(|| opt_str(args, "model"))
                    .ok_or_else(|| {
                        Error::Config("missing required string parameter 'model_id'".to_string())
                    })?;
                let spec = self.resolve_candidate_model(model_id)?;
                let plan = self.supervisor.plan_model(&spec);
                let geom = spec.geometry();
                json!({
                    "action": "plan",
                    "model": spec,
                    "geometry": geom,
                    "total_weight_bytes": spec.total_weight_bytes(),
                    "active_weight_bytes": spec.active_weight_bytes(),
                    "minimum_resident_bytes": spec.minimum_resident_bytes(),
                    "context_window_label": plan.context_window_label(),
                    "plan": plan,
                })
            }
            "list" => {
                let mut candidates = self.candidate_model_specs();
                if let Some(fam) = opt_str(args, "family") {
                    let fam_l = fam.to_ascii_lowercase();
                    candidates.retain(|s| s.family.to_string().to_ascii_lowercase().contains(&fam_l));
                }
                let items: Vec<Value> = candidates
                    .into_iter()
                    .map(|spec| {
                        let plan = self.supervisor.plan_model(&spec);
                        json!({
                            "model": spec,
                            "context_window_label": plan.context_window_label(),
                            "plan": plan,
                        })
                    })
                    .collect();
                json!({
                    "action": "list",
                    "count": items.len(),
                    "models": items,
                })
            }
            "inspect_header" => {
                let uri_raw = opt_str(args, "uri")
                    .or_else(|| opt_str(args, "path"))
                    .ok_or_else(|| {
                        Error::Config(
                            "inspect_header requires 'uri' or 'path' pointing to a .gguf or .safetensors file"
                                .to_string(),
                        )
                    })?;
                let url = URL::parse(uri_raw)?;
                let lower = uri_raw.to_ascii_lowercase();
                if lower.ends_with(".safetensors") {
                    let summary = SafetensorsHeaderSummary::inspect_url(&url).await?;
                    json!({
                        "action": "inspect_header",
                        "format": "safetensors",
                        "uri": uri_raw,
                        "header": summary,
                    })
                } else {
                    let summary = GgufHeaderSummary::inspect_url(&url).await?;
                    json!({
                        "action": "inspect_header",
                        "format": "gguf",
                        "uri": uri_raw,
                        "header": summary,
                    })
                }
            }
            other => {
                return Err(Error::Config(format!(
                    "unknown yggdryl_models action '{other}' (expected recommend|plan|list|inspect_header)"
                )));
            }
        };
        Ok(McpCallToolResult::success_json(
            serde_json::to_string_pretty(&payload)?,
            payload,
        ))
    }

    fn exec_engine_tool(&self, args: &Value) -> Result<McpCallToolResult> {
        let action = opt_str(args, "action").unwrap_or("ledger");
        let payload = match action.to_ascii_lowercase().as_str() {
            "ledger" | "budget" => {
                let do_flex = args.get("flex").and_then(|v| v.as_bool()).unwrap_or(false);
                let flexed = if do_flex {
                    self.supervisor.flex_idle(opt_str(args, "model_id"))
                } else {
                    0
                };
                self.supervisor.with_ledger(|ledger| {
                    let mut stores = Vec::new();
                    for kind in [
                        PhysicalStoreKind::DeviceVram,
                        PhysicalStoreKind::HostRam,
                        PhysicalStoreKind::VolumeSsd,
                    ] {
                        let cap = ledger.capacity_bytes(kind);
                        if cap > 0 {
                            stores.push(json!({
                                "store": kind,
                                "capacity_bytes": cap,
                                "committed_bytes": ledger.committed_bytes(kind),
                                "cache_bytes": ledger.cache_bytes(kind),
                                "available_bytes": ledger.available_bytes(kind),
                            }));
                        }
                    }
                    json!({
                        "action": "ledger",
                        "flexed_bytes": flexed,
                        "limits": self.supervisor.memory_limits(),
                        "active_devices": self.supervisor.active_devices(),
                        "stores": stores,
                        "entries": ledger.entries(),
                    })
                })?
            }
            "admit" => {
                let model_id = opt_str(args, "model_id")
                    .or_else(|| opt_str(args, "model"))
                    .ok_or_else(|| {
                        Error::Config("missing required string parameter 'model_id'".to_string())
                    })?;
                let spec = self.resolve_candidate_model(model_id)?;
                let prompt_tokens = args
                    .get("prompt_tokens")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize)
                    .unwrap_or(1024);
                let max_tokens = args
                    .get("max_tokens")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize)
                    .unwrap_or(512);
                let reservation = self
                    .supervisor
                    .admit_model(&spec, prompt_tokens, max_tokens)?;
                self.supervisor.mark_model_idle(&spec.id, true);
                serde_json::to_value(&reservation)?
            }
            "flex" => {
                let flexed = self.supervisor.flex_idle(opt_str(args, "model_id"));
                json!({
                    "action": "flex",
                    "flexed_bytes": flexed,
                })
            }
            "limits" => {
                let do_reset = args.get("reset").and_then(|v| v.as_bool()).unwrap_or(false);
                let dev_opt = opt_str(args, "device");
                if do_reset {
                    self.check_writes_enabled("yggdryl_engine.limits.reset")?;
                    let updated = self.supervisor.reset_memory_limits(dev_opt);
                    json!({
                        "action": "limits",
                        "limits": updated,
                    })
                } else {
                    let ram_max = args.get("ram_max_bytes").and_then(|v| v.as_u64());
                    let ram_res = args.get("ram_reserve_bytes").and_then(|v| v.as_u64());
                    let vram_max = args.get("vram_max_bytes").and_then(|v| v.as_u64());
                    let vram_res = args.get("vram_reserve_bytes").and_then(|v| v.as_u64());
                    let has_mutation = ram_max.is_some()
                        || ram_res.is_some()
                        || vram_max.is_some()
                        || vram_res.is_some();
                    if has_mutation {
                        self.check_writes_enabled("yggdryl_engine.limits.set")?;
                        let mut lim = self.supervisor.memory_limits();
                        if let Some(v) = ram_max {
                            lim.ram_max_bytes = Some(v);
                        }
                        if let Some(v) = ram_res {
                            lim.ram_reserve_bytes = Some(v);
                        }
                        if let Some(v) = vram_max {
                            if let Some(dev) = dev_opt {
                                lim.per_device_vram_max.insert(dev.to_string(), v);
                            } else {
                                lim.vram_max_bytes = Some(v);
                            }
                        }
                        if let Some(v) = vram_res {
                            lim.vram_reserve_bytes = Some(v);
                        }
                        self.supervisor.set_memory_limits(lim);
                    } else {
                        let _ = MemoryLimits::default();
                    }
                    json!({
                        "action": "limits",
                        "limits": self.supervisor.memory_limits(),
                    })
                }
            }
            "devices" | "topology" => {
                if args.get("selection").is_some() {
                    self.check_writes_enabled("yggdryl_engine.devices")?;
                    let sel = opt_string_vec(args, "selection");
                    self.supervisor.set_active_devices(sel);
                }
                let raw_topo = self.supervisor.raw_topology();
                let eff_topo = self.supervisor.topology();
                json!({
                    "action": "devices",
                    "active_devices": self.supervisor.active_devices(),
                    "available_stores": raw_topo.stores,
                    "topology": eff_topo,
                })
            }
            other => {
                return Err(Error::Config(format!(
                    "unknown yggdryl_engine action '{other}' (expected ledger|admit|flex|limits|devices)"
                )));
            }
        };
        Ok(McpCallToolResult::success_json(
            serde_json::to_string_pretty(&payload)?,
            payload,
        ))
    }

    fn exec_system_status_tool(&self) -> Result<McpCallToolResult> {
        let hw = SystemProbe::probe_fast();
        let topo = self.supervisor.topology();
        let budget = AdaptiveComputeBudget::probe_live();
        let duck_cfg = YggdrylDuckDb::global().ok().map(|db| {
            let c = db.config();
            json!({
                "threads": c.threads,
                "memory_limit_bytes": c.memory_limit_bytes,
                "max_temp_directory_size_bytes": c.max_temp_directory_size_bytes,
                "preserve_insertion_order": c.preserve_insertion_order,
                "temp_dir": c.temp_dir.to_string_lossy(),
            })
        });
        let dram_stats = self.dram.as_ref().map(|d| d.stats());

        let payload = json!({
            "server": self.server_info(),
            "writes_enabled": self.mcp_config.enable_writes,
            "agents_attached": self.agents.is_some() || self.fallback_agent.is_some(),
            "hardware": {
                "os": hw.os,
                "arch": hw.arch,
                "cpu_brand": hw.cpu_brand,
                "physical_cores": hw.physical_cores,
                "logical_cores": hw.logical_cores,
                "total_memory_bytes": hw.total_memory_bytes,
                "available_memory_bytes": hw.available_memory_bytes,
                "gpu_vram_bytes": hw.gpu_vram_bytes,
                "accelerator": hw.accelerator.to_string(),
                "tier": hw.tier.to_string(),
            },
            "topology": {
                "is_unified_memory": topo.is_unified_memory,
                "device_vram_available_bytes": topo.device_vram_available_bytes(),
                "host_ram_available_bytes": topo.host_ram_available_bytes(),
                "ssd_available_bytes": topo.ssd_available_bytes(),
                "stores_count": topo.stores.len(),
            },
            "compute_budget": {
                "cpu_parallelism": budget.cpu_parallelism,
                "io_parallelism": budget.io_parallelism,
                "in_memory_sort_budget_bytes": budget.in_memory_sort_budget_bytes,
                "duckdb_memory_limit_bytes": budget.duckdb_memory_limit_bytes,
            },
            "duckdb": duck_cfg,
            "dram_pool": dram_stats,
        });
        Ok(McpCallToolResult::success_json(
            serde_json::to_string_pretty(&payload)?,
            payload,
        ))
    }
}

#[async_trait]
impl BaseMcpServer for YggdrylMcpServer {
    fn server_info(&self) -> McpServerInfo {
        McpServerInfo {
            name: self.mcp_config.name.clone(),
            version: self.mcp_config.version.clone(),
        }
    }

    fn list_tools(&self) -> Vec<McpToolDefinition> {
        let mut tools = vec![
            McpToolDefinition {
                name: "yggdryl_sql".to_string(),
                description: "Execute DuckDB 2.0 + Yggdryl Extension SQL (JOIN, CTE, WINDOW, PIVOT, QUALIFY, yggdryl_scan, yggdryl_iceberg, yggdryl_ls, yggdryl_glob, yggdryl_media_type, yggdryl_uuid_v7) over any URI, .gz/.zst/.lz4, .zip#entry, folder, mem://, s3://, or Apache Iceberg v3 table, with optional bounded-memory streaming export to output_uri using append, overwrite, overwrite_range, append_by, or merge_by.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "sql": { "type": "string", "description": "SQL query to execute (e.g. SELECT * FROM 'data.parquet' LIMIT 20)" },
                        "uri": { "type": "string", "description": "Optional single-table URI bound for pushed-down Table::query_sql_batches" },
                        "output_uri": { "type": "string", "description": "Optional destination URI to stream results into with O(chunk) bounded memory" },
                        "write_mode": { "type": "string", "enum": ["overwrite", "append", "overwrite_range", "append_by", "merge_by", "error_if_exists"] },
                        "by": { "description": "Key column(s) or range/predicate selector for overwrite_range, append_by, or merge_by (string like 'order_id' or 'tenant,ts', or array of column names)" },
                        "order_by": { "type": "string", "description": "Optional tie-breaker column for duplicate resolution (3-pass resolved)" },
                        "keep": { "type": "string", "enum": ["last", "first"], "default": "last" },
                        "compression": { "type": "string", "enum": ["auto", "none", "gzip", "zstd", "lz4", "snappy"] },
                        "style": { "type": "string", "enum": ["markdown", "box", "compact", "json", "jsonl", "csv", "tsv", "summary"] },
                        "max_rows": { "type": "integer", "description": "Maximum preview rows returned in text response" },
                        "stats": { "type": "boolean", "description": "Include per-column min/max/null Arrow metadata stats" }
                    },
                    "required": ["sql"]
                }),
            },
            McpToolDefinition {
                name: "yggdryl_data_read".to_string(),
                description: "Read rows from any tabular URI (.parquet, .arrow, .avro, .jsonl, .json, .csv, .tsv, .gz/.zst/.lz4, .zip#entry, multi-part folder, mem://, iceberg://) with 3-pass column resolution (exact -> case-insensitive -> snake_case), projection & filter pushdown, and optional `by` selector (range/predicate pushdown or key-based deduplicate-on-read). Returns 0 rows gracefully if the source or holder does not exist.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "uri": { "type": "string", "description": "Source table or file URI" },
                        "columns": { "type": "array", "items": { "type": "string" }, "description": "Optional projected column names (3-pass resolved)" },
                        "filter": { "type": "string", "description": "Optional SQL WHERE predicate expression (e.g. amount > 100 AND region = 'EU')" },
                        "by": { "description": "Optional BySelector key column(s) or SQL range predicate (deduplicates by key on read when key columns are specified)" },
                        "order_by": { "type": "string", "description": "Optional tie-breaker column when deduplicating by key on read" },
                        "keep": { "type": "string", "enum": ["last", "first"], "default": "last" },
                        "deduplicate": { "type": "boolean", "description": "Override whether `by` key columns deduplicate rows on read (defaults to true when `by` specifies key columns)" },
                        "limit": { "type": "integer", "description": "Maximum rows to return (default 100)" },
                        "branch": { "type": "string", "description": "Optional Iceberg branch name" },
                        "style": { "type": "string", "enum": ["markdown", "box", "compact", "json", "jsonl", "csv", "tsv"] },
                        "stats": { "type": "boolean" }
                    },
                    "required": ["uri"]
                }),
            },
            McpToolDefinition {
                name: "yggdryl_data_write".to_string(),
                description: "Write JSON object rows into any Yggdryl Table URI (Parquet, Arrow IPC, Avro, Iceberg v3, Dram, JSONL, JSON, CSV, TSV, compressed .gz/.zst/.lz4, .zip#entry, or multi-part folder) supporting append, overwrite, overwrite_range, append_by, merge_by, and error_if_exists with optimistic auto-create, auto-cast, and auto-add-columns schema evolution.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "uri": { "type": "string", "description": "Destination table or file URI" },
                        "rows": { "type": "array", "items": { "type": "object" }, "description": "Array of JSON row objects to write" },
                        "mode": { "type": "string", "enum": ["overwrite", "append", "overwrite_range", "append_by", "merge_by", "error_if_exists"], "default": "append" },
                        "by": { "description": "Key column(s) or range/predicate selector for overwrite_range, append_by, or merge_by (e.g. 'id', ['tenant', 'ts'], or 'ts >= 100 AND ts <= 200')" },
                        "order_by": { "type": "string", "description": "Optional tie-breaker column for incoming duplicate keys" },
                        "keep": { "type": "string", "enum": ["last", "first"], "default": "last" },
                        "preserve_unmentioned_columns": { "type": "boolean", "default": true, "description": "In merge_by mode, preserve existing column values for columns omitted from incoming rows" },
                        "compression": { "type": "string", "enum": ["auto", "none", "gzip", "zstd", "lz4", "snappy"] },
                        "branch": { "type": "string", "description": "Optional Iceberg target branch" },
                        "auto_cast": { "type": "boolean", "default": true },
                        "auto_add_columns": { "type": "boolean", "default": true }
                    },
                    "required": ["uri", "rows"]
                }),
            },
            McpToolDefinition {
                name: "yggdryl_data_convert".to_string(),
                description: "Stream-convert or upsert any source table/URI into any destination format, compression codec, folder, .zip#entry, or Apache Iceberg v3 table using overwrite, append, overwrite_range, append_by, merge_by, or error_if_exists.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "src_uri": { "type": "string" },
                        "dst_uri": { "type": "string" },
                        "columns": { "type": "array", "items": { "type": "string" } },
                        "filter": { "type": "string" },
                        "limit": { "type": "integer" },
                        "mode": { "type": "string", "enum": ["overwrite", "append", "overwrite_range", "append_by", "merge_by", "error_if_exists"], "default": "overwrite" },
                        "by": { "description": "Key column(s) or range/predicate selector for overwrite_range, append_by, or merge_by" },
                        "order_by": { "type": "string" },
                        "keep": { "type": "string", "enum": ["last", "first"], "default": "last" },
                        "preserve_unmentioned_columns": { "type": "boolean", "default": true },
                        "compression": { "type": "string", "enum": ["auto", "none", "gzip", "zstd", "lz4", "snappy"] }
                    },
                    "required": ["src_uri", "dst_uri"]
                }),
            },
            McpToolDefinition {
                name: "yggdryl_uri_inspect".to_string(),
                description: "Parse and inspect any URI, URL, URN, ARN, or local path: returns canonical URI, scheme, MediaType<MimeType, MimeType> (encoding MIME + chained compressions + full extensions), hashes, inferred Arrow Schema, and optional ls/glob directory listing.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "uri": { "type": "string" },
                        "ls": { "type": "boolean", "description": "List child URIs if target is a directory or .zip# folder" },
                        "recursive": { "type": "boolean", "default": false },
                        "glob": { "type": "string", "description": "Optional glob pattern to match under uri (e.g. **/*.parquet)" },
                        "inspect_table": { "type": "boolean", "default": true }
                    },
                    "required": ["uri"]
                }),
            },
            McpToolDefinition {
                name: "yggdryl_compress".to_string(),
                description: "Compress, decompress, or list .zip archive entries across any Yggdryl URI using parallel Gzip, Zstd, LZ4, Deflate, or Auto codec.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "enum": ["compress", "decompress", "zip_list"], "default": "compress" },
                        "src_uri": { "type": "string" },
                        "dst_uri": { "type": "string" },
                        "codec": { "type": "string", "enum": ["auto", "gzip", "zstd", "lz4", "deflate"] }
                    },
                    "required": ["src_uri"]
                }),
            },
            McpToolDefinition {
                name: "yggdryl_iceberg".to_string(),
                description: "Inspect and manage Apache Iceberg Format Version 3 (v3) tables: stats, schema, table properties (default Snapshot isolation & retry config), partition specs (identity, bucket[N], truncate[W], hour, day, month, year), branches, tags, snapshots, compaction, snapshot expiration, and DeletionVector delete_where.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "action": {
                            "type": "string",
                            "enum": [
                                "stats", "schema", "properties", "set_properties", "remove_properties",
                                "partition_spec", "update_partition_spec", "branches", "create_branch",
                                "create_tag", "snapshots", "compact", "expire_snapshots", "delete_where"
                            ],
                            "default": "stats"
                        },
                        "uri": { "type": "string", "description": "Iceberg v3 table root URI" },
                        "branch": { "type": "string" },
                        "from_branch": { "type": "string" },
                        "tag": { "type": "string" },
                        "snapshot_id": { "type": "integer" },
                        "properties": { "type": "object", "description": "Key-value properties for set_properties" },
                        "keys": { "type": "array", "items": { "type": "string" }, "description": "Property keys for remove_properties" },
                        "partitions": {
                            "type": "array",
                            "description": "Partition spec columns for update_partition_spec (e.g. [{\"column\": \"region\", \"transform\": \"identity\"}, {\"column\": \"user_id\", \"transform\": \"bucket[8]\"}])",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "column": { "type": "string" },
                                    "transform": { "type": "string" }
                                },
                                "required": ["column"]
                            }
                        },
                        "filter": { "type": "string", "description": "SQL predicate for delete_where" }
                    },
                    "required": ["uri"]
                }),
            },
            McpToolDefinition {
                name: "yggdryl_memory".to_string(),
                description: "Inspect, remember (append), recall (semantic + hourly-pruned search), or compact Yggdryl's 34-column Apache Arrow + Iceberg v3 AI ArrowMemoryStore.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "enum": ["stats", "branches", "remember", "recall", "compact"], "default": "stats" },
                        "uri": { "type": "string", "description": "Optional custom ArrowMemoryStore URI" },
                        "content": { "type": "string", "description": "Memory text to store for action=remember" },
                        "query": { "type": "string", "description": "Search query for action=recall" },
                        "category": { "type": "string" },
                        "importance": { "type": "number" },
                        "top_k": { "type": "integer", "default": 5 }
                    }
                }),
            },
            McpToolDefinition {
                name: "yggdryl_agent".to_string(),
                description: "List, inspect, or prompt URI-addressed & RFC 9562 UUIDv7-identified Yggdryl Agents (resolvable by name, #, URI, or UUIDv7).".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "enum": ["list", "inspect", "ask"], "default": "list" },
                        "agent": { "type": "string", "description": "Agent name, 1-based index, URI, or UUIDv7" },
                        "prompt": { "type": "string", "description": "Prompt text when action=ask" }
                    }
                }),
            },
            McpToolDefinition {
                name: "yggdryl_models".to_string(),
                description: "Rank, plan, list, or inspect dense and sparse-MoE models on Yggdryl's 3-tier hardware topology (`DeviceVram`, `HostRam`, `VolumeSsd`), including negotiated power-of-two `served_context_tokens`, KV precision (`Fp16`/`Q8_0`/`Q4_0`), speculative decoding method, `>=10 tok/s` recommendations, and zero-copy `.gguf` / `.safetensors` header inspection.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "action": {
                            "type": "string",
                            "enum": ["recommend", "plan", "list", "inspect_header"],
                            "default": "recommend"
                        },
                        "model_id": { "type": "string", "description": "Target model ID or prefix for action=plan (e.g. qwen3-30b-a3b-q4)" },
                        "family": { "type": "string", "description": "Optional model family filter for action=recommend or action=list" },
                        "min_speed": { "type": "number", "description": "Optional minimum decode tok/s filter for action=recommend" },
                        "limit": { "type": "integer", "description": "Optional maximum results for action=recommend" },
                        "uri": { "type": "string", "description": "Target .gguf or .safetensors URI/path for action=inspect_header" }
                    }
                }),
            },
            McpToolDefinition {
                name: "yggdryl_engine".to_string(),
                description: "Inspect and manage Yggdryl's single-authority `MemoryLedger`, 7-step transactional model admission, idle KV/expert cache flexing, configurable `MemoryLimits`, and active 3-tier device selection.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "action": {
                            "type": "string",
                            "enum": ["ledger", "admit", "flex", "limits", "devices"],
                            "default": "ledger"
                        },
                        "model_id": { "type": "string", "description": "Target model ID for action=admit or optional model filter for action=ledger/flex" },
                        "prompt_tokens": { "type": "integer", "description": "Prompt token count for action=admit (default 1024)" },
                        "max_tokens": { "type": "integer", "description": "Requested completion tokens for action=admit (default 512)" },
                        "flex": { "type": "boolean", "description": "When action=ledger, flex idle KV and expert caches down to floor before reporting" },
                        "ram_max_bytes": { "type": "integer", "description": "Optional Host RAM byte cap for action=limits" },
                        "ram_reserve_bytes": { "type": "integer", "description": "Optional Host RAM reserve bytes for action=limits" },
                        "vram_max_bytes": { "type": "integer", "description": "Optional Device VRAM byte cap for action=limits" },
                        "vram_reserve_bytes": { "type": "integer", "description": "Optional Device VRAM reserve bytes for action=limits" },
                        "device": { "type": "string", "description": "Optional store/device ID (e.g. vram0, ram) for action=limits" },
                        "reset": { "type": "boolean", "description": "Reset MemoryLimits when action=limits" },
                        "selection": { "type": "array", "items": { "type": "string" }, "description": "Optional store ID selection (e.g. [\"vram0\", \"ram0\"] or [\"auto\"]) for action=devices" }
                    }
                }),
            },
            McpToolDefinition {
                name: "yggdryl_system_status".to_string(),
                description: "Probe live host CPU/RAM/GPU hardware profile, Yggdryl 3-tier topology summary, AdaptiveComputeBudget, DuckDB 2.0 parallel & spill configuration, and DramPool statistics.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {}
                }),
            },
        ];

        if let Ok(extra) = self.extra_tools.read() {
            let mut names: Vec<_> = extra.keys().cloned().collect();
            names.sort();
            for name in names {
                if let Some(t) = extra.get(&name) {
                    tools.push(McpToolDefinition {
                        name: t.name().to_string(),
                        description: t.description().to_string(),
                        input_schema: t.parameters_schema(),
                    });
                }
            }
        }

        tools
    }

    async fn call_tool(&self, name: &str, arguments: Value) -> Result<McpCallToolResult> {
        let args = if arguments.is_null() {
            json!({})
        } else {
            arguments
        };

        let outcome = match name {
            "yggdryl_sql" => self.exec_sql_tool(&args).await,
            "yggdryl_data_read" => self.exec_data_read_tool(&args).await,
            "yggdryl_data_write" => self.exec_data_write_tool(&args).await,
            "yggdryl_data_convert" => self.exec_data_convert_tool(&args).await,
            "yggdryl_uri_inspect" => self.exec_uri_inspect_tool(&args).await,
            "yggdryl_compress" => self.exec_compress_tool(&args).await,
            "yggdryl_iceberg" => self.exec_iceberg_tool(&args).await,
            "yggdryl_memory" => self.exec_memory_tool(&args).await,
            "yggdryl_agent" => self.exec_agent_tool(&args).await,
            "yggdryl_models" => self.exec_models_tool(&args).await,
            "yggdryl_engine" => self.exec_engine_tool(&args),
            "yggdryl_system_status" => self.exec_system_status_tool(),
            other => {
                let custom_opt = self
                    .extra_tools
                    .read()
                    .ok()
                    .and_then(|g| g.get(other).cloned());
                if let Some(tool) = custom_opt {
                    match tool.execute(args).await {
                        Ok(res) => {
                            if res.success {
                                Ok(McpCallToolResult::success_text(res.output))
                            } else {
                                Ok(McpCallToolResult::error_text(res.output))
                            }
                        }
                        Err(e) => Ok(McpCallToolResult::error_text(e.to_string())),
                    }
                } else {
                    return Err(Error::Config(format!("unknown MCP tool '{other}'")));
                }
            }
        };

        // Per MCP specification, tool execution failures return `isError: true` inside `CallToolResult`
        // so LLM clients can observe and self-correct tool arguments cleanly!
        match outcome {
            Ok(res) => Ok(res),
            Err(err) => Ok(McpCallToolResult::error_text(err.to_string())),
        }
    }

    fn list_resources(&self) -> Vec<McpResourceDefinition> {
        vec![
            McpResourceDefinition {
                uri: "yggdryl://system/status".to_string(),
                name: "Yggdryl Live System, Compute Budget & DuckDB Spill Status".to_string(),
                description: Some(
                    "Live CPU/RAM/GPU probe, 3-tier hardware topology, AdaptiveComputeBudget, DuckDB 2.0 config, and DramPool stats."
                        .to_string(),
                ),
                mime_type: Some(MimeType::ApplicationJson.as_str().to_string()),
            },
            McpResourceDefinition {
                uri: "yggdryl://hardware".to_string(),
                name: "Yggdryl 3-Tier Hardware Profile & Device Topology".to_string(),
                description: Some(
                    "Host HardwareProfile, 3-tier DeviceTopology stores & transfer links, active device selection, and MemoryLimits."
                        .to_string(),
                ),
                mime_type: Some(MimeType::ApplicationJson.as_str().to_string()),
            },
            McpResourceDefinition {
                uri: "yggdryl://models/recommendations".to_string(),
                name: "Yggdryl 3-Tier Ranked Model Recommendations".to_string(),
                description: Some(
                    "3-tier VRAM/RAM/SSD placement plans, negotiated served context & KV precision, and >=10 tok/s intelligence-ranked dense & sparse-MoE recommendations."
                        .to_string(),
                ),
                mime_type: Some(MimeType::ApplicationJson.as_str().to_string()),
            },
            McpResourceDefinition {
                uri: "yggdryl://engine/ledger".to_string(),
                name: "Yggdryl Single-Authority Engine MemoryLedger".to_string(),
                description: Some(
                    "Live DeviceVram, HostRam, and VolumeSsd store budgets, committed reservations, yieldable caches, and configured MemoryLimits."
                        .to_string(),
                ),
                mime_type: Some(MimeType::ApplicationJson.as_str().to_string()),
            },
            McpResourceDefinition {
                uri: "yggdryl://system/config".to_string(),
                name: "Yggdryl Active Configuration".to_string(),
                description: Some("Unified Yggdryl core configuration JSON.".to_string()),
                mime_type: Some(MimeType::ApplicationJson.as_str().to_string()),
            },
            McpResourceDefinition {
                uri: "yggdryl://agents/list".to_string(),
                name: "Yggdryl Registered UUIDv7 Agents".to_string(),
                description: Some(
                    "Active and persisted Yggdryl agents with RFC 9562 UUIDv7, URIs, and backing models."
                        .to_string(),
                ),
                mime_type: Some(MimeType::ApplicationJson.as_str().to_string()),
            },
            McpResourceDefinition {
                uri: "yggdryl://memory/stats".to_string(),
                name: "Yggdryl Arrow + Iceberg v3 AI Memory Statistics".to_string(),
                description: Some(
                    "34-column ArrowMemoryStore branch, hourly partition, and record counts."
                        .to_string(),
                ),
                mime_type: Some(MimeType::ApplicationJson.as_str().to_string()),
            },
        ]
    }

    fn list_resource_templates(&self) -> Vec<McpResourceTemplate> {
        vec![
            McpResourceTemplate {
                uri_template: "file:///{path}".to_string(),
                name: "Local Tabular or Raw File Resource".to_string(),
                description: Some(
                    "Reads any local file, multi-part folder, compressed stream, or .zip#entry with automatic MediaType detection."
                        .to_string(),
                ),
                mime_type: Some(MimeType::ApplicationXNdjson.as_str().to_string()),
            },
            McpResourceTemplate {
                uri_template: "mem://{namespace}/{name}".to_string(),
                name: "In-Memory Yggdryl RAM / DRAM Resource".to_string(),
                description: Some("Reads an in-memory mem:// table or object.".to_string()),
                mime_type: Some(MimeType::ApplicationXNdjson.as_str().to_string()),
            },
            McpResourceTemplate {
                uri_template: "iceberg://{branch}/{table}".to_string(),
                name: "Apache Iceberg v3 Table Preview Resource".to_string(),
                description: Some(
                    "Streams a bounded JSONL preview + schema from an Iceberg v3 table."
                        .to_string(),
                ),
                mime_type: Some(MimeType::ApplicationXNdjson.as_str().to_string()),
            },
        ]
    }

    async fn read_resource(&self, uri: &str) -> Result<Vec<McpResourceContents>> {
        match uri {
            "yggdryl://system/status" => {
                let res = self.exec_system_status_tool()?;
                let text = res
                    .structured_content
                    .map(|v| serde_json::to_string_pretty(&v).unwrap_or_default())
                    .unwrap_or_default();
                return Ok(vec![McpResourceContents {
                    uri: uri.to_string(),
                    mime_type: Some(MimeType::ApplicationJson.as_str().to_string()),
                    text: Some(text),
                    blob: None,
                }]);
            }
            "yggdryl://hardware" => {
                let hw = SystemProbe::probe_fast();
                let topo = self.supervisor.topology();
                let doc = json!({
                    "hardware": hw,
                    "topology": topo,
                    "active_devices": self.supervisor.active_devices(),
                    "limits": self.supervisor.memory_limits(),
                });
                return Ok(vec![McpResourceContents {
                    uri: uri.to_string(),
                    mime_type: Some(MimeType::ApplicationJson.as_str().to_string()),
                    text: Some(serde_json::to_string_pretty(&doc)?),
                    blob: None,
                }]);
            }
            "yggdryl://models/recommendations" => {
                let res = self
                    .exec_models_tool(&json!({ "action": "recommend" }))
                    .await?;
                let text = res
                    .structured_content
                    .map(|v| serde_json::to_string_pretty(&v).unwrap_or_default())
                    .unwrap_or_default();
                return Ok(vec![McpResourceContents {
                    uri: uri.to_string(),
                    mime_type: Some(MimeType::ApplicationJson.as_str().to_string()),
                    text: Some(text),
                    blob: None,
                }]);
            }
            "yggdryl://engine/ledger" => {
                let res = self.exec_engine_tool(&json!({ "action": "ledger" }))?;
                let text = res
                    .structured_content
                    .map(|v| serde_json::to_string_pretty(&v).unwrap_or_default())
                    .unwrap_or_default();
                return Ok(vec![McpResourceContents {
                    uri: uri.to_string(),
                    mime_type: Some(MimeType::ApplicationJson.as_str().to_string()),
                    text: Some(text),
                    blob: None,
                }]);
            }
            "yggdryl://system/config" => {
                let cfg = self
                    .shared_config
                    .read()
                    .map(|c| c.clone())
                    .unwrap_or_default();
                return Ok(vec![McpResourceContents {
                    uri: uri.to_string(),
                    mime_type: Some(MimeType::ApplicationJson.as_str().to_string()),
                    text: Some(serde_json::to_string_pretty(&cfg)?),
                    blob: None,
                }]);
            }
            "yggdryl://agents/list" => {
                let res = self.exec_agent_tool(&json!({ "action": "list" })).await?;
                let text = res
                    .structured_content
                    .map(|v| serde_json::to_string_pretty(&v).unwrap_or_default())
                    .unwrap_or_default();
                return Ok(vec![McpResourceContents {
                    uri: uri.to_string(),
                    mime_type: Some(MimeType::ApplicationJson.as_str().to_string()),
                    text: Some(text),
                    blob: None,
                }]);
            }
            "yggdryl://memory/stats" => {
                let res = self.exec_memory_tool(&json!({ "action": "stats" })).await?;
                let text = res
                    .structured_content
                    .map(|v| serde_json::to_string_pretty(&v).unwrap_or_default())
                    .unwrap_or_default();
                return Ok(vec![McpResourceContents {
                    uri: uri.to_string(),
                    mime_type: Some(MimeType::ApplicationJson.as_str().to_string()),
                    text: Some(text),
                    blob: None,
                }]);
            }
            _ => {}
        }

        // Arbitrary Yggdryl URI resource read with full `MediaType<MimeType, MimeType>` awareness!
        let parsed = URI::parse(uri)?;
        let mt = parsed.media_type();
        if mt.encoding.is_tabular()
            || TableFormat::detect_from_uri(&parsed).is_some()
            || parsed.scheme() == "iceberg"
        {
            let opts = TableReadOptions {
                limit: Some(self.mcp_config.default_row_limit),
                ..Default::default()
            };
            let batches = GenericArrowReader::read_uri_batches(parsed, &opts).await?;
            let jsonl = if batches.is_empty() {
                String::new()
            } else {
                ArrowDisplay::render_batches(
                    &batches,
                    &DisplayOptions {
                        style: DisplayStyle::JsonLines,
                        max_rows: self.mcp_config.default_row_limit,
                        show_footer: false,
                        show_stats: false,
                        ..Default::default()
                    },
                )
            };
            return Ok(vec![McpResourceContents {
                uri: uri.to_string(),
                mime_type: Some(MimeType::ApplicationXNdjson.as_str().to_string()),
                text: Some(jsonl),
                blob: None,
            }]);
        }

        let bytes = match parsed.read_bytes().await {
            Ok(b) => b,
            Err(e) if is_not_found_error(&e) => Vec::new(),
            Err(e) => return Err(e),
        };
        let mime_str = mt.encoding().as_str().to_string();
        match String::from_utf8(bytes) {
            Ok(text) => Ok(vec![McpResourceContents {
                uri: uri.to_string(),
                mime_type: Some(mime_str),
                text: Some(text),
                blob: None,
            }]),
            Err(non_utf8) => Ok(vec![McpResourceContents {
                uri: uri.to_string(),
                mime_type: Some(mime_str),
                text: None,
                blob: Some(hex::encode(non_utf8.into_bytes())),
            }]),
        }
    }

    fn list_prompts(&self) -> Vec<McpPromptDefinition> {
        vec![
            McpPromptDefinition {
                name: "analyze_dataset".to_string(),
                description: Some(
                    "Inspect a dataset URI's MediaType, Arrow Schema, and DuckDB summary statistics."
                        .to_string(),
                ),
                arguments: vec![
                    McpPromptArgument {
                        name: "uri".to_string(),
                        description: Some("Target dataset URI (file, folder, .zip#entry, s3://, iceberg://)".to_string()),
                        required: true,
                    },
                    McpPromptArgument {
                        name: "focus".to_string(),
                        description: Some("Optional analytical question or focus area".to_string()),
                        required: false,
                    },
                ],
            },
            McpPromptDefinition {
                name: "duckdb_sql_assistant".to_string(),
                description: Some(
                    "Compose and run high-volume streaming DuckDB 2.0 + Yggdryl SQL across multiple URIs."
                        .to_string(),
                ),
                arguments: vec![
                    McpPromptArgument {
                        name: "question".to_string(),
                        description: Some("Analytical question to answer with SQL".to_string()),
                        required: true,
                    },
                    McpPromptArgument {
                        name: "uris".to_string(),
                        description: Some("Comma-separated source URIs".to_string()),
                        required: false,
                    },
                ],
            },
            McpPromptDefinition {
                name: "iceberg_table_ops".to_string(),
                description: Some(
                    "Guide Apache Iceberg v3 snapshot isolation, partition evolution, branching, and compaction."
                        .to_string(),
                ),
                arguments: vec![McpPromptArgument {
                    name: "uri".to_string(),
                    description: Some("Iceberg v3 table URI".to_string()),
                    required: true,
                }],
            },
        ]
    }

    async fn get_prompt(
        &self,
        name: &str,
        arguments: BTreeMap<String, String>,
    ) -> Result<McpGetPromptResult> {
        match name {
            "analyze_dataset" => {
                let uri = arguments
                    .get("uri")
                    .cloned()
                    .unwrap_or_else(|| "<URI>".to_string());
                let focus = arguments
                    .get("focus")
                    .cloned()
                    .unwrap_or_else(|| "general schema, data quality, and key distributions".to_string());
                Ok(McpGetPromptResult {
                    description: Some(format!("Dataset analysis workflow for '{uri}'")),
                    messages: vec![McpPromptMessage {
                        role: "user".to_string(),
                        content: McpContentBlock::text(format!(
                            "Analyze the Yggdryl dataset at `{uri}` focusing on: {focus}.\n\
                             1. Call `yggdryl_uri_inspect` on `{uri}` to inspect its `MediaType`, compression chain, and Arrow `Schema`.\n\
                             2. Call `yggdryl_sql` with `SUMMARIZE SELECT * FROM '{uri}'` or targeted aggregations to profile distributions and nulls.\n\
                             3. Summarize findings concisely."
                        )),
                    }],
                })
            }
            "duckdb_sql_assistant" => {
                let question = arguments
                    .get("question")
                    .cloned()
                    .unwrap_or_else(|| "Summarize the dataset".to_string());
                let uris = arguments.get("uris").cloned().unwrap_or_default();
                Ok(McpGetPromptResult {
                    description: Some("DuckDB 2.0 + Yggdryl streaming SQL workflow".to_string()),
                    messages: vec![McpPromptMessage {
                        role: "user".to_string(),
                        content: McpContentBlock::text(format!(
                            "Answer the following question using `yggdryl_sql`: {question}\n\
                             Source URIs: {uris}\n\
                             Note: You can query any Yggdryl URI directly in `FROM '<uri>'` or `JOIN '<uri>'` (including `.jsonl.gz`, `.zip#entry.csv`, `mem://`, `iceberg://`), use `yggdryl_media_type(uri)` and `yggdryl_uuid_v7()`, and stream large outputs via `output_uri`."
                        )),
                    }],
                })
            }
            "iceberg_table_ops" => {
                let uri = arguments
                    .get("uri")
                    .cloned()
                    .unwrap_or_else(|| "<ICEBERG_URI>".to_string());
                Ok(McpGetPromptResult {
                    description: Some(format!("Apache Iceberg v3 operations for '{uri}'")),
                    messages: vec![McpPromptMessage {
                        role: "user".to_string(),
                        content: McpContentBlock::text(format!(
                            "Inspect and manage the Apache Iceberg v3 table at `{uri}` using `yggdryl_iceberg`:\n\
                             1. Run `action: \"stats\"` and `action: \"properties\"` to verify Snapshot isolation (`isolation-level = snapshot`) and retry settings.\n\
                             2. Run `action: \"partition_spec\"` to inspect active partition transforms (`identity`, `bucket[N]`, `truncate[W]`, `hour`, `day`, `month`, `year`)."
                        )),
                    }],
                })
            }
            other => Err(Error::Config(format!("unknown MCP prompt '{other}'"))),
        }
    }

    async fn handle_request(&self, req: JsonRpcRequest) -> Option<JsonRpcResponse> {
        // Notifications (`notifications/initialized`, `notifications/cancelled`, etc.) have `id == None`
        // and MUST NOT produce a JSON-RPC response!
        let id = req.id.clone()?;

        let params = req.params.unwrap_or_else(|| json!({}));
        match req.method.as_str() {
            "initialize" => {
                let client_ver = params
                    .get("protocolVersion")
                    .and_then(|v| v.as_str())
                    .unwrap_or(MCP_DEFAULT_PROTOCOL_VERSION);
                let negotiated = if client_ver == MCP_STREAMABLE_PROTOCOL_VERSION {
                    MCP_STREAMABLE_PROTOCOL_VERSION
                } else {
                    MCP_DEFAULT_PROTOCOL_VERSION
                };
                let init = McpInitializeResult {
                    protocol_version: negotiated.to_string(),
                    capabilities: McpCapabilities::default(),
                    server_info: self.server_info(),
                    instructions: Some(
                        "Yggdryl MCP server ready: use yggdryl_sql for DuckDB 2.0 + Arrow 60 SQL over any URI, yggdryl_data_read/write/convert for universal tabular I/O, yggdryl_uri_inspect for MediaType & ls/glob, yggdryl_iceberg for Iceberg v3, yggdryl_memory for AI memory, and yggdryl_agent for UUIDv7 agents."
                            .to_string(),
                    ),
                };
                match serde_json::to_value(init) {
                    Ok(v) => Some(JsonRpcResponse::ok(id, v)),
                    Err(e) => Some(JsonRpcResponse::err(id, JsonRpcError::internal(e.to_string()))),
                }
            }
            "ping" => Some(JsonRpcResponse::ok(id, json!({}))),
            "tools/list" => {
                let list = self.list_tools();
                Some(JsonRpcResponse::ok(id, json!({ "tools": list })))
            }
            "tools/call" => {
                let Some(tool_name) = params.get("name").and_then(|v| v.as_str()) else {
                    return Some(JsonRpcResponse::err(
                        id,
                        JsonRpcError::invalid_params("tools/call requires string 'name'"),
                    ));
                };
                let arguments = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
                match self.call_tool(tool_name, arguments).await {
                    Ok(res) => match serde_json::to_value(res) {
                        Ok(v) => Some(JsonRpcResponse::ok(id, v)),
                        Err(e) => {
                            Some(JsonRpcResponse::err(id, JsonRpcError::internal(e.to_string())))
                        }
                    },
                    Err(e) => Some(JsonRpcResponse::err(
                        id,
                        JsonRpcError::invalid_params(e.to_string()),
                    )),
                }
            }
            "resources/list" => {
                let resources = self.list_resources();
                Some(JsonRpcResponse::ok(id, json!({ "resources": resources })))
            }
            "resources/templates/list" => {
                let templates = self.list_resource_templates();
                Some(JsonRpcResponse::ok(
                    id,
                    json!({ "resourceTemplates": templates }),
                ))
            }
            "resources/read" => {
                let Some(uri) = params.get("uri").and_then(|v| v.as_str()) else {
                    return Some(JsonRpcResponse::err(
                        id,
                        JsonRpcError::invalid_params("resources/read requires string 'uri'"),
                    ));
                };
                match self.read_resource(uri).await {
                    Ok(contents) => Some(JsonRpcResponse::ok(id, json!({ "contents": contents }))),
                    Err(e) => Some(JsonRpcResponse::err(
                        id,
                        JsonRpcError::invalid_params(e.to_string()),
                    )),
                }
            }
            "prompts/list" => {
                let prompts = self.list_prompts();
                Some(JsonRpcResponse::ok(id, json!({ "prompts": prompts })))
            }
            "prompts/get" => {
                let Some(pname) = params.get("name").and_then(|v| v.as_str()) else {
                    return Some(JsonRpcResponse::err(
                        id,
                        JsonRpcError::invalid_params("prompts/get requires string 'name'"),
                    ));
                };
                let mut map = BTreeMap::new();
                if let Some(obj) = params.get("arguments").and_then(|v| v.as_object()) {
                    for (k, v) in obj {
                        let s = v
                            .as_str()
                            .map(ToString::to_string)
                            .unwrap_or_else(|| v.to_string());
                        map.insert(k.clone(), s);
                    }
                }
                match self.get_prompt(pname, map).await {
                    Ok(res) => match serde_json::to_value(res) {
                        Ok(v) => Some(JsonRpcResponse::ok(id, v)),
                        Err(e) => {
                            Some(JsonRpcResponse::err(id, JsonRpcError::internal(e.to_string())))
                        }
                    },
                    Err(e) => Some(JsonRpcResponse::err(
                        id,
                        JsonRpcError::invalid_params(e.to_string()),
                    )),
                }
            }
            "logging/setLevel" => Some(JsonRpcResponse::ok(id, json!({}))),
            other => Some(JsonRpcResponse::err(id, JsonRpcError::method_not_found(other))),
        }
    }
}

// =============================================================================
// Lightweight Pure-Tokio HTTP/1.1 + SSE MCP Transport
// =============================================================================

async fn handle_http_connection(
    stream: TcpStream,
    server: Arc<YggdrylMcpServer>,
    sse_tx: broadcast::Sender<String>,
    bound_addr: SocketAddr,
) -> Result<()> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    loop {
        let mut req_line = String::new();
        let n = reader.read_line(&mut req_line).await?;
        if n == 0 {
            break;
        }
        let trimmed_req = req_line.trim();
        if trimmed_req.is_empty() {
            continue;
        }

        let mut parts = trimmed_req.split_whitespace();
        let method = parts.next().unwrap_or("").to_ascii_uppercase();
        let full_path = parts.next().unwrap_or("/");
        let path = full_path.split('?').next().unwrap_or(full_path);

        let mut content_length: usize = 0;
        let mut keep_alive = true;
        loop {
            let mut hline = String::new();
            let hn = reader.read_line(&mut hline).await?;
            if hn == 0 || hline.trim().is_empty() {
                break;
            }
            if let Some((k, v)) = hline.split_once(':') {
                let key = k.trim();
                let val = v.trim();
                if key.eq_ignore_ascii_case("content-length") {
                    content_length = val.parse::<usize>().unwrap_or(0);
                } else if key.eq_ignore_ascii_case("connection")
                    && val.eq_ignore_ascii_case("close")
                {
                    keep_alive = false;
                }
            }
        }

        let mut body = vec![0u8; content_length];
        if content_length > 0 {
            reader.read_exact(&mut body).await?;
        }

        match (method.as_str(), path) {
            ("OPTIONS", _) => {
                write_http_response(&mut write_half, 204, "No Content", "text/plain", b"").await?;
            }
            ("GET", "/health") => {
                let info = server.server_info();
                let payload = serde_json::to_vec(&json!({
                    "status": "ok",
                    "server": info,
                    "protocolVersion": MCP_DEFAULT_PROTOCOL_VERSION,
                    "tools": server.list_tools().len(),
                }))?;
                write_http_response(
                    &mut write_half,
                    200,
                    "OK",
                    "application/json",
                    &payload,
                )
                .await?;
            }
            ("GET", "/sse") => {
                let headers = "HTTP/1.1 200 OK\r\n\
                    Content-Type: text/event-stream\r\n\
                    Cache-Control: no-cache\r\n\
                    Connection: keep-alive\r\n\
                    Access-Control-Allow-Origin: *\r\n\r\n";
                write_half.write_all(headers.as_bytes()).await?;
                let endpoint_event =
                    format!("event: endpoint\ndata: http://{bound_addr}/message\n\n");
                write_half.write_all(endpoint_event.as_bytes()).await?;
                write_half.flush().await?;

                let mut sse_rx = sse_tx.subscribe();
                while let Ok(msg) = sse_rx.recv().await {
                    let frame = format!("event: message\ndata: {msg}\n\n");
                    if write_half.write_all(frame.as_bytes()).await.is_err() {
                        break;
                    }
                    if write_half.flush().await.is_err() {
                        break;
                    }
                }
                break;
            }
            ("POST", "/" | "/mcp" | "/message") => {
                match server.handle_jsonrpc_bytes(&body).await? {
                    Some(resp_bytes) => {
                        if path == "/message" {
                            if let Ok(s) = std::str::from_utf8(&resp_bytes) {
                                let _ = sse_tx.send(s.to_string());
                            }
                        }
                        write_http_response(
                            &mut write_half,
                            200,
                            "OK",
                            "application/json",
                            &resp_bytes,
                        )
                        .await?;
                    }
                    None => {
                        write_http_response(&mut write_half, 202, "Accepted", "text/plain", b"")
                            .await?;
                    }
                }
            }
            _ => {
                let err_body = serde_json::to_vec(&json!({
                    "error": "not_found",
                    "endpoints": ["POST /mcp", "POST /message", "GET /sse", "GET /health"]
                }))?;
                write_http_response(
                    &mut write_half,
                    404,
                    "Not Found",
                    "application/json",
                    &err_body,
                )
                .await?;
            }
        }

        if !keep_alive {
            break;
        }
    }

    Ok(())
}

async fn write_http_response<W: AsyncWrite + Unpin>(
    writer: &mut W,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
) -> Result<()> {
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Access-Control-Allow-Origin: *\r\n\
         Access-Control-Allow-Methods: GET, POST, OPTIONS\r\n\
         Access-Control-Allow-Headers: Content-Type, Accept, MCP-Protocol-Version\r\n\r\n",
        body.len()
    );
    writer.write_all(header.as_bytes()).await?;
    if !body.is_empty() {
        writer.write_all(body).await?;
    }
    writer.flush().await?;
    Ok(())
}

// =============================================================================
// JSON Parameter Helpers
// =============================================================================

fn required_str<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args.get(key)
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| Error::Config(format!("missing required string parameter '{key}'")))
}

fn opt_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
}

fn opt_string_vec(args: &Value, key: &str) -> Option<Vec<String>> {
    args.get(key).and_then(|v| v.as_array()).map(|arr| {
        arr.iter()
            .filter_map(|x| x.as_str().map(ToString::to_string))
            .collect()
    })
}

fn parse_write_mode_opt(raw: Option<&str>, default_mode: WriteMode) -> Result<WriteMode> {
    match raw {
        Some(s) if !s.trim().is_empty() => s.parse::<WriteMode>(),
        _ => Ok(default_mode),
    }
}

fn parse_mcp_by_selector(args: &Value, default_dedup_on_read: bool) -> Result<Option<BySelector>> {
    let Some(by_val) = args.get("by") else {
        return Ok(None);
    };
    if by_val.is_null() {
        return Ok(None);
    }

    let mut sel = if let Some(s) = by_val.as_str() {
        if s.trim().is_empty() {
            return Ok(None);
        }
        BySelector::parse(s)?
    } else if let Some(arr) = by_val.as_array() {
        let cols: Vec<String> = arr
            .iter()
            .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
            .filter(|s| !s.is_empty())
            .collect();
        if cols.is_empty() {
            return Ok(None);
        }
        BySelector::columns(cols)
    } else {
        return Err(Error::Config(
            "'by' parameter must be a column/predicate string or an array of column names"
                .to_string(),
        ));
    };

    if let Some(ord) = opt_str(args, "order_by") {
        sel = sel.with_order_by(ord);
    }
    if let Some(k_str) = opt_str(args, "keep") {
        sel = sel.with_keep(k_str.parse::<ByKeepStrategy>()?);
    }

    if let Some(explicit_dedup) = args.get("deduplicate").and_then(|v| v.as_bool()) {
        sel.deduplicate_on_read = explicit_dedup;
    } else if default_dedup_on_read
        && !sel.columns.is_empty()
        && sel.predicate.is_none()
        && sel.range_min.is_none()
        && sel.range_max.is_none()
    {
        sel.deduplicate_on_read = true;
    }

    Ok(Some(sel))
}

fn parse_compression_opt(raw: Option<&str>) -> TableCompression {
    match raw.unwrap_or("auto").to_ascii_lowercase().as_str() {
        "none" | "uncompressed" => TableCompression::None,
        "gzip" | "gz" => TableCompression::Gzip,
        "zstd" | "zst" => TableCompression::Zstd,
        "lz4" => TableCompression::Lz4,
        "snappy" => TableCompression::Snappy,
        "deflate" => TableCompression::Deflate,
        _ => TableCompression::Auto,
    }
}

