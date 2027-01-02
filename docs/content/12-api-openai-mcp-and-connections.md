# OpenAI `/v1` API, Complete Model Context Protocol (`/mcp`) Guide & Coding Harness Connections

When running `yggdryl serve` (default `http://127.0.0.1:41117`) or `yggdryl mcp serve --stdio`, Yggdryl exposes an **OpenAI-compatible `/v1` REST + SSE server**, a **full Model Context Protocol (MCP) JSON-RPC 2.0 server** (12 native lakehouse/SQL/agent/engine tools + URI resources + specialist prompt templates), a **JSON-RPC control plane** (`/api/rpc`), and the **Interactive Web Workbench** (`GET /`) from a single lightweight runtime.

---

## 1. HTTP & Stdio Endpoints Overview

| Method / Transport | Endpoint / Command | Protocol | Description |
| :--- | :--- | :--- | :--- |
| `GET` | `/` | HTML5 Workbench | Interactive Yggdryl Web Workbench UI (with `☁️ AWS Bedrock & SageMaker` model discovery) |
| `GET` | `/health` | JSON | Liveness, uptime nanoseconds, active models/agents, and `MemoryLedger` summary |
| `GET` | `/v1/models` | OpenAI REST | Lists local 3-tier models, live AWS Bedrock/SageMaker models, and `agent://<name>` targets |
| `POST` | `/v1/chat/completions` | OpenAI REST / SSE | Streaming (`"stream": true`) & non-streaming chat routed to local 3-tier models, AWS Bedrock, or `agent:<name>` |
| `POST` | `/v1/embeddings` | OpenAI REST | Deterministic & local model vector embeddings |
| `POST` | `/mcp` | MCP JSON-RPC 2.0 (HTTP) | Stateless/Streamable HTTP MCP endpoint (`initialize`, `tools/list`, `tools/call`, `resources/list`, `resources/read`, `prompts/list`, `prompts/get`) |
| `stdio` | `yggdryl mcp serve --stdio` | MCP JSON-RPC 2.0 (stdio) | Newline-delimited JSON-RPC 2.0 over `stdin`/`stdout` for desktop IDEs & terminal coding agents |
| `POST` | `/api/rpc` (alias `/rpc`) | JSON-RPC 2.0 | Full Yggdryl control plane (`fs.*`, `table.*`, `sql.*`, `iceberg.*`, `aws.*`, `models.*`, `engine.*`, `agents.*`) |

### OpenAI `/v1/chat/completions` Example

```bash
curl -N http://127.0.0.1:41117/v1/chat/completions \
  -H "Content-Type: application/json" \
  -d '{
    "model": "qwen3-30b-a3b-q4",
    "stream": true,
    "messages": [
      {"role": "system", "content": "You are a systems & Apache Iceberg v3 architect."},
      {"role": "user", "content": "Write a URI-native MERGE INTO query joining Arrow IPC and .jsonl.zst."}
    ]
  }'
```

---

## 2. End-to-End Yggdryl Model Context Protocol (MCP) Guide

### Step 1: Choose Stdio vs HTTP `POST /mcp` Transport

Yggdryl supports both official MCP transports out of the box:

1. **Zero-Daemon Stdio Transport (`yggdryl mcp serve --stdio`)**:
   - Spawned automatically on demand by your IDE or coding agent (Claude Desktop, Cursor, Cline, Windsurf, Zed).
   - Zero background port configuration required; communicates strictly via newline-delimited JSON-RPC 2.0 on `stdin`/`stdout`.
2. **Shared Background Daemon HTTP Transport (`POST http://127.0.0.1:41117/mcp`)**:
   - Ideal when multiple harnesses (Claude Code, OpenCode, Codex CLI, Cursor, Continue) share one warm 3-tier `MemoryLedger`, active loaded LLM weights, and persistent `dram://` tables!

```bash
# Option A: Start persistent background daemon serving both /v1 and POST /mcp
yggdryl serve --background

# Option B: Run standalone stdio MCP server (invoked automatically by MCP hosts)
yggdryl mcp serve --stdio

# Option C: Start dedicated HTTP MCP server on a custom address
yggdryl mcp serve --addr 127.0.0.1:41117
```

---

### Step 2: 1-Command Coding Harness Wiring (`yggdryl connections add`)

Non-destructively register Yggdryl's OpenAI `/v1` model provider **and** `/mcp` tool server into any major coding harness in a single command (preserving all existing third-party providers and MCP servers):

```bash
# Inspect detected coding harnesses & config file paths on your machine
yggdryl connections list

# 1-command non-destructive setup (`add` or `connect` alias):
yggdryl connections add claude-code --set-model qwen3-30b-a3b-q4
yggdryl connections add cursor      --set-model qwen3-30b-a3b-q4
yggdryl connections add codex       --set-model qwen3-30b-a3b-q4
yggdryl connections add opencode    --set-model qwen3-30b-a3b-q4
yggdryl connections add cline       --set-model qwen3-30b-a3b-q4
yggdryl connections add continue    --set-model qwen3-30b-a3b-q4

# Propagate active model or port updates across all connected harnesses
yggdryl connections sync

# Cleanly remove Yggdryl entries without touching other MCP servers
yggdryl connections remove cursor
```

