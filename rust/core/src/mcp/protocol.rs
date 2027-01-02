//! Model Context Protocol (MCP) JSON-RPC 2.0 wire types and dual-mode stdio framing
//! (`Content-Length:` LSP headers and newline-delimited JSON-RPC).

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::error::{Error, Result};

/// Standard MCP protocol version negotiated by default (`2024-11-05`), while also accepting
/// newer streamable-HTTP protocol versions such as `2025-03-26`.
pub const MCP_DEFAULT_PROTOCOL_VERSION: &str = "2024-11-05";
pub const MCP_STREAMABLE_PROTOCOL_VERSION: &str = "2025-03-26";

pub const JSONRPC_VERSION: &str = "2.0";

pub const JSONRPC_PARSE_ERROR: i32 = -32700;
pub const JSONRPC_INVALID_REQUEST: i32 = -32600;
pub const JSONRPC_METHOD_NOT_FOUND: i32 = -32601;
pub const JSONRPC_INVALID_PARAMS: i32 = -32602;
pub const JSONRPC_INTERNAL_ERROR: i32 = -32603;

/// JSON-RPC 2.0 request/response identifier (`string`, `integer`, or `null`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum JsonRpcId {
    Number(i64),
    String(String),
    Null,
}

/// Incoming JSON-RPC 2.0 request or notification (when `id` is `None`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcRequest {
    #[serde(default = "default_jsonrpc_version")]
    pub jsonrpc: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<JsonRpcId>,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

fn default_jsonrpc_version() -> String {
    JSONRPC_VERSION.to_string()
}

impl JsonRpcRequest {
    pub fn new(id: impl Into<Option<JsonRpcId>>, method: impl Into<String>, params: Option<Value>) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id: id.into(),
            method: method.into(),
            params,
        }
    }

    pub fn is_notification(&self) -> bool {
        self.id.is_none()
    }
}

/// Standard JSON-RPC 2.0 error object.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcError {
    pub code: i32,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl JsonRpcError {
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub fn invalid_params(msg: impl Into<String>) -> Self {
        Self::new(JSONRPC_INVALID_PARAMS, msg)
    }

    pub fn method_not_found(method: &str) -> Self {
        Self::new(JSONRPC_METHOD_NOT_FOUND, format!("method not found: '{method}'"))
    }

    pub fn internal(msg: impl Into<String>) -> Self {
        Self::new(JSONRPC_INTERNAL_ERROR, msg)
    }
}

/// Outgoing JSON-RPC 2.0 response envelope.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    pub id: JsonRpcId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

impl JsonRpcResponse {
    pub fn ok(id: JsonRpcId, result: Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(id: JsonRpcId, error: JsonRpcError) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id,
            result: None,
            error: Some(error),
        }
    }
}

/// Server identity advertised during MCP `initialize`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpServerInfo {
    pub name: String,
    pub version: String,
}

/// Capability advertisement returned by MCP `initialize`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpCapabilities {
    pub tools: Value,
    pub resources: Value,
    pub prompts: Value,
}

impl Default for McpCapabilities {
    fn default() -> Self {
        Self {
            tools: json!({ "listChanged": false }),
            resources: json!({ "subscribe": false, "listChanged": false }),
            prompts: json!({ "listChanged": false }),
        }
    }
}

/// Result payload of MCP `initialize`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpInitializeResult {
    pub protocol_version: String,
    pub capabilities: McpCapabilities,
    pub server_info: McpServerInfo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
}

/// Single tool descriptor returned by `tools/list`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpToolDefinition {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

/// Content item inside an MCP tool result or prompt message.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum McpContentBlock {
    Text {
        text: String,
    },
    Resource {
        resource: McpResourceContents,
    },
}

impl McpContentBlock {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }
}

/// Result payload of MCP `tools/call`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpCallToolResult {
    pub content: Vec<McpContentBlock>,
    #[serde(default)]
    pub is_error: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_content: Option<Value>,
}

