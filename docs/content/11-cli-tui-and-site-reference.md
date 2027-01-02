# CLI, Terminal TUI & Web Workbench Reference

The **`yggdryl`** package (`node/cli`) provides three integrated operator interfaces backed by `@yggdryl/wasm` and `yggdryl-daemon`:
1. **29-Command Structured CLI** (`yggdryl <command> [--json] [--no-color]`) organized into 5 domain groups.
2. **6-Section Terminal TUI Workbench** (`yggdryl tui`) with keyboard navigation (`1–6`, `r`, `f`, `q`) and non-TTY `--once` snapshot mode.
3. **7-Section Interactive Web Workbench & Docs Portal** (`yggdryl site --open`, `GET /` on `yggdryl serve`, and `yggdryl docs serve --open`).

---

## 1. Global Options & Environment Variables

| Option / Variable | Description |
| :--- | :--- |
| `-v, --version` | Print the `yggdryl` semantic version (`0.1.0`) |
| `--json` | Emit deterministic machine-readable JSON envelopes across every command |
| `--no-color` / `NO_COLOR=1` | Disable ANSI terminal colors and Unicode status glyphs |
| `--daemon-url <url>` / `YGGDRYL_DAEMON_URL` | Target a remote or custom `yggdryl-daemon` HTTP control-plane endpoint |
| `YGGDRYL_HOME` | Override state, model registry, agent memory, and config directory (default `~/.yggdryl`) |
| `YGGDRYL_WASM_PATH` | Override path to `yggdryl_wasm.wasm` |
| `YGGDRYL_DAEMON_BIN` | Override path to the native `yggdryl-daemon` binary |

---

## 2. Interactive Terminal TUI (`yggdryl tui`)

Launch the full-screen ANSI terminal workbench with `yggdryl tui` (or run `yggdryl` with no arguments in an interactive TTY):
- **`[1] Overview & 3-Tier Topology`**: Live Accelerator VRAM, Host DRAM, and NVMe SSD bars + daemon health.
- **`[2] Managed Models & Placement`**: Ranked `>= 10 tok/s` recommendations, residency split, and negotiated context windows.
- **`[3] Engine & MemoryLedger`**: Per-store `Committed` vs `Cache` bars ranked by `seconds_saved_per_byte` (`f` triggers `engine flex`).
- **`[4] UUIDv7 Agents & @A2A Tree`**: Recursive specialist hierarchy and rolling quality priors.
- **`[5] Data I/O, DuckDB SQL & Iceberg v3`**: Supported formats, 6 write modes, and active DRAM pool statistics.
- **`[6] AI Memory, Connections & MCP`**: 34-column Arrow memory counts, connected coding harnesses, and 12 MCP tools.

---

## 3. Interactive Web Workbench (`yggdryl site`) & GitHub Pages Builder (`yggdryl docs`)

```bash
# Start the 7-tab live hybrid Web Workbench (http://127.0.0.1:41118)
yggdryl site --open

# Rebuild the static GitHub Pages documentation & 3.8 MiB WASM playground bundle into ./docs
yggdryl docs build

# Preview the ./docs GitHub Pages site locally (http://127.0.0.1:41119)
yggdryl docs serve --open
```

---

## 4. Complete Auto-Generated CLI Command Reference

> [!NOTE]
> The command tree below is introspected directly from `createProgram()` in `node/cli/src/program.ts` during `yggdryl docs build`, guaranteeing 100% parity with the compiled CLI binary.

<!-- YGGDRYL_LIVE_CLI_REFERENCE -->
