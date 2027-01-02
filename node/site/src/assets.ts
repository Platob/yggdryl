export const SITE_FAVICON_SVG = `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64" fill="none">
  <rect width="64" height="64" rx="14" fill="#0b1020"/>
  <path d="M32 10L50 21V43L32 54L14 43V21L32 10Z" stroke="#38bdf8" stroke-width="3.5" fill="#111a33"/>
  <path d="M32 18V34M32 34L20 24M32 34L44 24M24 44H40" stroke="#34d399" stroke-width="3.5" stroke-linecap="round" stroke-linejoin="round"/>
</svg>`;

export const SITE_STYLES_CSS = `:root {
  --bg: #090d16;
  --bg-elev: #101726;
  --bg-card: #131c2e;
  --bg-input: #0c1220;
  --border: #22304d;
  --border-hi: #38bdf8;
  --text: #e5eefb;
  --muted: #8ea2c6;
  --cyan: #38bdf8;
  --emerald: #34d399;
  --amber: #fbbf24;
  --rose: #fb7185;
  --violet: #a78bfa;
  --mono: "JetBrains Mono", "Cascadia Code", "Fira Code", Consolas, monospace;
  --sans: Inter, -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
}
* { box-sizing: border-box; }
html, body {
  margin: 0;
  padding: 0;
  background: var(--bg);
  color: var(--text);
  font-family: var(--sans);
  font-size: 14px;
  line-height: 1.5;
}
.topbar {
  position: sticky;
  top: 0;
  z-index: 40;
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  padding: 12px 22px;
  background: rgba(9, 13, 22, 0.92);
  backdrop-filter: blur(10px);
  border-bottom: 1px solid var(--border);
}
.brand {
  display: flex;
  align-items: center;
  gap: 10px;
  font-weight: 700;
  font-size: 16px;
  letter-spacing: 0.02em;
}
.brand img { width: 28px; height: 28px; }
.brand-sub {
  font-weight: 400;
  font-size: 12px;
  color: var(--muted);
  margin-left: 4px;
}
.status-strip {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 8px;
}
.pill {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  padding: 4px 10px;
  border-radius: 999px;
  font-size: 12px;
  font-family: var(--mono);
  background: var(--bg-card);
  border: 1px solid var(--border);
  color: var(--text);
}
.dot {
  width: 8px;
  height: 8px;
  border-radius: 50%;
  background: var(--emerald);
}
.dot.warn { background: var(--amber); }
.navtabs {
  display: flex;
  flex-wrap: wrap;
  gap: 6px;
  padding: 10px 22px;
  background: var(--bg-elev);
  border-bottom: 1px solid var(--border);
}
.tab-btn {
  appearance: none;
  border: 1px solid transparent;
  background: transparent;
  color: var(--muted);
  padding: 7px 13px;
  border-radius: 8px;
  font-size: 13px;
  font-weight: 600;
  cursor: pointer;
  transition: all 0.14s ease;
}
.tab-btn:hover { color: var(--text); background: rgba(56, 189, 248, 0.08); }
.tab-btn.active {
  color: var(--cyan);
  background: rgba(56, 189, 248, 0.13);
  border-color: rgba(56, 189, 248, 0.38);
}
.container {
  max-width: 1420px;
  margin: 0 auto;
  padding: 20px 22px 48px;
}
.panel { display: none; }
.panel.active { display: block; }
.grid-2 {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(380px, 1fr));
  gap: 16px;
  margin-bottom: 16px;
}
.grid-3 {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(270px, 1fr));
  gap: 14px;
  margin-bottom: 16px;
}
.card {
  background: var(--bg-card);
  border: 1px solid var(--border);
  border-radius: 12px;
  padding: 16px;
  margin-bottom: 16px;
}
.card h3 {
  margin: 0 0 12px;
  font-size: 14px;
  font-weight: 700;
  color: var(--cyan);
  display: flex;
  align-items: center;
  justify-content: space-between;
}
.kv-list { display: grid; gap: 6px; }
.kv-row {
  display: flex;
  justify-content: space-between;
  gap: 12px;
  padding: 4px 0;
  border-bottom: 1px dashed rgba(34, 48, 77, 0.55);
  font-size: 13px;
}
.kv-row span:first-child { color: var(--muted); }
.kv-row span:last-child { font-family: var(--mono); text-align: right; word-break: break-all; }
.meter {
  width: 100%;
  height: 9px;
  background: var(--bg-input);
  border-radius: 999px;
  overflow: hidden;
  border: 1px solid var(--border);
  margin: 8px 0 4px;
}
.meter-fill {
  height: 100%;
  background: linear-gradient(90deg, var(--cyan), var(--emerald));
  transition: width 0.25s ease;
}
.form-row {
  display: flex;
  flex-wrap: wrap;
  gap: 10px;
  margin-bottom: 10px;
  align-items: flex-end;
}
.field {
  display: flex;
  flex-direction: column;
  gap: 4px;
  flex: 1 1 150px;
}
.field label {
  font-size: 11px;
  text-transform: uppercase;
  letter-spacing: 0.05em;
  color: var(--muted);
}
input, select, textarea {
  background: var(--bg-input);
  color: var(--text);
  border: 1px solid var(--border);
  border-radius: 8px;
  padding: 8px 10px;
  font-family: var(--mono);
  font-size: 12.5px;
  outline: none;
}
input:focus, select:focus, textarea:focus { border-color: var(--border-hi); }
textarea { min-height: 92px; resize: vertical; width: 100%; }
.btn {
  appearance: none;
  border: 1px solid rgba(56, 189, 248, 0.45);
  background: rgba(56, 189, 248, 0.15);
  color: var(--cyan);
  font-weight: 600;
  font-size: 12.5px;
  padding: 8px 14px;
  border-radius: 8px;
  cursor: pointer;
  transition: all 0.14s ease;
}
.btn:hover { background: rgba(56, 189, 248, 0.26); }
.btn.emerald {
  border-color: rgba(52, 211, 153, 0.45);
  background: rgba(52, 211, 153, 0.14);
  color: var(--emerald);
}
.btn.emerald:hover { background: rgba(52, 211, 153, 0.24); }
.btn.ghost {
  border-color: var(--border);
  background: var(--bg-input);
  color: var(--muted);
}
.btn.ghost:hover { color: var(--text); border-color: var(--muted); }
.table-wrap {
  width: 100%;
  overflow-x: auto;
  border-radius: 8px;
  border: 1px solid var(--border);
}
table {
  width: 100%;
  border-collapse: collapse;
  font-size: 12.5px;
  font-family: var(--mono);
}
th, td {
  text-align: left;
  padding: 8px 10px;
  border-bottom: 1px solid rgba(34, 48, 77, 0.65);
  white-space: nowrap;
}
th {
  background: rgba(16, 23, 38, 0.9);
  color: var(--muted);
  font-size: 11px;
  text-transform: uppercase;
  letter-spacing: 0.05em;
}
tr:hover td { background: rgba(56, 189, 248, 0.04); }
pre.codebox {
  background: var(--bg-input);
  border: 1px solid var(--border);
  border-radius: 8px;
  padding: 12px;
  font-family: var(--mono);
  font-size: 12px;
  overflow-x: auto;
  max-height: 360px;
  margin: 8px 0 0;
  white-space: pre-wrap;
  word-break: break-word;
}
.chat-log {
  background: var(--bg-input);
  border: 1px solid var(--border);
  border-radius: 10px;
  padding: 12px;
  height: 290px;
  overflow-y: auto;
  display: flex;
  flex-direction: column;
  gap: 10px;
  margin-bottom: 10px;
}
.msg {
  padding: 9px 12px;
  border-radius: 9px;
  max-width: 88%;
  white-space: pre-wrap;
  font-size: 13px;
}
.msg.user {
  align-self: flex-end;
  background: rgba(56, 189, 248, 0.16);
  border: 1px solid rgba(56, 189, 248, 0.35);
}
.msg.assistant {
  align-self: flex-start;
  background: rgba(52, 211, 153, 0.11);
  border: 1px solid rgba(52, 211, 153, 0.3);
  font-family: var(--mono);
  font-size: 12.5px;
}
.toast {
  position: fixed;
  right: 20px;
  bottom: 20px;
  z-index: 90;
  padding: 10px 15px;
  border-radius: 9px;
  background: var(--bg-card);
  border: 1px solid var(--cyan);
  font-family: var(--mono);
  font-size: 12px;
  box-shadow: 0 8px 28px rgba(0,0,0,0.45);
  display: none;
}
.badge {
  display: inline-block;
  padding: 2px 7px;
  border-radius: 5px;
  font-size: 11px;
  background: rgba(56, 189, 248, 0.14);
  color: var(--cyan);
}
.badge.ok { background: rgba(52, 211, 153, 0.15); color: var(--emerald); }
.badge.warn { background: rgba(251, 191, 36, 0.16); color: var(--amber); }
`;