impl McpCallToolResult {
    pub fn success_json(summary_text: impl Into<String>, structured: Value) -> Self {
        Self {
            content: vec![McpContentBlock::text(summary_text)],
            is_error: false,
            structured_content: Some(structured),
        }
    }

    pub fn success_text(text: impl Into<String>) -> Self {
        Self {
            content: vec![McpContentBlock::text(text)],
            is_error: false,
            structured_content: None,
        }
    }

    pub fn error_text(msg: impl Into<String>) -> Self {
        Self {
            content: vec![McpContentBlock::text(msg)],
            is_error: true,
            structured_content: None,
        }
    }
}

/// Static resource advertised by `resources/list`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpResourceDefinition {
    pub uri: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
}

/// Dynamic URI template advertised by `resources/templates/list`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpResourceTemplate {
    pub uri_template: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
}

/// Resource payload returned by `resources/read`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpResourceContents {
    pub uri: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob: Option<String>,
}

/// Argument metadata on an MCP prompt.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpPromptArgument {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub required: bool,
}

/// Prompt descriptor advertised by `prompts/list`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpPromptDefinition {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub arguments: Vec<McpPromptArgument>,
}

/// Message item returned inside `prompts/get`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpPromptMessage {
    pub role: String,
    pub content: McpContentBlock,
}

/// Result payload of MCP `prompts/get`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpGetPromptResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub messages: Vec<McpPromptMessage>,
}

/// Wire framing detected on an incoming stdio message so responses mirror the client's framing!
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpStdioFrameMode {
    /// Standard MCP stdio framing: one UTF-8 JSON-RPC message per `\n`-terminated line.
    LineDelimited,
    /// LSP-compatible `Content-Length: <bytes>\r\n\r\n<payload>` framing.
    ContentLength,
}

/// Reads the next JSON-RPC payload from `reader`, transparently supporting **both**
/// newline-delimited JSON-RPC (`{...}\n`) and `Content-Length: N\r\n\r\n{...}` framing!
pub async fn read_next_stdio_frame<R: AsyncBufRead + Unpin>(
    reader: &mut R,
) -> Result<Option<(Vec<u8>, McpStdioFrameMode)>> {
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            return Ok(None);
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        // Check for `Content-Length:` header framing (case-insensitive)
        if let Some((hdr_name, hdr_val)) = trimmed.split_once(':') {
            if hdr_name.trim().eq_ignore_ascii_case("content-length") {
                let len = hdr_val.trim().parse::<usize>().map_err(|e| {
                    Error::Config(format!("invalid MCP Content-Length header '{trimmed}': {e}"))
                })?;
                // Consume remaining headers up to the blank `\r\n` / `\n` separator line
                loop {
                    let mut hline = String::new();
                    let hn = reader.read_line(&mut hline).await?;
                    if hn == 0 || hline.trim().is_empty() {
                        break;
                    }
                }
                let mut body = vec![0u8; len];
                reader.read_exact(&mut body).await?;
                return Ok(Some((body, McpStdioFrameMode::ContentLength)));
            }
        }

        // Otherwise treat the line itself as a newline-delimited JSON-RPC message
        return Ok(Some((
            trimmed.as_bytes().to_vec(),
            McpStdioFrameMode::LineDelimited,
        )));
    }
}

/// Writes a JSON-RPC response frame to `writer` matching `mode`.
pub async fn write_stdio_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    payload: &[u8],
    mode: McpStdioFrameMode,
) -> Result<()> {
    match mode {
        McpStdioFrameMode::LineDelimited => {
            writer.write_all(payload).await?;
            writer.write_all(b"\n").await?;
        }
        McpStdioFrameMode::ContentLength => {
            let header = format!("Content-Length: {}\r\n\r\n", payload.len());
            writer.write_all(header.as_bytes()).await?;
            writer.write_all(payload).await?;
        }
    }
    writer.flush().await?;
    Ok(())
}