| Harness ID | Target Config File Managed by `yggdryl connections add` | Configured Surfaces |
| :--- | :--- | :--- |
| `claude-code` | `~/.claude.json` | `mcpServers.yggdryl` (`http://127.0.0.1:41117/mcp` + stdio fallback) |
| `cursor` | `~/.cursor/mcp.json` | `mcpServers.yggdryl` |
| `codex` | `~/.codex/config.json` | `model_providers.yggdryl` (`/v1`) + `mcp_servers.yggdryl` (`/mcp`) |
| `opencode` | `~/.config/opencode/opencode.json` | `provider.yggdryl` (`/v1`) + `mcp.yggdryl` (`/mcp`) |
| `cline` | `~/.cline/mcp_settings.json` | `mcpServers.yggdryl` |
| `continue` | `~/.continue/config.json` | `models[]` (`yggdrylManaged: true`) + `mcpServers.yggdryl` |
| `mcp-json` | `~/.yggdryl/mcp.json` | Portable stdio + HTTP `mcpServers` bundle |

---

### Step 3: Manual `mcpServers` JSON Configuration

Generate a ready-to-paste snippet via `yggdryl mcp config --client cursor`, or add either block below to your MCP host configuration (`claude_desktop_config.json`, `.cursor/mcp.json`, `.mcp.json`):

```json
{
  "mcpServers": {
    "yggdryl-stdio": {
      "command": "yggdryl",
      "args": ["mcp", "serve", "--stdio"],
      "env": {
        "AWS_PROFILE": "default"
      }
    },
    "yggdryl-http": {
      "url": "http://127.0.0.1:41117/mcp"
    }
  }
}
```

---

## 3. Built-In MCP Tools, Resources & Prompts Reference

### 12 Native MCP Tools (`tools/list` & `tools/call`)

> [!TIP]
> All 12 MCP tools below are introspected from `@yggdryl/site/universal` (`BUILTIN_MCP_TOOLS`) and `yggdryl mcp tools`, and can be tested directly from your terminal with `yggdryl mcp call <tool> --args '{...}'`.

<!-- YGGDRYL_LIVE_MCP_TOOLS -->

### MCP Discoverable URI Resources (`resources/list` & `resources/read`)

Inspect live resources via `yggdryl mcp resources`:

| Resource URI Pattern | MIME Type | Contents |
| :--- | :--- | :--- |
| `yggdryl://system/topology` | `application/json` | Live 3-tier `DeviceTopology` (VRAM, Host DRAM, NVMe SSD), compute budget, and `MemoryLedger` snapshot |
| `yggdryl://models/catalog` | `application/json` | Ranked local 3-tier models + live discovered AWS Bedrock & SageMaker endpoints |
| `yggdryl://memory/recent` | `application/json` | Recent records from the 34-column Apache Arrow + Iceberg v3 `ArrowMemoryStore` |
| `yggdryl://agents/tree` | `application/json` | Active RFC 9562 UUIDv7 `@A2A` specialist agent hierarchy and quality priors |

### MCP Specialist Prompt Templates (`prompts/list` & `prompts/get`)

Inspect prompt templates via `yggdryl mcp prompts`:
- **`lakehouse_sql_architect`**: Guided URI-native DuckDB 2.0 `MERGE INTO` / Apache Iceberg v3 pipeline builder with schema & zone-map context injection.
- **`tiered_placement_advisor`**: Hardware-aware quantization, context-window, and speculative-decoding tuning advisor backed by `TieredPlacementPlanner`.
- **`a2a_specialist_delegate`**: Structured task decomposition prompt for recursive UUIDv7 `@A2A` sub-agent routing.

---

## 4. Example MCP JSON-RPC 2.0 Tool Call Payloads

### Example A: URI-Native `MERGE INTO` via `yggdryl_sql` (`POST /mcp`)

```bash
curl -s http://127.0.0.1:41117/mcp \
  -H "Content-Type: application/json" \
  -d '{
    "jsonrpc": "2.0",
    "id": 101,
    "method": "tools/call",
    "params": {
      "name": "yggdryl_sql",
      "arguments": {
        "query": "MERGE INTO '\''./mart_revenue.parquet'\'' AS m USING (SELECT u.id, u.region, SUM(e.amount) AS revenue FROM '\''./dim_users.arrow'\'' u LEFT JOIN '\''./fact_events.jsonl.zst'\'' e ON u.id = e.user_id GROUP BY 1, 2) AS s ON m.id = s.id WHEN MATCHED THEN UPDATE SET * WHEN NOT MATCHED THEN INSERT *"
      }
    }
  }'
```

### Example B: Partial-Column `merge_by` Upsert into Excel / Parquet via `yggdryl_data_write`

```json
{
  "jsonrpc": "2.0",
  "id": 102,
  "method": "tools/call",
  "params": {
    "name": "yggdryl_data_write",
    "arguments": {
      "uri": "./metrics.parquet",
      "mode": "merge_by",
      "by": ["tenant", "id"],
      "order_by": ["ts_ns"],
      "keep": "last",
      "rows": [
        { "tenant": "acme", "id": 1, "ts_ns": 1767225600000000000, "score": 99 }
      ]
    }
  }
}
```

### Example C: Apache Iceberg v3 Roaring `DeletionVector` via `yggdryl_iceberg`

```bash
yggdryl mcp call yggdryl_iceberg \
  --args '{"uri":"s3://yggdryl-lake/orders_v3","action":"delete_where","where":"status = '\''cancelled'\''"}'
```
