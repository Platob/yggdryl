# `yggdryl` (`@yggdryl/wasm` + Node.js CLI & Workbench)

Full Node.js CLI and 6-section interactive terminal workbench built on top of [`@yggdryl/wasm`](../wasm) (in-process Rust WebAssembly compiled directly from `rust/core`) and `yggdryl-daemon` (native HTTP/1.1 + SSE + OpenAI `/v1` + MCP + DuckDB/Candle/Iceberg service):

- **3-Tier Adaptive Inference & Models**: `status`, `serve`, `hardware`, `devices`, `memory`, `models`, `pull`, `engine`, `finetune`, `benchmark`
- **Managed UUIDv7 Agents & Chat**: `agents`, `ask`, `chat`, `tui`, `connections`
- **Universal Data I/O, DuckDB 2.0 SQL & Apache Iceberg v3**: `data` (`read`, `write`, `convert`, `schema`, `stats`, `ls`, `glob`, `compress`, `decompress`, `zip` across all 9 formats & 6 write modes + `--by` selector), `sql`, `iceberg`, `uri`, `ai-memory`, `dram`
- **Cloud, MCP & Platform Ops**: `aws`, `hf`, `mcp`, `config`, `doctor`, `docs`, `completion`
