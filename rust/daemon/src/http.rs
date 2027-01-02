//! Pure-Tokio HTTP/1.1 + Server-Sent Events (SSE) server for `yggdryl-daemon`.
//!
//! Supported endpoints:
//! - `GET  /health`
//! - `POST /api/rpc`
//! - `POST /api/chat/stream` (SSE)
//! - `GET  /v1/models` & `GET /inference/v1/models`
//! - `POST /v1/chat/completions` & `POST /inference/v1/chat/completions` (JSON + `stream: true` SSE)
//! - `POST /mcp`, `POST /message`, `GET /sse` (delegated to `YggdrylMcpServer`)

use std::net::SocketAddr;
use std::sync::Arc;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc};

use yggdryl::engine::StreamCallback;
use yggdryl::error::{Error, Result};
use yggdryl::iceberg::monotonic_now_ns;
use yggdryl::llm::StreamChunk;
use yggdryl::uuid_ext::uuid_v7_now;

use crate::service::DaemonService;

/// Active handle to a running `yggdryl-daemon` HTTP/1.1 + SSE server.
pub struct DaemonHttpServerHandle {
    local_addr: SocketAddr,
    shutdown_notify: Arc<tokio::sync::Notify>,
    join_handle: Option<tokio::task::JoinHandle<()>>,
}

impl DaemonHttpServerHandle {
    /// Bound socket address (useful when binding `127.0.0.1:0` in integration tests).
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Root HTTP endpoint URL (`http://<host>:<port>`).
    pub fn endpoint_url(&self) -> String {
        format!("http://{}", self.local_addr)
    }

    /// OpenAI-compatible base URL (`http://<host>:<port>/v1`).
    pub fn openai_endpoint_url(&self) -> String {
        format!("http://{}/v1", self.local_addr)
    }

    /// MCP HTTP endpoint URL (`http://<host>:<port>/mcp`).
    pub fn mcp_endpoint_url(&self) -> String {
        format!("http://{}/mcp", self.local_addr)
    }

    /// Waits until the server stops (e.g. via `system.shutdown` RPC).
    pub async fn wait(&mut self) {
        if let Some(jh) = self.join_handle.take() {
            let _ = jh.await;
        }
    }

    /// Gracefully stops the HTTP listener loop and waits for termination.
    pub async fn shutdown(&mut self) {
        self.shutdown_notify.notify_waiters();
        if let Some(jh) = self.join_handle.take() {
            let _ = jh.await;
        }
    }
}

/// Starts the `yggdryl-daemon` HTTP/1.1 + SSE server bound to `bind_addr`.
pub async fn start_http_server(
    service: Arc<DaemonService>,
    bind_addr: &str,
) -> Result<DaemonHttpServerHandle> {
    let listener = TcpListener::bind(bind_addr).await?;
    let local_addr = listener.local_addr()?;
    let shutdown_notify = service.shutdown_notify();
    let loop_shutdown = Arc::clone(&shutdown_notify);
    let (mcp_sse_tx, _) = broadcast::channel::<String>(128);

    let join_handle = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = loop_shutdown.notified() => {
                    break;
                }
                accept_res = listener.accept() => {
                    match accept_res {
                        Ok((stream, _peer)) => {
                            let _ = stream.set_nodelay(true);
                            let svc = Arc::clone(&service);
                            let sse_tx = mcp_sse_tx.clone();
                            tokio::spawn(async move {
                                let _ = handle_connection(stream, svc, sse_tx, local_addr).await;
                            });
                        }
                        Err(_) => break,
                    }
                }
            }
        }
    });

    Ok(DaemonHttpServerHandle {
        local_addr,
        shutdown_notify,
        join_handle: Some(join_handle),
    })
}