export const SITE_INDEX_HTML = `<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="UTF-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1.0" />
  <title>Yggdryl Workbench — 3-Tier Inference, UUIDv7 Agents & Universal Data Engine</title>
  <link rel="icon" type="image/svg+xml" href="/favicon.svg" />
  <link rel="stylesheet" href="/styles.css" />
</head>
<body>
  <header class="topbar">
    <div class="brand">
      <img src="/favicon.svg" alt="Yggdryl" />
      <span>YGGDRYL</span>
      <span class="brand-sub">Rust Core + WebAssembly (@yggdryl/wasm) + 3-Tier AI & Data Workbench</span>
    </div>
    <div class="status-strip">
      <span class="pill"><span id="wasm-dot" class="dot"></span><span id="wasm-pill">WASM: checking...</span></span>
      <span class="pill"><span id="daemon-dot" class="dot"></span><span id="daemon-pill">Runtime: checking...</span></span>
      <button class="btn ghost" id="refresh-all-btn">Refresh Telemetry</button>
    </div>
  </header>

  <nav class="navtabs" id="navtabs">
    <button class="tab-btn active" data-tab="overview">1. Overview & Topology</button>
    <button class="tab-btn" data-tab="models">2. Models & 3-Tier Placement</button>
    <button class="tab-btn" data-tab="engine">3. Engine & MemoryLedger</button>
    <button class="tab-btn" data-tab="agents">4. UUIDv7 Agents & Chat</button>
    <button class="tab-btn" data-tab="data">5. Universal Data I/O Lab</button>
    <button class="tab-btn" data-tab="sql_iceberg">6. DuckDB SQL & Iceberg v3</button>
    <button class="tab-btn" data-tab="platform">7. AI Memory, URI, MCP & Docs</button>
  </nav>

  <main class="container">
    <!-- 1. OVERVIEW & TOPOLOGY -->
    <section class="panel active" id="tab-overview">
      <div class="grid-3" id="tier-stores-grid"></div>
      <div class="grid-2">
        <div class="card">
          <h3>Service & Active Runtime</h3>
          <div class="kv-list" id="overview-service-kv"></div>
        </div>
        <div class="card">
          <h3>Inference RAM & VRAM MemoryLimits</h3>
          <div class="form-row">
            <div class="field"><label>Host DRAM Max (e.g. 16G / auto)</label><input id="lim-ram-max" placeholder="16G" /></div>
            <div class="field"><label>Host DRAM Reserve</label><input id="lim-ram-res" placeholder="2G" /></div>
          </div>
          <div class="form-row">
            <div class="field"><label>Device VRAM Max</label><input id="lim-vram-max" placeholder="auto" /></div>
            <div class="field"><label>Device VRAM Reserve</label><input id="lim-vram-res" placeholder="auto" /></div>
          </div>
          <div class="form-row">
            <button class="btn emerald" id="btn-apply-limits">Apply MemoryLimits</button>
            <button class="btn ghost" id="btn-reset-limits">Reset Auto Defaults</button>
          </div>
          <div class="kv-list" id="limits-kv"></div>
        </div>
      </div>
      <div class="grid-2">
        <div class="card">
          <h3>Inter-Tier DMA / Unified Transfer Links</h3>
          <div class="table-wrap" id="links-table-wrap"></div>
        </div>
        <div class="card">
          <h3>System Doctor Diagnostics <button class="btn ghost" id="btn-run-doctor">Run Doctor</button></h3>
          <div class="table-wrap" id="doctor-table-wrap"></div>
        </div>
      </div>
    </section>

    <!-- 2. MODELS & 3-TIER PLACEMENT -->
    <section class="panel" id="tab-models">
      <div class="card">
        <h3>Hardware-Ranked Model Recommendations (&gt;= 10 tok/s Usable Tier)
          <button class="btn ghost" id="btn-refresh-recs">Re-Rank</button>
        </h3>
        <div class="table-wrap" id="recs-table-wrap"></div>
      </div>
      <div class="grid-2">
        <div class="card">
          <h3>Search & Filter Model Catalog</h3>
          <div class="form-row">
            <div class="field"><label>Search Query / Family</label><input id="model-search-q" placeholder="qwen3, deepseek, llama..." /></div>
            <div class="field"><label>Sort By</label>
              <select id="model-search-sort">
                <option value="intelligence">Intelligence (ECI)</option>
                <option value="speed">Decode Speed (tok/s)</option>
                <option value="size">Weight Size</option>
              </select>
            </div>
            <button class="btn" id="btn-search-models">Search</button>
          </div>
          <div class="table-wrap" id="models-search-wrap"></div>
        </div>
        <div class="card">
          <h3>3-Tier Model Placement & Residency Inspector</h3>
          <div class="form-row">
            <div class="field"><label>Model ID or HF Repo</label><input id="inspect-model-id" value="qwen3-30b-a3b-q4" /></div>
            <button class="btn emerald" id="btn-inspect-model">Inspect Plan</button>
          </div>
          <div class="kv-list" id="model-plan-kv"></div>
        </div>
      </div>
    </section>

    <!-- 3. ENGINE & MEMORYLEDGER -->
    <section class="panel" id="tab-engine">
      <div class="grid-2">
        <div class="card">
          <h3>Single-Authority 3-Tier MemoryLedger
            <button class="btn ghost" id="btn-flex-idle">Flex Idle Cache</button>
          </h3>
          <div id="ledger-bars-wrap"></div>
          <pre class="codebox" id="ledger-raw-box"></pre>
        </div>
        <div class="card">
          <h3>7-Step Transactional Capacity Admission Simulator</h3>
          <div class="form-row">
            <div class="field"><label>Model ID</label><input id="admit-model-id" value="qwen3-30b-a3b-q4" /></div>
            <div class="field"><label>Requested Context Tokens</label><input id="admit-ctx" type="number" value="32768" /></div>
            <button class="btn emerald" id="btn-admit-sim">Simulate Admission</button>
          </div>
          <div class="form-row">
            <div class="field"><label>Scheduler Optimization Goal</label>
              <select id="engine-goal-sel">
                <option value="balanced">Balanced</option>
                <option value="speed">Max Speed</option>
                <option value="memory">Min Memory</option>
                <option value="quality">Max Quality</option>
              </select>
            </div>
            <button class="btn" id="btn-set-goal">Update Goal</button>
          </div>
          <pre class="codebox" id="admit-result-box">Click "Simulate Admission" to run 7-step KV & tier negotiation.</pre>
        </div>
      </div>
    </section>

    <!-- 4. AGENTS & STREAMING CHAT -->
    <section class="panel" id="tab-agents">
      <div class="grid-2">
        <div class="card">
          <h3>Live Streaming Agent & LLM Chat (SSE)</h3>
          <div class="form-row">
            <div class="field"><label>Target Agent (optional)</label><input id="chat-agent-input" placeholder="active root agent" /></div>
            <div class="field"><label>Model Override (optional)</label><input id="chat-model-input" placeholder="smollm2-135m-q4" /></div>
            <div class="field"><label>Max Tokens</label><input id="chat-max-tok" type="number" value="128" /></div>
          </div>
          <div class="chat-log" id="chat-log"></div>
          <div class="form-row">
            <div class="field"><input id="chat-prompt-input" placeholder="Ask Yggdryl agent or test tool calls (e.g. What is 42 * 19?)..." /></div>
            <button class="btn emerald" id="btn-send-chat">Send</button>
          </div>
        </div>
        <div class="card">
          <h3>Managed UUIDv7 Agents & Recursive @A2A Hierarchy
            <button class="btn ghost" id="btn-refresh-agents">Refresh</button>
          </h3>
          <div class="form-row">
            <div class="field"><label>New Agent Name</label><input id="new-agent-name" placeholder="data-specialist" /></div>
            <div class="field"><label>System Prompt</label><input id="new-agent-sys" placeholder="Expert Arrow & Iceberg v3 architect" /></div>
            <button class="btn" id="btn-create-agent">Create Agent</button>
          </div>
          <div class="table-wrap" id="agents-table-wrap"></div>
          <h3 style="margin-top:14px;">Recursive @A2A Specialist Tree & Prompt Router</h3>
          <div class="form-row">
            <div class="field"><input id="route-prompt-input" value="Optimize Parquet merge-by query and Iceberg v3 partitions" /></div>
            <button class="btn" id="btn-route-prompt">Route Prompt</button>
          </div>
          <pre class="codebox" id="agents-tree-box"></pre>
        </div>
      </div>
    </section>

    <!-- 5. UNIVERSAL DATA I/O LAB -->
    <section class="panel" id="tab-data">
      <div class="card">
        <h3>Universal 9-Format Table I/O Lab — All 6 WriteModes + BySelector</h3>
        <div class="form-row">
          <div class="field" style="flex:2 1 280px;"><label>Dataset URI (mem:// or file:///...)</label>
            <input id="data-uri" value="mem://site_lab/events.parquet" />
          </div>
          <div class="field"><label>Format</label>
            <select id="data-format">
              <option value="">Auto-detect</option>
              <option value="parquet">Parquet</option>
              <option value="arrow">Arrow IPC</option>
              <option value="iceberg">Apache Iceberg v3</option>
              <option value="dram">DRAM Pool</option>
              <option value="jsonl">JSON Lines</option>
              <option value="json">JSON Array</option>
              <option value="csv">CSV</option>
              <option value="tsv">TSV</option>
              <option value="avro">Apache Avro</option>
            </select>
          </div>
          <div class="field"><label>WriteMode</label>
            <select id="data-mode">
              <option value="overwrite">overwrite</option>
              <option value="append">append</option>
              <option value="append-by">append-by (idempotent new keys)</option>
              <option value="merge-by">merge-by (keyed upsert)</option>
              <option value="overwrite-range">overwrite-range (window replace)</option>
              <option value="error-if-exists">error-if-exists</option>
            </select>
          </div>
        </div>
        <div class="form-row">
          <div class="field"><label>--by Selector (col, composite, or SQL predicate)</label><input id="data-by" value="id" /></div>
          <div class="field"><label>--order-by Column</label><input id="data-order-by" value="v" /></div>
          <div class="field"><label>--keep Strategy</label>
            <select id="data-keep">
              <option value="last">last (latest wins)</option>
              <option value="first">first (earliest wins)</option>
            </select>
          </div>
          <div class="field"><label>Read WHERE Filter</label><input id="data-where" placeholder="v >= 10" /></div>
          <div class="field"><label>Dedup on Read</label>
            <select id="data-dedup">
              <option value="false">Off</option>
              <option value="true">Deduplicate by --by</option>
            </select>
          </div>
        </div>
        <div class="field" style="margin-bottom:10px;">
          <label>Input JSON Rows
            <button class="btn ghost" style="padding:2px 8px;margin-left:8px;" id="preset-seed">Seed Preset</button>
            <button class="btn ghost" style="padding:2px 8px;" id="preset-upsert">MergeBy Upsert Preset</button>
            <button class="btn ghost" style="padding:2px 8px;" id="preset-range">OverwriteRange Preset</button>
          </label>
          <textarea id="data-rows-input">[
  {"id": 1, "region": "EU", "v": 10, "note": "initial-eu"},
  {"id": 2, "region": "US", "v": 20, "note": "initial-us"},
  {"id": 3, "region": "APAC", "v": 30, "note": "initial-apac"}
]</textarea>
        </div>
        <div class="form-row">
          <button class="btn emerald" id="btn-data-write">Write Rows</button>
          <button class="btn" id="btn-data-read">Read Table</button>
          <button class="btn ghost" id="btn-data-schema">Inspect Arrow Schema</button>
          <button class="btn ghost" id="btn-data-stats">Table Stats</button>
        </div>
        <div class="grid-2" style="margin-top:12px;">
          <div>
            <label style="font-size:11px;color:var(--muted);text-transform:uppercase;">Live Dataset Rows</label>
            <div class="table-wrap" id="data-rows-table-wrap"></div>
          </div>
          <div>
            <label style="font-size:11px;color:var(--muted);text-transform:uppercase;">Operation Report / Schema / Stats</label>
            <pre class="codebox" id="data-report-box">Ready.</pre>
          </div>
        </div>
      </div>
    </section>

    <!-- 6. DUCKDB SQL & ICEBERG V3 -->
    <section class="panel" id="tab-sql_iceberg">
      <div class="grid-2">
        <div class="card">
          <h3>Vectorized SQL & DuckDB 2.0 Query Workbench</h3>
          <div class="field" style="margin-bottom:8px;">
            <label>SQL Query</label>
            <textarea id="sql-query-input">SELECT region, COUNT(*) AS cnt, SUM(v) AS total_v FROM events GROUP BY region ORDER BY region</textarea>
          </div>
          <div class="form-row">
            <div class="field"><label>Table URI Bindings (alias=uri, comma-separated)</label>
              <input id="sql-bindings-input" value="events=mem://site_lab/events.parquet" />
            </div>
            <button class="btn emerald" id="btn-run-sql">Execute SQL</button>
          </div>
          <div class="table-wrap" id="sql-table-wrap"></div>
          <pre class="codebox" id="sql-meta-box"></pre>
        </div>

        <div class="card">
          <h3>Apache Iceberg Format Version 3 Explorer</h3>
          <div class="form-row">
            <div class="field" style="flex:2 1 220px;"><label>Iceberg v3 Table URI</label>
              <input id="ice-uri-input" value="mem://site_lab/iceberg_warehouse" />
            </div>
            <button class="btn emerald" id="btn-ice-seed">Seed v3 Table</button>
          </div>
          <div class="form-row">
            <button class="btn" id="btn-ice-stats">Stats</button>
            <button class="btn" id="btn-ice-schema">Schema</button>
            <button class="btn" id="btn-ice-branches">Branches & Tags</button>
            <button class="btn" id="btn-ice-snapshots">Snapshots</button>
            <button class="btn ghost" id="btn-ice-explain">Explain Pruning</button>
          </div>
          <div class="form-row">
            <div class="field"><label>New Branch Name</label><input id="ice-branch-name" value="feature-experiment" /></div>
            <button class="btn" id="btn-ice-create-branch">Create Branch</button>
            <button class="btn ghost" id="btn-ice-query">Query Rows</button>
          </div>
          <pre class="codebox" id="ice-output-box">Click "Seed v3 Table" or inspect any existing Iceberg v3 URI.</pre>
        </div>
      </div>
    </section>

    <!-- 7. AI MEMORY, URI, MCP & DOCS -->
    <section class="panel" id="tab-platform">
      <div class="grid-2">
        <div class="card">
          <h3>Columnar Arrow / Iceberg v3 AI Memory</h3>
          <div class="form-row">
            <div class="field" style="flex:2 1 220px;"><label>Memory Fact / Architectural Note</label>
              <input id="mem-content-input" value="TieredPlacementPlanner streams inactive MoE experts from NVMe SSD with zero OOM." />
            </div>
            <div class="field"><label>Category</label>
              <select id="mem-cat-input">
                <option value="coding">coding</option>
                <option value="reasoning">reasoning</option>
                <option value="system_ops">system_ops</option>
                <option value="knowledge">knowledge</option>
              </select>
            </div>
            <button class="btn emerald" id="btn-mem-remember">Remember</button>
          </div>
          <div class="form-row">
            <div class="field"><label>Semantic Recall Query</label><input id="mem-recall-input" value="MoE experts NVMe" /></div>
            <button class="btn" id="btn-mem-recall">Recall</button>
            <button class="btn ghost" id="btn-dram-status">DRAM Pool Status</button>
          </div>
          <pre class="codebox" id="mem-output-box"></pre>
        </div>

        <div class="card">
          <h3>Universal URI / URL / URN / AWS ARN & MediaType Inspector</h3>
          <div class="form-row">
            <div class="field"><label>Identifier (URI, S3, ARN, .zip#entry, .gz, Iceberg)</label>
              <input id="uri-inspect-input" value="arn:aws:s3:::yggdryl-lake/warehouse/events.jsonl.gz" />
            </div>
            <button class="btn emerald" id="btn-uri-inspect">Inspect URI</button>
          </div>
          <pre class="codebox" id="uri-output-box"></pre>
        </div>
      </div>

      <div class="grid-2">
        <div class="card">
          <h3>Model Context Protocol (MCP) Live Tools Explorer
            <button class="btn ghost" id="btn-mcp-list">List MCP Tools</button>
          </h3>
          <div class="form-row">
            <div class="field"><label>MCP Tool Name</label><input id="mcp-tool-name" value="yggdryl_models" /></div>
            <div class="field"><label>Arguments JSON</label><input id="mcp-tool-args" value='{"action":"recommend","limit":3}' /></div>
            <button class="btn emerald" id="btn-mcp-call">Call Tool</button>
          </div>
          <pre class="codebox" id="mcp-output-box"></pre>
        </div>

        <div class="card">
          <h3>Quick CLI, OpenAI (/v1) & MCP (/mcp) Reference</h3>
          <pre class="codebox"># 1. CLI & Interactive TUI (from repo root)
node ./node/cli/dist/index.js status
node ./node/cli/dist/index.js hardware
node ./node/cli/dist/index.js models recommend
node ./node/cli/dist/index.js data write ./events.parquet --mode overwrite --input '[{"id":1,"v":10}]'
node ./node/cli/dist/index.js data write ./events.parquet --mode merge-by --by id --input '[{"id":1,"v":99},{"id":2,"v":20}]'
node ./node/cli/dist/index.js tui

# 2. Web Workbench Site & Background HTTP/OpenAI/MCP Server
node ./node/cli/dist/index.js site
node ./node/cli/dist/index.js serve --background

# 3. OpenAI-Compatible API & MCP HTTP Endpoint
curl http://127.0.0.1:41117/v1/models
curl -X POST http://127.0.0.1:41117/mcp -H "Content-Type: application/json" \\
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}'</pre>
        </div>
      </div>
    </section>
  </main>

  <div class="toast" id="toast"></div>
  <script type="module" src="/app.js"></script>
</body>
</html>`;

