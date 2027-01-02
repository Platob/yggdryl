//! Model Context Protocol (MCP) Server for Yggdryl (`BaseMcpServer`, `YggdrylMcpServer`),
//! exposing DuckDB 2.0 SQL, Universal Arrow `Table` / `URI` / `MediaType` I/O, Compression & `.zip#entry`,
//! Apache Iceberg v3, 34-column Arrow AI `ArrowMemoryStore`, UUIDv7 `Agent`s, and Hardware Telemetry
//! over **stdio** (newline-delimited & `Content-Length:` framing), **HTTP JSON-RPC + SSE**, and in-process calls.

pub mod protocol;
#[cfg(not(target_arch = "wasm32"))]
pub mod server;

pub use protocol::{
    JSONRPC_INTERNAL_ERROR, JSONRPC_INVALID_PARAMS, JSONRPC_INVALID_REQUEST,
    JSONRPC_METHOD_NOT_FOUND, JSONRPC_PARSE_ERROR, JSONRPC_VERSION, JsonRpcError, JsonRpcId,
    JsonRpcRequest, JsonRpcResponse, MCP_DEFAULT_PROTOCOL_VERSION,
    MCP_STREAMABLE_PROTOCOL_VERSION, McpCallToolResult, McpCapabilities, McpContentBlock,
    McpGetPromptResult, McpInitializeResult, McpPromptArgument, McpPromptDefinition,
    McpPromptMessage, McpResourceContents, McpResourceDefinition, McpResourceTemplate,
    McpServerInfo, McpStdioFrameMode, McpToolDefinition, read_next_stdio_frame, write_stdio_frame,
};
#[cfg(not(target_arch = "wasm32"))]
pub use server::{BaseMcpServer, McpHttpServerHandle, McpServerConfig, YggdrylMcpServer};