async fn handle_connection(
    stream: TcpStream,
    service: Arc<DaemonService>,
    mcp_sse_tx: broadcast::Sender<String>,
    bound_addr: SocketAddr,
) -> Result<()> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let addr_str = bound_addr.to_string();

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

        let mut content_length: Option<usize> = None;
        let mut is_chunked = false;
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
                    content_length = val.parse::<usize>().ok();
                } else if key.eq_ignore_ascii_case("transfer-encoding")
                    && val.to_ascii_lowercase().contains("chunked")
                {
                    is_chunked = true;
                } else if key.eq_ignore_ascii_case("connection")
                    && val.eq_ignore_ascii_case("close")
                {
                    keep_alive = false;
                }
            }
        }

        let body = if is_chunked {
            read_chunked_body(&mut reader).await?
        } else if let Some(len) = content_length {
            let mut buf = vec![0u8; len];
            if len > 0 {
                reader.read_exact(&mut buf).await?;
            }
            buf
        } else {
            Vec::new()
        };

        match (method.as_str(), path) {
            ("OPTIONS", _) => {
                write_http_response(&mut write_half, 204, "No Content", "text/plain", b"").await?;
            }

            ("GET", "/health") => {
                let payload = service.health_payload(&addr_str).await;
                let bytes = serde_json::to_vec(&payload)?;
                write_http_response(&mut write_half, 200, "OK", "application/json", &bytes).await?;
            }

            ("POST", "/api/rpc") => {
                match serde_json::from_slice::<Value>(&body) {
                    Ok(req_val) => {
                        let resp = service.handle_jsonrpc_value(req_val).await;
                        let bytes = serde_json::to_vec(&resp)?;
                        write_http_response(&mut write_half, 200, "OK", "application/json", &bytes)
                            .await?;
                    }
                    Err(e) => {
                        let err_bytes = serde_json::to_vec(&json!({
                            "jsonrpc": "2.0",
                            "id": null,
                            "error": {
                                "code": -32700,
                                "message": format!("invalid JSON payload: {e}"),
                            }
                        }))?;
                        write_http_response(
                            &mut write_half,
                            400,
                            "Bad Request",
                            "application/json",
                            &err_bytes,
                        )
                        .await?;
                    }
                }
            }

            ("POST", "/api/chat/stream") => {
                let parsed_body = match serde_json::from_slice::<Value>(&body) {
                    Ok(v) => v,
                    Err(e) => {
                        let err_bytes = serde_json::to_vec(&json!({
                            "error": format!("invalid JSON body: {e}")
                        }))?;
                        write_http_response(
                            &mut write_half,
                            400,
                            "Bad Request",
                            "application/json",
                            &err_bytes,
                        )
                        .await?;
                        if !keep_alive {
                            break;
                        }
                        continue;
                    }
                };

                write_sse_headers(&mut write_half).await?;
                let (tx, mut rx) = mpsc::unbounded_channel::<String>();
                let cb: StreamCallback = Arc::new(move |chunk: StreamChunk| {
                    if !chunk.delta.is_empty() {
                        let _ = tx.send(chunk.delta);
                    }
                });
                let svc = Arc::clone(&service);
                let mut gen_fut = Box::pin(async move {
                    svc.execute_chat_stream(&parsed_body, cb).await
                });

                let mut closed = false;
                let final_res = loop {
                    tokio::select! {
                        biased;
                        maybe_tok = rx.recv() => {
                            if let Some(tok) = maybe_tok {
                                let evt = json!({ "type": "token", "text": tok });
                                if write_sse_data(&mut write_half, &evt.to_string()).await.is_err() {
                                    closed = true;
                                    break Err(Error::Engine("client closed SSE stream".to_string()));
                                }
                            }
                        }
                        res = &mut gen_fut => {
                            while let Ok(tok) = rx.try_recv() {
                                let evt = json!({ "type": "token", "text": tok });
                                if write_sse_data(&mut write_half, &evt.to_string()).await.is_err() {
                                    closed = true;
                                    break;
                                }
                            }
                            break res;
                        }
                    }
                };

                if !closed {
                    match final_res {
                        Ok(resp_val) => {
                            let done_evt = json!({ "type": "done", "response": resp_val });
                            let _ = write_sse_data(&mut write_half, &done_evt.to_string()).await;
                        }
                        Err(e) => {
                            let err_evt = json!({ "type": "error", "message": e.to_string() });
                            let _ = write_sse_data(&mut write_half, &err_evt.to_string()).await;
                        }
                    }
                }
                break;
            }

            ("GET", "/v1/models" | "/inference/v1/models") => {
                let payload = service.openai_models_list().await;
                let bytes = serde_json::to_vec(&payload)?;
                write_http_response(&mut write_half, 200, "OK", "application/json", &bytes).await?;
            }

            ("POST", "/v1/chat/completions" | "/inference/v1/chat/completions") => {
                let parsed_body = match serde_json::from_slice::<Value>(&body) {
                    Ok(v) => v,
                    Err(e) => {
                        write_openai_error(
                            &mut write_half,
                            400,
                            "Bad Request",
                            &format!("invalid JSON body: {e}"),
                            "invalid_request_error",
                        )
                        .await?;
                        if !keep_alive {
                            break;
                        }
                        continue;
                    }
                };

                let is_stream = parsed_body
                    .get("stream")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);

                if !is_stream {
                    match service
                        .execute_openai_chat_completions(&parsed_body, None)
                        .await
                    {
                        Ok((_, payload)) => {
                            let bytes = serde_json::to_vec(&payload)?;
                            write_http_response(
                                &mut write_half,
                                200,
                                "OK",
                                "application/json",
                                &bytes,
                            )
                            .await?;
                        }
                        Err(e) => {
                            let (status, reason, err_type) = classify_http_error(&e);
                            write_openai_error(
                                &mut write_half,
                                status,
                                reason,
                                &e.to_string(),
                                err_type,
                            )
                            .await?;
                        }
                    }
                } else {
                    // Pre-validate model readiness before switching wire protocol to SSE!
                    if let Err(e) = service.precheck_openai_request(&parsed_body).await {
                        let (status, reason, err_type) = classify_http_error(&e);
                        write_openai_error(
                            &mut write_half,
                            status,
                            reason,
                            &e.to_string(),
                            err_type,
                        )
                        .await?;
                        if !keep_alive {
                            break;
                        }
                        continue;
                    }

                    write_sse_headers(&mut write_half).await?;
                    let chunk_id = format!("chatcmpl-{}", uuid_v7_now().simple());
                    let created = (monotonic_now_ns() / 1_000_000_000).max(0);
                    let model_label = parsed_body
                        .get("model")
                        .and_then(|v| v.as_str())
                        .unwrap_or("yggdryl")
                        .to_string();

                    let role_chunk = json!({
                        "id": chunk_id,
                        "object": "chat.completion.chunk",
                        "created": created,
                        "model": model_label,
                        "choices": [{
                            "index": 0,
                            "delta": { "role": "assistant", "content": "" },
                            "finish_reason": Value::Null,
                        }]
                    });
                    if write_sse_data(&mut write_half, &role_chunk.to_string())
                        .await
                        .is_err()
                    {
                        break;
                    }

                    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
                    let cb: StreamCallback = Arc::new(move |chunk: StreamChunk| {
                        if !chunk.delta.is_empty() {
                            let _ = tx.send(chunk.delta);
                        }
                    });
                    let svc = Arc::clone(&service);
                    let req_clone = parsed_body.clone();
                    let mut gen_fut = Box::pin(async move {
                        svc.execute_openai_chat_completions(&req_clone, Some(cb))
                            .await
                    });

                    let mut closed = false;
                    let final_res = loop {
                        tokio::select! {
                            biased;
                            maybe_tok = rx.recv() => {
                                if let Some(tok) = maybe_tok {
                                    let tok_chunk = json!({
                                        "id": chunk_id,
                                        "object": "chat.completion.chunk",
                                        "created": created,
                                        "model": model_label,
                                        "choices": [{
                                            "index": 0,
                                            "delta": { "content": tok },
                                            "finish_reason": Value::Null,
                                        }]
                                    });
                                    if write_sse_data(&mut write_half, &tok_chunk.to_string()).await.is_err() {
                                        closed = true;
                                        break Err(Error::Engine("client closed stream".to_string()));
                                    }
                                }
                            }
                            res = &mut gen_fut => {
                                while let Ok(tok) = rx.try_recv() {
                                    let tok_chunk = json!({
                                        "id": chunk_id,
                                        "object": "chat.completion.chunk",
                                        "created": created,
                                        "model": model_label,
                                        "choices": [{
                                            "index": 0,
                                            "delta": { "content": tok },
                                            "finish_reason": Value::Null,
                                        }]
                                    });
                                    if write_sse_data(&mut write_half, &tok_chunk.to_string()).await.is_err() {
                                        closed = true;
                                        break;
                                    }
                                }
                                break res;
                            }
                        }
                    };

                    if !closed {
                        match final_res {
                            Ok((_, done_payload)) => {
                                let finish_reason = done_payload["choices"][0]["finish_reason"]
                                    .as_str()
                                    .unwrap_or("stop");
                                let end_chunk = json!({
                                    "id": chunk_id,
                                    "object": "chat.completion.chunk",
                                    "created": created,
                                    "model": model_label,
                                    "choices": [{
                                        "index": 0,
                                        "delta": {},
                                        "finish_reason": finish_reason,
                                    }]
                                });
                                let _ =
                                    write_sse_data(&mut write_half, &end_chunk.to_string()).await;
                                let _ = write_sse_data(&mut write_half, "[DONE]").await;
                            }
                            Err(e) => {
                                let err_chunk = json!({
                                    "error": { "message": e.to_string(), "type": "server_error" }
                                });
                                let _ =
                                    write_sse_data(&mut write_half, &err_chunk.to_string()).await;
                                let _ = write_sse_data(&mut write_half, "[DONE]").await;
                            }
                        }
                    }
                    break;
                }
            }

            ("GET", "/sse") => {
                write_sse_headers(&mut write_half).await?;
                let endpoint_event =
                    format!("event: endpoint\ndata: http://{bound_addr}/message\n\n");
                write_half.write_all(endpoint_event.as_bytes()).await?;
                write_half.flush().await?;

                let mut sse_rx = mcp_sse_tx.subscribe();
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

            ("POST", "/mcp" | "/message") => {
                let mcp = service.mcp_server().await;
                match mcp.handle_jsonrpc_bytes(&body).await? {
                    Some(resp_bytes) => {
                        if path == "/message" {
                            if let Ok(s) = std::str::from_utf8(&resp_bytes) {
                                let _ = mcp_sse_tx.send(s.to_string());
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

            ("GET", "/" | "/index.html" | "/styles.css" | "/app.js" | "/favicon.svg") => {
                let (status, reason, ctype, content) = resolve_site_asset(path, &addr_str);
                write_http_response(&mut write_half, status, reason, ctype, &content).await?;
            }

            ("GET", "/api/site-info") => {
                let info = serde_json::to_vec(&json!({
                    "ok": true,
                    "site": "@yggdryl/site",
                    "servedBy": "yggdryl-daemon",
                    "version": env!("CARGO_PKG_VERSION"),
                    "upstreamDaemon": format!("http://{addr_str}"),
                    "wasm": { "loaded": true, "abiVersion": 1 }
                }))?;
                write_http_response(&mut write_half, 200, "OK", "application/json", &info).await?;
            }

            _ => {
                let not_found = serde_json::to_vec(&json!({
                    "error": "not_found",
                    "path": path,
                    "endpoints": [
                        "GET /",
                        "GET /health",
                        "POST /api/rpc",
                        "POST /api/chat/stream",
                        "GET /v1/models",
                        "POST /v1/chat/completions",
                        "POST /mcp",
                        "POST /message",
                        "GET /sse"
                    ]
                }))?;
                write_http_response(
                    &mut write_half,
                    404,
                    "Not Found",
                    "application/json",
                    &not_found,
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

async fn read_chunked_body<R: AsyncBufReadExt + AsyncReadExt + Unpin>(
    reader: &mut R,
) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let mut size_line = String::new();
        let n = reader.read_line(&mut size_line).await?;
        if n == 0 {
            break;
        }
        let hex_part = size_line
            .trim()
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        if hex_part.is_empty() {
            continue;
        }
        let chunk_len = usize::from_str_radix(hex_part, 16)
            .map_err(|e| Error::Config(format!("invalid HTTP chunk size '{hex_part}': {e}")))?;
        if chunk_len == 0 {
            let mut trailer = String::new();
            let _ = reader.read_line(&mut trailer).await;
            break;
        }
        let start = out.len();
        out.resize(start + chunk_len, 0u8);
        reader.read_exact(&mut out[start..]).await?;
        let mut crlf = [0u8; 2];
        reader.read_exact(&mut crlf).await?;
    }
    Ok(out)
}

fn classify_http_error(err: &Error) -> (u16, &'static str, &'static str) {
    match err {
        Error::ModelNotFound(_) => (404, "Not Found", "model_not_found"),
        Error::Config(_) | Error::ContextLengthExceeded { .. } => {
            (400, "Bad Request", "invalid_request_error")
        }
        Error::CapacityShortage { .. }
        | Error::InsufficientResources(_)
        | Error::Source { .. } => (503, "Service Unavailable", "service_unavailable"),
        _ => (500, "Internal Server Error", "server_error"),
    }
}

async fn write_openai_error<W: AsyncWrite + Unpin>(
    writer: &mut W,
    status: u16,
    reason: &str,
    message: &str,
    err_type: &str,
) -> Result<()> {
    let payload = serde_json::to_vec(&json!({
        "error": {
            "message": message,
            "type": err_type,
            "code": err_type,
        }
    }))?;
    write_http_response(writer, status, reason, "application/json", &payload).await
}

async fn write_sse_headers<W: AsyncWrite + Unpin>(writer: &mut W) -> Result<()> {
    let headers = "HTTP/1.1 200 OK\r\n\
        Content-Type: text/event-stream\r\n\
        Cache-Control: no-cache\r\n\
        Connection: keep-alive\r\n\
        Access-Control-Allow-Origin: *\r\n\
        Access-Control-Allow-Methods: GET, POST, OPTIONS\r\n\
        Access-Control-Allow-Headers: Content-Type, Accept, Authorization, MCP-Protocol-Version\r\n\r\n";
    writer.write_all(headers.as_bytes()).await?;
    writer.flush().await?;
    Ok(())
}

async fn write_sse_data<W: AsyncWrite + Unpin>(writer: &mut W, data: &str) -> Result<()> {
    let frame = format!("data: {data}\n\n");
    writer.write_all(frame.as_bytes()).await?;
    writer.flush().await?;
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
         Access-Control-Allow-Headers: Content-Type, Accept, Authorization, MCP-Protocol-Version\r\n\r\n",
        body.len()
    );
    writer.write_all(header.as_bytes()).await?;
    if !body.is_empty() {
        writer.write_all(body).await?;
    }
    writer.flush().await?;
    Ok(())
}

fn find_site_public_dir() -> Option<std::path::PathBuf> {
    if let Ok(custom) = std::env::var("YGGDRYL_SITE_PUBLIC_DIR") {
        let p = std::path::PathBuf::from(custom.trim());
        if p.join("index.html").is_file() {
            return Some(p);
        }
    }
    let mut roots: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            roots.push(dir.to_path_buf());
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        roots.push(cwd);
    }
    roots.push(std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")));

    for start in roots {
        let mut cur: Option<&std::path::Path> = Some(start.as_path());
        for _ in 0..7 {
            let Some(dir) = cur else { break };
            let candidate = dir.join("node").join("site").join("dist").join("public");
            if candidate.join("index.html").is_file() {
                return Some(candidate);
            }
            cur = dir.parent();
        }
    }
    None
}

fn resolve_site_asset(path: &str, addr_str: &str) -> (u16, &'static str, &'static str, Vec<u8>) {
    let (file_name, ctype) = match path {
        "/" | "/index.html" => ("index.html", "text/html; charset=utf-8"),
        "/styles.css" => ("styles.css", "text/css; charset=utf-8"),
        "/app.js" => ("app.js", "application/javascript; charset=utf-8"),
        "/favicon.svg" => ("favicon.svg", "image/svg+xml"),
        _ => ("index.html", "text/html; charset=utf-8"),
    };

    if let Some(pub_dir) = find_site_public_dir() {
        if let Ok(bytes) = std::fs::read(pub_dir.join(file_name)) {
            return (200, "OK", ctype, bytes);
        }
    }

    if file_name == "index.html" {
        let fallback = format!(
            "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><title>Yggdryl Daemon</title></head>\
             <body style=\"background:#090d16;color:#e5eefb;font-family:monospace;padding:32px;\">\
             <h2>Yggdryl Service Daemon Active (http://{addr_str})</h2>\
             <ul>\
               <li><a style=\"color:#38bdf8\" href=\"/health\">GET /health</a></li>\
               <li><a style=\"color:#38bdf8\" href=\"/v1/models\">GET /v1/models</a></li>\
               <li>POST /api/rpc · POST /v1/chat/completions · POST /mcp</li>\
             </ul>\
             <p>Run <code>npm --prefix node run build</code> or <code>yggdryl site</code> for the full 7-tab Web Workbench.</p>\
             </body></html>"
        );
        return (200, "OK", "text/html; charset=utf-8", fallback.into_bytes());
    }

    (404, "Not Found", "text/plain", b"asset not built".to_vec())
}