export const SITE_APP_JS = `const $ = (id) => document.getElementById(id);

function showToast(msg, isErr = false) {
  const t = $("toast");
  if (!t) return;
  t.textContent = msg;
  t.style.borderColor = isErr ? "var(--rose)" : "var(--cyan)";
  t.style.display = "block";
  clearTimeout(window.__toastTimer);
  window.__toastTimer = setTimeout(() => { t.style.display = "none"; }, 3200);
}

function fmtBytes(b) {
  const n = Number(b);
  if (!Number.isFinite(n) || n <= 0) return "0 B";
  const units = ["B", "KiB", "MiB", "GiB", "TiB"];
  let idx = 0;
  let val = n;
  while (val >= 1024 && idx < units.length - 1) { val /= 1024; idx++; }
  return val.toFixed(idx >= 3 ? 2 : 1) + " " + units[idx];
}

function fmtBw(bps) {
  const n = Number(bps);
  if (!Number.isFinite(n) || n <= 0) return "—";
  return (n / 1e9).toFixed(1) + " GB/s";
}

function esc(v) {
  return String(v ?? "")
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;");
}

function renderHtmlTable(columns, rows, onRowClick) {
  if (!rows || rows.length === 0) {
    return '<div style="padding:12px;color:var(--muted);font-family:var(--mono);">(0 rows)</div>';
  }
  const cols = columns && columns.length > 0 ? columns : Object.keys(rows[0]).map((k) => ({ key: k, label: k }));
  let html = "<table><thead><tr>";
  for (const c of cols) html += "<th>" + esc(c.label ?? c.key) + "</th>";
  html += "</tr></thead><tbody>";
  rows.forEach((r, idx) => {
    const attr = onRowClick ? ' data-row-idx="' + idx + '" style="cursor:pointer;"' : "";
    html += "<tr" + attr + ">";
    for (const c of cols) {
      const v = r[c.key];
      html += "<td>" + (c.raw ? v : esc(typeof v === "object" && v !== null ? JSON.stringify(v) : v ?? "—")) + "</td>";
    }
    html += "</tr>";
  });
  html += "</tbody></table>";
  return html;
}

function renderKv(el, pairs) {
  if (!el) return;
  el.innerHTML = pairs
    .filter(([, v]) => v !== undefined && v !== null && v !== "")
    .map(([k, v]) => '<div class="kv-row"><span>' + esc(k) + "</span><span>" + esc(v) + "</span></div>")
    .join("");
}

let rpcSeq = 1;
async function callRpc(method, params = {}) {
  const resp = await fetch("/api/rpc", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ jsonrpc: "2.0", id: rpcSeq++, method, params }),
  });
  const data = await resp.json();
  if (data && data.error) {
    const msg = typeof data.error === "string" ? data.error : (data.error.message || JSON.stringify(data.error));
    throw new Error(msg);
  }
  return data && "result" in data ? data.result : data;
}

// Tab switching
document.querySelectorAll(".tab-btn").forEach((btn) => {
  btn.addEventListener("click", () => {
    document.querySelectorAll(".tab-btn").forEach((b) => b.classList.remove("active"));
    document.querySelectorAll(".panel").forEach((p) => p.classList.remove("active"));
    btn.classList.add("active");
    const target = $("tab-" + btn.dataset.tab);
    if (target) target.classList.add("active");
  });
});

async function loadOverview() {
  try {
    const [siteInfo, status, hw, limits] = await Promise.all([
      fetch("/api/site-info").then((r) => r.json()).catch(() => ({})),
      callRpc("system.status", {}),
      callRpc("hardware.show", {}),
      callRpc("memory.limits.show", {}),
    ]);

    const wasmLoaded = siteInfo?.wasm?.loaded ?? status?.runtime_mode === "wasm" ?? true;
    $("wasm-pill").textContent = wasmLoaded
      ? "WASM: @yggdryl/wasm ABI v" + (siteInfo?.wasm?.abiVersion ?? status?.abi_version ?? 1)
      : "WASM: standby";
    $("wasm-dot").className = "dot" + (wasmLoaded ? "" : " warn");

    const modeLabel = siteInfo?.upstreamDaemon ? "Daemon HTTP + WASM" : (status?.runtime_mode === "wasm" ? "In-Process WASM + RPC" : "Active");
    $("daemon-pill").textContent = "Runtime: " + modeLabel;

    const topo = hw?.topology ?? status?.topology ?? {};
    const prof = hw?.profile ?? topo?.profile ?? {};
    const stores = topo?.stores ?? [];

    $("tier-stores-grid").innerHTML = stores.map((s) => {
      const smp = s.sample ?? s;
      const total = Number(smp.total_bytes ?? 0);
      const avail = Number(smp.available_bytes ?? 0);
      const used = Math.max(0, total - avail);
      const pct = total > 0 ? Math.min(100, Math.round((used / total) * 100)) : 0;
      return '<div class="card">' +
        '<h3><span>' + esc(s.name || s.id) + '</span><span class="badge">' + esc(s.kind) + '</span></h3>' +
        '<div class="meter"><div class="meter-fill" style="width:' + pct + '%"></div></div>' +
        '<div class="kv-list">' +
          '<div class="kv-row"><span>Available / Capacity</span><span>' + fmtBytes(avail) + ' / ' + fmtBytes(total) + '</span></div>' +
          '<div class="kv-row"><span>Bandwidth</span><span>' + fmtBw(smp.bandwidth_bytes_per_sec) + '</span></div>' +
          '<div class="kv-row"><span>Mount / Bus</span><span>' + esc(s.mount_or_device || "—") + '</span></div>' +
        '</div></div>';
    }).join("");

    renderKv($("overview-service-kv"), [
      ["Version", status?.version ?? "0.1.0"],
      ["Execution Engine", modeLabel],
      ["CPU", (prof.cpu_brand ?? "Host CPU") + " (" + (prof.physical_cores ?? "?") + "P/" + (prof.logical_cores ?? "?") + "L)"],
      ["Accelerator", (prof.accelerator ?? "cpu_only") + " · tier " + (prof.tier ?? "workstation")],
      ["Unified Memory", topo.is_unified_memory ? "Yes (Zero-Copy Pool)" : "No (Discrete Tiers)"],
      ["Active Model", typeof status?.active_model === "string" ? status.active_model : (status?.active_model?.id ?? "smollm2-135m-q4")],
      ["OpenAI Endpoint", window.location.origin + "/v1"],
      ["MCP HTTP Endpoint", window.location.origin + "/mcp"],
    ]);

    const lim = limits?.limits ?? limits ?? {};
    renderKv($("limits-kv"), [
      ["Host DRAM Max", lim.ram_max_bytes ? fmtBytes(lim.ram_max_bytes) : "auto"],
      ["Host DRAM Reserve", lim.ram_reserve_bytes ? fmtBytes(lim.ram_reserve_bytes) : "auto"],
      ["Device VRAM Max", lim.vram_max_bytes ? fmtBytes(lim.vram_max_bytes) : "auto"],
      ["Device VRAM Reserve", lim.vram_reserve_bytes ? fmtBytes(lim.vram_reserve_bytes) : "auto"],
    ]);

    const links = topo?.links ?? [];
    $("links-table-wrap").innerHTML = renderHtmlTable(
      [
        { key: "from_store_id", label: "From" },
        { key: "to_store_id", label: "To" },
        { key: "bw", label: "Bandwidth" },
        { key: "lat", label: "Latency" },
      ],
      links.map((l) => ({
        from_store_id: l.from_store_id,
        to_store_id: l.to_store_id,
        bw: fmtBw(l.bandwidth_bytes_per_sec),
        lat: l.latency_ns ? Math.round(l.latency_ns / 1000) + " µs" : "—",
      }))
    );
  } catch (e) {
    showToast("Overview refresh failed: " + e.message, true);
  }
}

function parseHumanBytes(str) {
  if (!str || !str.trim() || str.trim().toLowerCase() === "auto") return null;
  const m = str.trim().match(/^([0-9.]+)\\s*([kmgt]i?b?)?$/i);
  if (!m) return null;
  const n = parseFloat(m[1]);
  const u = (m[2] || "").toLowerCase();
  const mult = u.startsWith("t") ? 1024 ** 4 : u.startsWith("g") ? 1024 ** 3 : u.startsWith("m") ? 1024 ** 2 : u.startsWith("k") ? 1024 : 1;
  return Math.round(n * mult);
}

$("btn-apply-limits")?.addEventListener("click", async () => {
  try {
    const params = {};
    const rm = parseHumanBytes($("lim-ram-max").value);
    const rr = parseHumanBytes($("lim-ram-res").value);
    const vm = parseHumanBytes($("lim-vram-max").value);
    const vr = parseHumanBytes($("lim-vram-res").value);
    if (rm !== null) params.ram_max_bytes = rm;
    if (rr !== null) params.ram_reserve_bytes = rr;
    if (vm !== null) params.vram_max_bytes = vm;
    if (vr !== null) params.vram_reserve_bytes = vr;
    await callRpc("memory.limits.set", params);
    showToast("Updated inference MemoryLimits");
    await Promise.all([loadOverview(), loadModels()]);
  } catch (e) { showToast(e.message, true); }
});

$("btn-reset-limits")?.addEventListener("click", async () => {
  try {
    await callRpc("memory.limits.reset", {});
    showToast("Reset MemoryLimits to automatic defaults");
    await Promise.all([loadOverview(), loadModels()]);
  } catch (e) { showToast(e.message, true); }
});

async function runDoctor() {
  try {
    const res = await callRpc("system.doctor", {});
    const checks = res?.checks ?? [];
    $("doctor-table-wrap").innerHTML = renderHtmlTable(
      [
        { key: "badge", label: "Status", raw: true },
        { key: "name", label: "Check" },
        { key: "detail", label: "Detail" },
      ],
      checks.map((c) => {
        const st = String(c.status ?? (c.ok === false ? "fail" : "pass")).toLowerCase();
        const cls = st === "pass" || st === "ok" ? "ok" : "warn";
        return {
          badge: '<span class="badge ' + cls + '">' + esc(st.toUpperCase()) + "</span>",
          name: c.name ?? c.id,
          detail: c.detail ?? c.message ?? "",
        };
      })
    );
  } catch (e) { showToast("Doctor error: " + e.message, true); }
}
$("btn-run-doctor")?.addEventListener("click", runDoctor);

// 2. MODELS
function fmtMode(plan) {
  const m = plan?.mode;
  const k = typeof m === "string" ? m : (m?.kind ?? "3-tier");
  return k;
}

async function inspectModel(modelId) {
  try {
    $("inspect-model-id").value = modelId;
    const res = await callRpc("models.show", { model: modelId });
    const spec = res?.model ?? res?.spec ?? {};
    const plan = res?.plan ?? {};
    renderKv($("model-plan-kv"), [
      ["Model ID", spec.id ?? modelId],
      ["Display Name", spec.display_name ?? spec.id],
      ["Family / Precision", (spec.family ?? "—") + " · " + (spec.precision ?? "—")],
      ["Parameters", spec.params_millions ? (spec.params_millions / 1000).toFixed(2) + "B" : "—"],
      ["Placement Mode", fmtMode(plan)],
      ["Decode / Prefill Speed", (plan.estimated_decode_tok_per_sec ?? 0).toFixed(1) + " tok/s · " + Math.round(plan.estimated_prefill_tok_per_sec ?? 0) + " tok/s"],
      ["VRAM / DRAM / SSD Split", fmtBytes(plan.device_vram_bytes ?? 0) + " / " + fmtBytes(plan.host_ram_bytes ?? 0) + " / " + fmtBytes(plan.ssd_streamed_bytes ?? 0)],
      ["Layer Split", "VRAM " + (plan.device_layers ?? 0) + " · DRAM " + (plan.host_ram_layers ?? 0) + " · SSD " + (plan.ssd_layers ?? 0)],
      ["Resident MoE Experts", plan.resident_experts_pct !== undefined ? Number(plan.resident_experts_pct).toFixed(1) + "%" : "100%"],
      ["Served Context & KV", (res?.context_window_label ?? ((plan.served_context_tokens ?? "?") + " tok")) + " @ " + (plan.kv_precision ?? "fp16")],
    ]);
  } catch (e) { showToast(e.message, true); }
}

async function loadModels() {
  try {
    const rec = await callRpc("models.recommend", { limit: 8 });
    const items = rec?.recommendations ?? [];
    const rows = items.map((r, i) => {
      const sp = r.spec ?? r.model ?? r;
      const pl = r.plan ?? r;
      return {
        rank: i + 1,
        iq: Number(r.intelligence_index ?? sp.intelligence_index ?? 0).toFixed(1),
        id: sp.id,
        family: sp.family,
        precision: sp.precision,
        mode: fmtMode(pl),
        tps: Number(pl.estimated_decode_tok_per_sec ?? 0).toFixed(1) + " tok/s",
        ctx: (pl.served_context_tokens ? Math.round(pl.served_context_tokens / 1024) + "K" : "—") + " @ " + (pl.kv_precision ?? "fp16"),
      };
    });
    const wrap = $("recs-table-wrap");
    wrap.innerHTML = renderHtmlTable(
      [
        { key: "rank", label: "#" },
        { key: "iq", label: "IQ" },
        { key: "id", label: "Model ID" },
        { key: "family", label: "Family" },
        { key: "precision", label: "Quant" },
        { key: "mode", label: "Placement" },
        { key: "tps", label: "Decode Speed" },
        { key: "ctx", label: "Served Context" },
      ],
      rows,
      true
    );
    wrap.querySelectorAll("tr[data-row-idx]").forEach((tr) => {
      tr.addEventListener("click", () => {
        const item = rows[Number(tr.dataset.rowIdx)];
        if (item?.id) inspectModel(item.id);
      });
    });
  } catch (e) { showToast("Models load error: " + e.message, true); }
}

$("btn-refresh-recs")?.addEventListener("click", loadModels);
$("btn-inspect-model")?.addEventListener("click", () => inspectModel($("inspect-model-id").value));
$("btn-search-models")?.addEventListener("click", async () => {
  try {
    const res = await callRpc("models.search", {
      query: $("model-search-q").value,
      sort: $("model-search-sort").value,
      limit: 12,
    });
    const list = res?.results ?? res?.models ?? [];
    $("models-search-wrap").innerHTML = renderHtmlTable(
      [
        { key: "id", label: "Model ID" },
        { key: "family", label: "Family" },
        { key: "mode", label: "Placement" },
        { key: "tps", label: "Est. Speed" },
      ],
      list.map((m) => {
        const sp = m.spec ?? m.model ?? m;
        const pl = m.plan ?? m;
        return {
          id: sp.id,
          family: sp.family,
          mode: fmtMode(pl),
          tps: Number(pl.estimated_decode_tok_per_sec ?? 0).toFixed(1) + " tok/s",
        };
      })
    );
  } catch (e) { showToast(e.message, true); }
});

// 3. ENGINE & LEDGER
async function loadEngineLedger() {
  try {
    const led = await callRpc("engine.ledger", {});
    $("ledger-raw-box").textContent = JSON.stringify(led, null, 2);
  } catch (e) { showToast(e.message, true); }
}
$("btn-flex-idle")?.addEventListener("click", async () => {
  try {
    const res = await callRpc("engine.flex", {});
    $("admit-result-box").textContent = JSON.stringify(res, null, 2);
    await loadEngineLedger();
    showToast("Reclaimed yieldable idle cache claims");
  } catch (e) { showToast(e.message, true); }
});
$("btn-admit-sim")?.addEventListener("click", async () => {
  try {
    const res = await callRpc("engine.admit", {
      model: $("admit-model-id").value,
      requested_context_tokens: Number($("admit-ctx").value) || 8192,
    });
    $("admit-result-box").textContent = JSON.stringify(res, null, 2);
    await loadEngineLedger();
  } catch (e) { showToast(e.message, true); }
});
$("btn-set-goal")?.addEventListener("click", async () => {
  try {
    const res = await callRpc("engine.goal", { goal: $("engine-goal-sel").value });
    $("admit-result-box").textContent = JSON.stringify(res, null, 2);
    showToast("Updated scheduler OptimizationGoal");
  } catch (e) { showToast(e.message, true); }
});

// 4. AGENTS & STREAMING CHAT
async function loadAgents() {
  try {
    const [listRes, treeRes] = await Promise.all([
      callRpc("agents.list", {}),
      callRpc("agents.tree", {}),
    ]);
    const agents = listRes?.agents ?? [];
    $("agents-table-wrap").innerHTML = renderHtmlTable(
      [
        { key: "name", label: "Agent" },
        { key: "model_id", label: "Model" },
        { key: "mode", label: "Mode" },
        { key: "active", label: "State" },
      ],
      agents.map((a) => ({
        name: a.name ?? a.context?.name,
        model_id: a.model_id ?? a.context?.model_id ?? "—",
        mode: a.mode ?? "guided",
        active: a.is_active ? "● active" : "ready",
      }))
    );
    $("agents-tree-box").textContent = treeRes?.tree ?? (treeRes?.lines || []).join("\\n") ?? JSON.stringify(treeRes, null, 2);
  } catch (e) {
    $("agents-tree-box").textContent = "Agents runtime standby: " + e.message;
  }
}
$("btn-refresh-agents")?.addEventListener("click", loadAgents);
$("btn-create-agent")?.addEventListener("click", async () => {
  try {
    const name = $("new-agent-name").value.trim();
    if (!name) return showToast("Enter an agent name", true);
    await callRpc("agents.create", {
      name,
      system: $("new-agent-sys").value.trim() || undefined,
      activate: true,
    });
    showToast("Created & activated UUIDv7 agent: " + name);
    await loadAgents();
  } catch (e) { showToast(e.message, true); }
});
$("btn-route-prompt")?.addEventListener("click", async () => {
  try {
    const res = await callRpc("agents.route", { prompt: $("route-prompt-input").value });
    $("agents-tree-box").textContent = JSON.stringify(res, null, 2);
  } catch (e) { showToast(e.message, true); }
});

function appendChatBubble(role, text) {
  const log = $("chat-log");
  const div = document.createElement("div");
  div.className = "msg " + role;
  div.textContent = text;
  log.appendChild(div);
  log.scrollTop = log.scrollHeight;
  return div;
}

$("btn-send-chat")?.addEventListener("click", async () => {
  const input = $("chat-prompt-input");
  const prompt = input.value.trim();
  if (!prompt) return;
  input.value = "";
  appendChatBubble("user", prompt);
  const replyDiv = appendChatBubble("assistant", "...");

  try {
    const resp = await fetch("/api/chat/stream", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        prompt,
        agent: $("chat-agent-input").value.trim() || undefined,
        model: $("chat-model-input").value.trim() || undefined,
        max_tokens: Number($("chat-max-tok").value) || 128,
      }),
    });
    if (!resp.ok || !resp.body) {
      const txt = await resp.text();
      replyDiv.textContent = "Error: " + txt;
      return;
    }
    const reader = resp.body.getReader();
    const decoder = new TextDecoder();
    let buf = "";
    let acc = "";
    while (true) {
      const { value, done } = await reader.read();
      if (done) break;
      buf += decoder.decode(value, { stream: true });
      const lines = buf.split(/\\r?\\n/);
      buf = lines.pop() ?? "";
      for (const line of lines) {
        if (!line.startsWith("data:")) continue;
        const payload = line.slice(5).trim();
        if (!payload || payload === "[DONE]") continue;
        try {
          const evt = JSON.parse(payload);
          if (evt.type === "token" || evt.type === "delta") {
            acc += evt.text ?? evt.delta ?? evt.content ?? "";
            replyDiv.textContent = acc;
          } else if (evt.type === "done" && !acc && evt.response?.content) {
            acc = evt.response.content;
            replyDiv.textContent = acc;
          } else if (evt.type === "error") {
            replyDiv.textContent = "Error: " + (evt.message || "generation failed");
          }
        } catch {}
      }
    }
    if (!acc && replyDiv.textContent === "...") {
      replyDiv.textContent = "(completed)";
    }
  } catch (e) {
    replyDiv.textContent = "Chat error: " + e.message;
  }
});

// 5. UNIVERSAL DATA I/O LAB
$("preset-seed")?.addEventListener("click", () => {
  $("data-mode").value = "overwrite";
  $("data-rows-input").value = JSON.stringify([
    { id: 1, region: "EU", v: 10, note: "seed-eu" },
    { id: 2, region: "US", v: 20, note: "seed-us" },
    { id: 3, region: "APAC", v: 30, note: "seed-apac" },
  ], null, 2);
});
$("preset-upsert")?.addEventListener("click", () => {
  $("data-mode").value = "merge-by";
  $("data-by").value = "id";
  $("data-order-by").value = "v";
  $("data-rows-input").value = JSON.stringify([
    { id: 2, region: "US", v: 95 },
    { id: 2, region: "US", v: 250 },
    { id: 4, region: "LATAM", v: 45, note: "new-latam" },
  ], null, 2);
});
$("preset-range")?.addEventListener("click", () => {
  $("data-mode").value = "overwrite-range";
  $("data-by").value = "id";
  $("data-rows-input").value = JSON.stringify([
    { id: 3, region: "APAC", v: 333, note: "range-replaced" },
  ], null, 2);
});

async function refreshDataRead() {
  try {
    const res = await callRpc("data.read", {
      uri: $("data-uri").value.trim(),
      format: $("data-format").value || undefined,
      by: $("data-by").value.trim() || undefined,
      order_by: $("data-order-by").value.trim() || undefined,
      keep: $("data-keep").value,
      where: $("data-where").value.trim() || undefined,
      deduplicate: $("data-dedup").value === "true",
    });
    $("data-rows-table-wrap").innerHTML = renderHtmlTable(null, res?.rows ?? []);
    return res;
  } catch (e) { showToast(e.message, true); }
}

$("btn-data-write")?.addEventListener("click", async () => {
  try {
    const rows = JSON.parse($("data-rows-input").value);
    const rep = await callRpc("data.write", {
      uri: $("data-uri").value.trim(),
      format: $("data-format").value || undefined,
      mode: $("data-mode").value,
      by: $("data-by").value.trim() || undefined,
      order_by: $("data-order-by").value.trim() || undefined,
      keep: $("data-keep").value,
      rows,
    });
    $("data-report-box").textContent = JSON.stringify(rep, null, 2);
    showToast("Wrote " + (rep?.rows_written ?? rows.length) + " rows (" + $("data-mode").value + ")");
    await refreshDataRead();
  } catch (e) { showToast("Write error: " + e.message, true); }
});
$("btn-data-read")?.addEventListener("click", async () => {
  const res = await refreshDataRead();
  if (res) $("data-report-box").textContent = JSON.stringify({ row_count: res.row_count, columns: res.columns }, null, 2);
});
$("btn-data-schema")?.addEventListener("click", async () => {
  try {
    const res = await callRpc("data.schema", {
      uri: $("data-uri").value.trim(),
      format: $("data-format").value || undefined,
    });
    $("data-report-box").textContent = JSON.stringify(res, null, 2);
  } catch (e) { showToast(e.message, true); }
});
$("btn-data-stats")?.addEventListener("click", async () => {
  try {
    const res = await callRpc("data.stats", {
      uri: $("data-uri").value.trim(),
      format: $("data-format").value || undefined,
    });
    $("data-report-box").textContent = JSON.stringify(res, null, 2);
  } catch (e) { showToast(e.message, true); }
});

// 6. SQL & ICEBERG V3
$("btn-run-sql")?.addEventListener("click", async () => {
  try {
    const bindings = {};
    const rawBind = $("sql-bindings-input").value.trim();
    if (rawBind) {
      for (const pair of rawBind.split(",")) {
        const eq = pair.indexOf("=");
        if (eq > 0) bindings[pair.slice(0, eq).trim()] = pair.slice(eq + 1).trim();
      }
    }
    const res = await callRpc("sql.query", {
      query: $("sql-query-input").value.trim(),
      bindings,
    });
    $("sql-table-wrap").innerHTML = renderHtmlTable(null, res?.rows ?? []);
    $("sql-meta-box").textContent = "Rows: " + (res?.row_count ?? 0) + (res?.canonical_sql ? " · SQL: " + res.canonical_sql : "");
  } catch (e) { showToast("SQL error: " + e.message, true); }
});

$("btn-ice-seed")?.addEventListener("click", async () => {
  try {
    const uri = $("ice-uri-input").value.trim();
    const rep = await callRpc("data.write", {
      uri,
      format: "iceberg",
      mode: "overwrite",
      rows: [
        { id: 101, region: "EU", tier: "gold", amount: 120 },
        { id: 102, region: "US", tier: "platinum", amount: 340 },
        { id: 103, region: "APAC", tier: "gold", amount: 210 },
      ],
    });
    $("ice-output-box").textContent = JSON.stringify(rep, null, 2);
    showToast("Seeded Apache Iceberg v3 table");
  } catch (e) { showToast(e.message, true); }
});

for (const [btnId, method] of [
  ["btn-ice-stats", "iceberg.stats"],
  ["btn-ice-schema", "iceberg.schema"],
  ["btn-ice-branches", "iceberg.branches"],
  ["btn-ice-snapshots", "iceberg.snapshots"],
  ["btn-ice-explain", "iceberg.explain"],
  ["btn-ice-query", "iceberg.query"],
]) {
  $(btnId)?.addEventListener("click", async () => {
    try {
      const res = await callRpc(method, { uri: $("ice-uri-input").value.trim() });
      $("ice-output-box").textContent = JSON.stringify(res, null, 2);
    } catch (e) { showToast(e.message, true); }
  });
}

$("btn-ice-create-branch")?.addEventListener("click", async () => {
  try {
    const res = await callRpc("iceberg.create_branch", {
      uri: $("ice-uri-input").value.trim(),
      branch: $("ice-branch-name").value.trim(),
    });
    $("ice-output-box").textContent = JSON.stringify(res, null, 2);
    showToast("Created Iceberg v3 branch");
  } catch (e) { showToast(e.message, true); }
});

// 7. PLATFORM: AI MEMORY, URI, MCP
$("btn-mem-remember")?.addEventListener("click", async () => {
  try {
    const res = await callRpc("ai_memory.remember", {
      content: $("mem-content-input").value.trim(),
      category: $("mem-cat-input").value,
      importance: 0.9,
    });
    $("mem-output-box").textContent = JSON.stringify(res, null, 2);
    showToast("Stored fact in Arrow / Iceberg v3 AI Memory");
  } catch (e) { showToast(e.message, true); }
});
$("btn-mem-recall")?.addEventListener("click", async () => {
  try {
    const res = await callRpc("ai_memory.recall", {
      query: $("mem-recall-input").value.trim(),
      limit: 5,
    });
    $("mem-output-box").textContent = JSON.stringify(res, null, 2);
  } catch (e) { showToast(e.message, true); }
});
$("btn-dram-status")?.addEventListener("click", async () => {
  try {
    const res = await callRpc("dram.status", {});
    $("mem-output-box").textContent = JSON.stringify(res, null, 2);
  } catch (e) { showToast(e.message, true); }
});
$("btn-uri-inspect")?.addEventListener("click", async () => {
  try {
    const res = await callRpc("uri.inspect", { uri: $("uri-inspect-input").value.trim() });
    $("uri-output-box").textContent = JSON.stringify(res, null, 2);
  } catch (e) { showToast(e.message, true); }
});
$("btn-mcp-list")?.addEventListener("click", async () => {
  try {
    const res = await callRpc("mcp.tools", {});
    $("mcp-output-box").textContent = JSON.stringify(res, null, 2);
  } catch (e) { showToast(e.message, true); }
});
$("btn-mcp-call")?.addEventListener("click", async () => {
  try {
    const args = JSON.parse($("mcp-tool-args").value || "{}");
    const res = await callRpc("mcp.call", {
      name: $("mcp-tool-name").value.trim(),
      arguments: args,
    });
    $("mcp-output-box").textContent = JSON.stringify(res, null, 2);
  } catch (e) { showToast(e.message, true); }
});

$("refresh-all-btn")?.addEventListener("click", async () => {
  await Promise.all([loadOverview(), loadModels(), loadEngineLedger(), runDoctor()]);
  showToast("Telemetry refreshed");
});

// Initial boot
(async () => {
  await Promise.all([loadOverview(), loadModels(), loadEngineLedger(), runDoctor()]);
  await loadAgents();
})();
`;
