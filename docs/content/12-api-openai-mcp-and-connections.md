# OpenAI `/v1` API, Model Context Protocol (`/mcp`) & Coding Harness Connections

When running `yggdryl serve` (default `http://127.0.0.1:41117`), `yggdryl-daemon` exposes an **OpenAI-compatible `/v1` REST + SSE server**, a **Model Context Protocol (MCP) JSON-RPC 2.0 server** (`/mcp` + `yggdryl mcp serve --stdio`), a **JSON-RPC control plane** (`/rpc`), and the **7-section Web Workbench** (`GET /`) from a single lightweight Rust Tokio binary.

---

## 1. HTTP Endpoints Overview

| Method & Path | Protocol | Description |
| :--- | :--- | :--- |
| `GET /` | HTML5 Workbench | Interactive 7-tab Yggdryl Web Workbench UI |
| `GET /health` | JSON | Liveness, uptime nanoseconds, active models, and `MemoryLedger` summary |
| `GET /v1/models` | OpenAI REST | Lists registered & loaded models plus `agent://<name>` virtual model targets |
| `POST /v1/chat/completions` | OpenAI REST / SSE | Chat completions (`"stream": true` emits `text/event-stream` SSE deltas; supports routing directly to models or `agent:<name>`) |
| `POST /v1/embeddings` | OpenAI REST | Deterministic & local model vector embeddings |
| `POST /mcp` | MCP JSON-RPC 2.0 | Model Context Protocol (`initialize`, `tools/list`, `tools/call`, `resources/list`, `resources/read`) |
| `POST /rpc` | JSON-RPC 2.0 | Full Yggdryl control plane (`models.*`, `engine.*`, `agents.*`, `data.*`, `sql.*`, `iceberg.*`, `memory.*`, `uri.*`) |

### OpenAI `/v1/chat/completions` Example (`curl` & TypeScript OpenAI SDK)

```bash
curl -N http://127.0.0.1:41117/v1/chat/completions \
  -H "Content-Type: application/json" \
  -d '{
    "model": "yggdryl-local-q4",
    "stream": true,
    "messages": [
      {"role": "system", "content": "You are a systems & data lakehouse assistant."},
      {"role": "user", "content": "Write an Iceberg v3 merge-by CLI pipeline."}
    ]
  }'
```

---

## 2. 1-Command Coding Harness Connections (`yggdryl connections`)

Connect your favorite AI coding IDE or terminal agent directly to Yggdryl's local `/v1` and `/mcp` endpoints without hand-editing configuration files:

```bash
# Inspect detected coding harnesses on your machine
yggdryl connections list

# Configure local OpenAI /v1 + MCP /mcp integration in one command
yggdryl connections connect claude-code
yggdryl connections connect cursor
yggdryl connections connect opencode
yggdryl connections connect codex
yggdryl connections connect cline
yggdryl connections connect continue

# Propagate active default model changes across all connected harnesses
yggdryl connections sync
```

### MCP Client Configuration (`yggdryl mcp config`)

For any MCP-capable host (Claude Desktop, Cursor, Windsurf, Zed, Cline), generate ready-to-paste stdio or HTTP MCP JSON configuration:

```bash
yggdryl mcp config --client cursor
```

```json
{
  "mcpServers": {
    "yggdryl": {
      "command": "yggdryl",
      "args": ["mcp", "serve", "--stdio"]
    }
  }
}
```

---

## 3. Built-In MCP Tools Reference (12 Native Tools)

> [!TIP]
> All 12 MCP tools below are introspected live from `@yggdryl/wasm` (`mcp.tools`) during `yggdryl docs build` and can be tested interactively from the CLI via `yggdryl mcp call <tool> --args '{...}'` or in the [Interactive Browser WASM Playground](./playground.html).

<!-- YGGDRYL_LIVE_MCP_TOOLS -->
