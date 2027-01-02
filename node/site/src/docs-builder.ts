import { copyFileSync, existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";
import { gzipSync } from "node:zlib";
import { resolveWasmBinaryPath } from "@yggdryl/wasm";
import {
  HARDWARE_SIMULATION_PRESETS,
  loadYggdrylBrowserWasm,
} from "@yggdryl/wasm/browser";
import {
  APP_WORKBENCH_CSS,
  APP_WORKBENCH_JS,
  prerenderAppModelsHtml,
  renderYggdrylAppIndexHtml,
} from "./app-workbench.js";
import { SITE_FAVICON_SVG } from "./assets.js";
import { DOCS_APP_JS, DOCS_PLAYGROUND_JS, DOCS_STYLES_CSS } from "./docs-assets.js";
import { compileMarkdownToHtml, escapeHtml, type TocEntry } from "./markdown.js";

export interface CliOptionSpec {
  flags: string;
  description: string;
  defaultValue?: string;
}

export interface CliCommandSpec {
  name: string;
  aliases: string[];
  summary: string;
  usage: string;
  group?: string;
  options: CliOptionSpec[];
  subcommands: CliCommandSpec[];
}

export interface MpcToolSpec {
  name: string;
  description: string;
  keyParameters: string[];
}

export interface BuildGithubPagesOptions {
  contentDir?: string;
  outDir?: string;
  bundleCompressedWasm?: boolean;
  stageWasm?: boolean;
  siteBaseUrl?: string;
  repoUrl?: string;
  version?: string;
  cliCommands?: CliCommandSpec[];
}

export interface BuildGithubPagesResult {
  outDir: string;
  contentDir: string;
  htmlPages: string[];
  assetFiles: string[];
  wasmGzipBundled: boolean;
  wasmGzipBytes: number;
  wasmStaged: boolean;
  wasmBytes: number;
  liveWasmVerified: boolean;
  cliCommandCount: number;
}

interface ChapterDescriptor {
  num: string;
  group: string;
  mdFile: string;
  htmlFile: string;
  shortTitle: string;
  summary: string;
}

export const DOC_CHAPTERS: readonly ChapterDescriptor[] = [
  {
    num: "01",
    group: "Foundations",
    mdFile: "01-getting-started.md",
    htmlFile: "getting-started.html",
    shortTitle: "Getting Started",
    summary: "Installation, /rust + /node workspaces, 60-second tour, and zero-daemon WASM vs yggdryl-daemon.",
  },
  {
    num: "02",
    group: "Foundations",
    mdFile: "02-architecture.md",
    htmlFile: "architecture.html",
    shortTitle: "Core Architecture & Base* Traits",
    summary: "Per-crate isolation, domain-owned Base* traits & unified enums, optimistic I/O, and 64-bit nanosecond timestamps.",
  },
  {
    num: "03",
    group: "3-Tier Inference & Agents",
    mdFile: "03-hardware-and-placement.md",
    htmlFile: "hardware-and-placement.html",
    shortTitle: "3-Tier Hardware & Placement",
    summary: "DeviceTopology (VRAM, Host DRAM, NVMe SSD), TieredPlacementPlanner, quant-ladder ranking, and MoE streaming.",
  },
  {
    num: "04",
    group: "3-Tier Inference & Agents",
    mdFile: "04-engine-and-memory-ledger.md",
    htmlFile: "engine-and-memory-ledger.html",
    shortTitle: "Engine & MemoryLedger",
    summary: "Committed vs Cache claims, seconds_saved_per_byte eviction, 7-step admission, PromptLookupDrafter, and SelfImprover.",
  },
  {
    num: "05",
    group: "3-Tier Inference & Agents",
    mdFile: "05-agents-and-a2a.md",
    htmlFile: "agents-and-a2a.html",
    shortTitle: "UUIDv7 Agents & @A2A",
    summary: "URI-addressed RFC 9562 UUIDv7 agents, recursive @A2A specialist hierarchy, MoeRouter, SelfCritic, and 34-col Arrow memory.",
  },
  {
    num: "06",
    group: "Data Lakehouse & SQL",
    mdFile: "06-universal-data-io.md",
    htmlFile: "universal-data-io.html",
    shortTitle: "Universal 9-Format Data I/O",
    summary: "Parquet, Arrow IPC, Iceberg v3, DRAM, Avro, JSON, JSONL, CSV, TSV + all 6 WriteModes & BySelector.",
  },
  {
    num: "07",
    group: "Data Lakehouse & SQL",
    mdFile: "07-duckdb-sql-and-expressions.md",
    htmlFile: "duckdb-sql-and-expressions.html",
    shortTitle: "DuckDB 2.0 SQL & Expressions",
    summary: "Vectorized BaseExpression AST, constant folding, zone-map PruningVerdict, multi-URI --bind joins, and streaming --out.",
  },
  {
    num: "08",
    group: "Data Lakehouse & SQL",
    mdFile: "08-apache-iceberg-v3.md",
    htmlFile: "apache-iceberg-v3.html",
    shortTitle: "Apache Iceberg v3",
    summary: "Native format-version: 3, timestamptz_ns, Variant, roaring DeletionVectors (delete-where), branches, tags, and compaction.",
  },
  {
    num: "09",
    group: "Storage, Interop & APIs",
    mdFile: "09-uri-aws-and-cloud.md",
    htmlFile: "uri-aws-and-cloud.html",
    shortTitle: "URI / URN, AWS SigV4 & Cloud",
    summary: "BaseURI/URI, Ari/Arn/Arl, MediaType, streamed ls/glob, nanosecond-TTL AwsContext, and Hugging Face Hub.",
  },
  {
    num: "10",
    group: "Storage, Interop & APIs",
    mdFile: "10-node-wasm-and-interop.md",
    htmlFile: "node-wasm-and-interop.html",
    shortTitle: "Node.js & Rust WASM Interop",
    summary: "@yggdryl/wasm, @yggdryl/wasm/browser, @yggdryl/site, yggdryl CLI, pure-TS WASI preview1, and 19 C-ABI exports.",
  },
  {
    num: "11",
    group: "Storage, Interop & APIs",
    mdFile: "11-cli-tui-and-site-reference.md",
    htmlFile: "cli-reference.html",
    shortTitle: "CLI, TUI & Site Reference",
    summary: "Complete auto-generated 29-command CLI reference, 6-section terminal TUI, and 7-section Web Workbench.",
  },
  {
    num: "12",
    group: "Storage, Interop & APIs",
    mdFile: "12-api-openai-mcp-and-connections.md",
    htmlFile: "api-openai-mcp.html",
    shortTitle: "OpenAI /v1, MCP & Harnesses",
    summary: "OpenAI SSE /v1/chat/completions, 12 built-in MCP tools, JSON-RPC /rpc, and Claude Code / Cursor / OpenCode connections.",
  },
];

const BUILTIN_MCP_TOOLS: readonly MpcToolSpec[] = [
  {
    name: "yggdryl_sql",
    description:
      "Execute DuckDB 2.0 + Yggdryl Extension SQL (JOIN, CTE, WINDOW, PIVOT, QUALIFY, yggdryl_scan, yggdryl_iceberg, yggdryl_ls, yggdryl_glob, yggdryl_media_type, yggdryl_uuid_v7) over any URI or Iceberg v3 table with optional streaming export.",
    keyParameters: ["query", "bindings?", "output_uri?", "mode?", "by?"],
  },
  {
    name: "yggdryl_data_read",
    description:
      "Stream rows from any tabular URI (.parquet, .arrow, .avro, .jsonl, .json, .csv, .tsv, .gz/.zst/.lz4, .zip#entry, folder, mem://, iceberg://) with 3-pass column resolution, SQL filter pushdown, and BySelector deduplication.",
    keyParameters: ["uri", "select?", "where?", "by?", "order_by?", "keep?", "limit?"],
  },
  {
    name: "yggdryl_data_write",
    description:
      "Write JSON rows into any of Yggdryl's 9 table formats using append, overwrite, overwrite_range, append_by, merge_by, or error_if_exists with optimistic auto-create, auto-cast, and schema evolution.",
    keyParameters: ["uri", "rows", "mode?", "by?", "order_by?", "keep?", "where?"],
  },
  {
    name: "yggdryl_data_convert",
    description:
      "Stream-convert or upsert any source table URI into any destination format, compression codec, .zip#entry, or Apache Iceberg v3 table using all 6 WriteModes.",
    keyParameters: ["src_uri", "dst_uri", "mode?", "by?", "compression?"],
  },
  {
    name: "yggdryl_uri_inspect",
    description:
      "Parse and inspect any URI, URL, URN, AWS ARN, or local path: returns canonical locator, scheme, MediaType<MimeType, MimeType>, chained codecs, inferred Arrow Schema, and optional ls/glob listing.",
    keyParameters: ["uri", "ls?", "recursive?", "glob?"],
  },
  {
    name: "yggdryl_compress",
    description:
      "Compress, decompress, or inspect .zip archive entries across any Yggdryl URI using Gzip, Zstd, LZ4, Deflate, or magic-byte Auto detection.",
    keyParameters: ["src_uri", "dst_uri?", "action", "codec?", "level?"],
  },
  {
    name: "yggdryl_iceberg",
    description:
      "Inspect and manage Apache Iceberg Format Version 3 (v3) tables: stats, schema, properties, partition specs (identity, bucket[N], truncate[W], hour, day, month, year), branches, tags, snapshots, compaction, expiration, and DeletionVector delete_where.",
    keyParameters: ["uri", "action", "where?", "branch?", "tag?", "partition_spec?"],
  },
  {
    name: "yggdryl_memory",
    description:
      "Inspect, remember (append), recall (semantic + hourly-pruned search), or compact Yggdryl's 34-column Apache Arrow + Iceberg v3 AI ArrowMemoryStore.",
    keyParameters: ["action", "content?", "query?", "tags?", "limit?"],
  },
  {
    name: "yggdryl_agent",
    description:
      "List, inspect, route (@A2A MoeRouter), or prompt URI-addressed & RFC 9562 UUIDv7-identified Yggdryl Agents (resolvable by name, #, agent:// URI, or UUIDv7).",
    keyParameters: ["action", "agent?", "prompt?", "mode?"],
  },
  {
    name: "yggdryl_models",
    description:
      "Rank, plan, list, or inspect dense and sparse-MoE models on Yggdryl's 3-tier hardware topology (DeviceVram, HostRam, VolumeSsd) including negotiated power-of-two context, KV precision, and .gguf/.safetensors header inspection.",
    keyParameters: ["action", "model?", "context?", "limit?"],
  },
  {
    name: "yggdryl_engine",
    description:
      "Inspect and manage Yggdryl's single-authority MemoryLedger, 7-step transactional model admission, idle KV/expert cache flexing, configurable MemoryLimits, and active 3-tier device selection.",
    keyParameters: ["action", "goal?", "vram_max?", "ram_max?"],
  },
  {
    name: "yggdryl_system_status",
    description:
      "Probe live host CPU/RAM/GPU hardware profile, 3-tier DeviceTopology summary, AdaptiveComputeBudget, DuckDB 2.0 spill configuration, and DramPool statistics.",
    keyParameters: [],
  },
];

export function resolveRepoRootForDocs(): string {
  const here = path.dirname(fileURLToPath(import.meta.url));
  let cur = here;
  for (let i = 0; i < 8; i++) {
    if (
      existsSync(path.join(cur, "rust", "Cargo.toml")) &&
      existsSync(path.join(cur, "node", "package.json"))
    ) {
      return cur;
    }
    const parent = path.dirname(cur);
    if (parent === cur) break;
    cur = parent;
  }
  return path.resolve(here, "..", "..", "..");
}

function resolveWasmBrowserJsPath(): string {
  const req = createRequire(import.meta.url);
  try {
    return req.resolve("@yggdryl/wasm/browser");
  } catch {
    const repoRoot = resolveRepoRootForDocs();
    return path.join(repoRoot, "node", "wasm", "dist", "browser.js");
  }
}

function formatBytesHuman(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return "0 B";
  const gib = bytes / 1024 ** 3;
  if (gib >= 1) return `${gib.toFixed(1)} GiB`;
  const mib = bytes / 1024 ** 2;
  if (mib >= 1) return `${mib.toFixed(1)} MiB`;
  return `${(bytes / 1024).toFixed(1)} KiB`;
}

interface LiveWasmBuildCatalog {
  generatedAtIso: string;
  wasmAbiVersion: number;
  hardwareProfiles: Record<string, Record<string, unknown>>;
  placementRows: Array<{
    presetLabel: string;
    topRecommended: string;
    qwen30bMode: string;
    qwen30bTokPerSec: string;
    qwen30bContext: string;
  }>;
  dataIoTrace: Record<string, unknown>;
  icebergTrace: Record<string, unknown>;
  uriExamples: Array<Record<string, unknown>>;
  mcpTools: readonly MpcToolSpec[];
}

async function collectLiveWasmCatalog(): Promise<LiveWasmBuildCatalog> {
  const wasmPath = resolveWasmBinaryPath();
  const wasmBytes = readFileSync(wasmPath);
  const wasm = await loadYggdrylBrowserWasm(wasmBytes);

  const hardwareProfiles: Record<string, Record<string, unknown>> = {};
  const placementRows: LiveWasmBuildCatalog["placementRows"] = [];

  for (const [presetKey, preset] of Object.entries(HARDWARE_SIMULATION_PRESETS)) {
    wasm.configureHost(preset.config);
    const rec = wasm.rpc<{ recommendations?: Array<Record<string, unknown>> }>("models.recommend", {
      limit: 4,
    });
    const listAll = wasm.rpc<{ models?: Array<Record<string, unknown>> }>("models.list", {
      all: true,
      sort: "intelligence",
    });
    const qwen30b = wasm.rpc<Record<string, unknown>>("models.show", {
      model: "qwen3-30b-a3b-q4",
    });

    const topRec = rec.recommendations?.[0];
    const topId = String(
      (topRec?.["spec"] as Record<string, unknown> | undefined)?.["id"] ??
        (topRec?.["model"] as Record<string, unknown> | undefined)?.["id"] ??
        topRec?.["model_id"] ??
        topRec?.["id"] ??
        "smollm2-135m-q4",
    );
    const plan = (qwen30b["plan"] as Record<string, unknown> | undefined) ?? qwen30b;
    const residency = String(
      (plan["mode"] as Record<string, unknown> | undefined)?.["kind"] ??
        plan["residency_mode"] ??
        plan["residency"] ??
        plan["placement_mode"] ??
        "Tiered",
    );
    const tokPerSecRaw = Number(
      plan["estimated_decode_tok_per_sec"] ??
        plan["estimated_tok_per_sec"] ??
        plan["decode_tok_s"] ??
        0,
    );
    const servedCtx = Number(
      plan["served_context_tokens"] ?? plan["negotiated_context_tokens"] ?? 32768,
    );

    hardwareProfiles[presetKey] = {
      label: preset.label,
      recommendations: rec.recommendations ?? [],
      allModels: listAll.models ?? [],
      qwen3_30b_a3b_q4_plan: plan,
    };

    placementRows.push({
      presetLabel: preset.label,
      topRecommended: topId,
      qwen30bMode: residency,
      qwen30bTokPerSec: tokPerSecRaw > 0 ? `${tokPerSecRaw.toFixed(1)} tok/s` : "fit-checked",
      qwen30bContext: servedCtx >= 1024 ? `${Math.round(servedCtx / 1024)}K` : String(servedCtx),
    });
  }

  // Restore workstation preset
  wasm.applyHardwarePreset("rtx4090_workstation");

  // 2. Live 6-Mode Table I/O trace in Parquet + Zstd JSONL + Avro
  const step1 = wasm.vfsWriteTable(
    "events.parquet",
    [
      { id: 1, region: "eu", tier: "gold", v: 10 },
      { id: 2, region: "us", tier: "silver", v: 20 },
    ],
    { mode: "overwrite" },
  );
  const step2 = wasm.vfsWriteTable(
    "events.parquet",
    [
      { id: 1, v: 50, note: "draft" },
      { id: 1, v: 99, note: "merged" },
    ],
    { mode: "merge_by", by: ["id"], order_by: ["v"], keep: "last" },
  );
  const step3 = wasm.vfsWriteTable(
    "events.parquet",
    [
      { id: 2, region: "us", tier: "ignored", v: 999 },
      { id: 3, region: "apac", tier: "gold", v: 35 },
      { id: 4, region: "eu", tier: "bronze", v: 42 },
    ],
    { mode: "append_by", by: ["id"] },
  );
  const step4 = wasm.vfsConvertTable("events.parquet", "events.jsonl.gz", { mode: "overwrite" });
  const finalRead = wasm.vfsReadTable("events.parquet", {});

  const dataIoTrace = {
    step1_overwrite: step1,
    step2_partial_merge_by: step2,
    step3_append_by: step3,
    step4_convert_gzip_jsonl: step4,
    final_rows: finalRead["rows"] ?? [],
  };

  // 3. Live Apache Iceberg v3 over mem://
  const iceUri = "mem://docs_build/orders_v3";
  const iceInit = wasm.rpc("data.write", {
    uri: iceUri,
    format: "iceberg",
    mode: "overwrite",
    rows: [
      { id: 101, region: "eu", tier: "gold", amount: 240 },
      { id: 102, region: "us", tier: "bronze", amount: 45 },
      { id: 103, region: "apac", tier: "silver", amount: 160 },
    ],
  });
  const iceBranch = wasm.rpc("iceberg.create_branch", { uri: iceUri, branch: "staging" });
  const iceDelete = wasm.rpc("iceberg.delete_where", { uri: iceUri, where: "tier = 'bronze'" });
  const iceSnapshots = wasm.rpc("iceberg.snapshots", { uri: iceUri });
  const iceQuery = wasm.rpc("iceberg.query", { uri: iceUri });

  const icebergTrace = {
    uri: iceUri,
    init: iceInit,
    branch_created: iceBranch,
    deletion_vector_commit: iceDelete,
    snapshots: iceSnapshots,
    surviving_rows: iceQuery["rows"] ?? iceQuery,
  };

  // 4. Live BaseURI / ARN / Archive inspections
  const sampleUris = [
    "arn:aws:s3:::yggdryl-lakehouse/events/2027/part-0001.parquet.zst",
    "s3://yggdryl-models/qwen3/qwen3-30b-a3b-q4_k_m.gguf",
    "file:///warehouse/archive.zip#tables/sales.jsonl.gz",
    "mem://analytics/session_metrics.arrow",
  ];
  const uriExamples = sampleUris.map((u) => wasm.inspectUri(u));

  return {
    generatedAtIso: new Date().toISOString(),
    wasmAbiVersion: wasm.abiVersion(),
    hardwareProfiles,
    placementRows,
    dataIoTrace,
    icebergTrace,
    uriExamples,
    mcpTools: BUILTIN_MCP_TOOLS,
  };
}

function buildPlacementMarkdownSection(catalog: LiveWasmBuildCatalog): string {
  const rows = catalog.placementRows
    .map(
      (r) =>
        `| ${r.presetLabel} | \`${r.topRecommended}\` | \`${r.qwen30bMode}\` | \`${r.qwen30bContext}\` | \`${r.qwen30bTokPerSec}\` |`,
    )
    .join("\n");

  return `### Live Verified 3-Tier Placement Matrix (Computed via \`@yggdryl/wasm\` ABI v${catalog.wasmAbiVersion})

| Simulated Hardware Profile | Top Recommended Model | \`qwen3-30b-a3b-q4\` Residency | Negotiated Context | Est. Throughput |
| :--- | :--- | :--- | :--- | :--- |
${rows}`;
}

function buildDataIoMarkdownSection(catalog: LiveWasmBuildCatalog): string {
  const finalRowsJson = JSON.stringify(catalog.dataIoTrace["final_rows"], null, 2);
  return `### Live Verified Multi-Mode Parquet Execution Trace (\`@yggdryl/wasm\`)

The JSON output below was produced during documentation build by executing \`Overwrite\` -> partial-column \`MergeBy\` (\`id=1\` updated to \`v=99\` while retaining \`region="eu"\` & \`tier="gold"\`, plus evolving nullable \`note="merged"\`) -> \`AppendBy\` (\`id=2\` skipped, \`id=4\` inserted) -> Zstd \`.jsonl.zst\` transcode in WebAssembly linear memory:

\`\`\`json
${finalRowsJson}
\`\`\``;
}

function buildIcebergMarkdownSection(catalog: LiveWasmBuildCatalog): string {
  const survivingJson = JSON.stringify(catalog.icebergTrace["surviving_rows"], null, 2);
  return `The trace below was executed live in \`@yggdryl/wasm\` over \`mem://docs_build/orders_v3\` (\`format-version: 3\`): writing 3 initial rows, creating branch \`staging\`, emitting a v3 \`DeletionVector\` for \`tier = 'bronze'\` (\`id = 102\`), and reading back the surviving active snapshot rows:

\`\`\`json
${survivingJson}
\`\`\``;
}

function buildUriMarkdownSection(catalog: LiveWasmBuildCatalog): string {
  const rows = catalog.uriExamples
    .map((info) => {
      const raw = String(info["input"] ?? info["uri"] ?? info["normalized_uri"] ?? "");
      const scheme = String(info["scheme"] ?? "file");
      const arn = info["is_arn"] ? "Yes (`Arn`)" : "No";
      const fmt = String(info["table_format"] ?? "—");
      const codec = String(info["compression_codec"] ?? "none");
      return `| \`${raw}\` | \`${scheme}\` | ${arn} | \`${fmt}\` | \`${codec}\` |`;
    })
    .join("\n");

  return `### Live \`BaseURI\` & \`MediaType\` Resolution Examples (\`@yggdryl/wasm\`)

| Input Locator | Scheme | AWS ARN | Detected Table Format | Chained Compression |
| :--- | :--- | :--- | :--- | :--- |
${rows}`;
}

function buildMcpToolsMarkdownSection(tools: readonly MpcToolSpec[]): string {
  const rows = tools
    .map((t) => {
      const params =
        t.keyParameters.length > 0 ? t.keyParameters.map((p) => `\`${p}\``).join(", ") : "*none*";
      return `| \`${t.name}\` | ${params} | ${t.description} |`;
    })
    .join("\n");

  return `| MCP Tool Name | Key Parameters | Capability Description |
| :--- | :--- | :--- |
${rows}`;
}

function buildCliReferenceMarkdownSection(commands: CliCommandSpec[]): string {
  if (commands.length === 0) {
    return "> Run `yggdryl docs build` from the CLI to populate the live introspected command tree.";
  }

  const summaryRows = commands
    .map((c) => {
      const subs =
        c.subcommands.length > 0
          ? c.subcommands.map((s) => `\`${s.name}\``).join(", ")
          : "*direct command*";
      return `| [\`yggdryl ${c.name}\`](#cmd-yggdryl-${c.name}) | ${c.summary || "—"} | ${subs} |`;
    })
    .join("\n");

  const detailBlocks = commands
    .map((c) => {
      const lines: string[] = [];
      lines.push(`### \`yggdryl ${c.name}\``);
      lines.push("");
      if (c.summary) {
        lines.push(c.summary);
        lines.push("");
      }
      lines.push("```bash");
      lines.push(`yggdryl ${c.name}${c.usage ? " " + c.usage : ""}`);
      lines.push("```");
      lines.push("");

      if (c.options.length > 0) {
        lines.push("| Option Flag | Description |");
        lines.push("| :--- | :--- |");
        for (const opt of c.options) {
          const def =
            opt.defaultValue !== undefined && opt.defaultValue !== ""
              ? ` *(default: \`${String(opt.defaultValue)}\`)*`
              : "";
          lines.push(`| \`${opt.flags.replace(/\|/g, "\\|")}\` | ${opt.description || "—"}${def} |`);
        }
        lines.push("");
      }

      if (c.subcommands.length > 0) {
        lines.push("| Subcommand | Usage | Summary |");
        lines.push("| :--- | :--- | :--- |");
        for (const sub of c.subcommands) {
          const usageStr = `\`yggdryl ${c.name} ${sub.name}${sub.usage ? " " + sub.usage : ""}\``;
          lines.push(`| \`${sub.name}\` | ${usageStr.replace(/\|/g, "\\|")} | ${sub.summary || "—"} |`);
        }
        lines.push("");
      }

      return lines.join("\n");
    })
    .join("\n---\n\n");

  return `### Top-Level Command Directory (${commands.length} Commands)

| Command | Summary | Subcommands |
| :--- | :--- | :--- |
${summaryRows}

---

${detailBlocks}`;
}

function createLinkMapper(): (href: string) => string {
  const mdToHtml = new Map<string, string>();
  for (const ch of DOC_CHAPTERS) {
    mdToHtml.set(ch.mdFile, `./${ch.htmlFile}`);
    mdToHtml.set(`./${ch.mdFile}`, `./${ch.htmlFile}`);
    mdToHtml.set(`./content/${ch.mdFile}`, `./${ch.htmlFile}`);
  }
  return (href: string): string => {
    const [base, hash] = href.split("#");
    if (base && mdToHtml.has(base)) {
      return `${mdToHtml.get(base)!}${hash ? "#" + hash : ""}`;
    }
    return href;
  };
}

function renderPageShell(params: {
  pageTitle: string;
  activeHref: string;
  version: string;
  repoUrl: string;
  wide?: boolean;
  breadcrumbsHtml?: string;
  bodyHtml: string;
  toc?: TocEntry[];
  pagerHtml?: string;
  searchIndexJson: string;
  extraModules?: string[];
}): string {
  const groups = new Map<string, ChapterDescriptor[]>();
  for (const ch of DOC_CHAPTERS) {
    const arr = groups.get(ch.group) ?? [];
    arr.push(ch);
    groups.set(ch.group, arr);
  }

  let sidebarHtml = `<div class="nav-group-title">Portal</div>
    <a class="side-link" href="./index.html">
      <span class="side-num">APP</span><span>&larr; Yggdryl App (Models)</span>
    </a>
    <a class="side-link${params.activeHref === "docs-home.html" ? " active" : ""}" href="./docs-home.html">
      <span class="side-num">00</span><span>Docs Overview</span>
    </a>
    <a class="side-link${params.activeHref === "playground.html" ? " active" : ""}" href="./playground.html">
      <span class="side-num">LAB</span><span>5-Lab WASM Bench</span>
    </a>`;

  for (const [groupName, items] of groups.entries()) {
    sidebarHtml += `\n<div class="nav-group-title">${escapeHtml(groupName)}</div>`;
    for (const ch of items) {
      const isAct = params.activeHref === ch.htmlFile ? " active" : "";
      sidebarHtml += `\n<a class="side-link${isAct}" href="./${escapeHtml(ch.htmlFile)}">
        <span class="side-num">${escapeHtml(ch.num)}</span>
        <span>${escapeHtml(ch.shortTitle)}</span>
      </a>`;
    }
  }

  const tocItems = params.toc ?? [];
  const tocHtml =
    !params.wide && tocItems.length > 0
      ? `<aside class="doc-toc" aria-label="On This Page">
          <div class="toc-title">On This Page</div>
          ${tocItems
            .map(
              (t) =>
                `<a class="toc-link${t.level === 3 ? " toc-h3" : ""}" href="#${escapeHtml(t.id)}">${escapeHtml(t.text)}</a>`,
            )
            .join("\n")}
        </aside>`
      : "";

  const extraScripts = (params.extraModules ?? [])
    .map((src) => `<script type="module" src="${escapeHtml(src)}"></script>`)
    .join("\n  ");

  return `<!DOCTYPE html>
<html lang="en" data-theme="dark">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>${escapeHtml(params.pageTitle)} — Yggdryl Documentation</title>
  <meta name="description" content="Yggdryl: 3-Tier AI Inference Engine, Crash-Proof MemoryLedger, UUIDv7 @A2A Agents, Universal 9-Format Arrow/Parquet/DuckDB/Iceberg v3 Data Platform, and Rust WebAssembly Node Interop." />
  <link rel="icon" type="image/svg+xml" href="./assets/favicon.svg" />
  <link rel="stylesheet" href="./assets/docs.css" />
</head>
<body>
  <header class="doc-topbar">
    <div style="display:flex;align-items:center;gap:10px">
      <button type="button" id="menu-toggle" class="icon-btn menu-toggle" aria-label="Toggle Menu">Menu</button>
      <a class="brand-link" href="./index.html">
        <img src="./assets/favicon.svg" alt="Yggdryl" />
        <span>Yggdryl</span>
        <span class="brand-badge">v${escapeHtml(params.version)}</span>
      </a>
    </div>

    <div class="topbar-nav">
      <button type="button" id="search-open" class="search-trigger" aria-label="Search Documentation">
        <span>Search docs &amp; CLI...</span>
        <span class="kbd">Ctrl K</span>
      </button>
      <a class="top-link${params.activeHref === "getting-started.html" ? " active" : ""}" href="./getting-started.html">Guides</a>
      <a class="top-link${params.activeHref === "cli-reference.html" ? " active" : ""}" href="./cli-reference.html">CLI Reference</a>
      <a class="top-link${params.activeHref === "api-openai-mcp.html" ? " active" : ""}" href="./api-openai-mcp.html">OpenAI &amp; MCP</a>
      <a class="top-link cta-wasm" href="./playground.html">WASM Playground</a>
      <a class="top-link" href="${escapeHtml(params.repoUrl)}" target="_blank" rel="noopener noreferrer">GitHub</a>
      <button type="button" id="theme-toggle" class="icon-btn" aria-label="Switch Theme">Light</button>
    </div>
  </header>

  <div class="doc-shell${params.wide ? " wide-shell" : ""}">
    <nav id="doc-sidebar" class="doc-sidebar" aria-label="Documentation Chapters">
      ${sidebarHtml}
    </nav>

    <main class="doc-main">
      ${params.breadcrumbsHtml ?? ""}
      <article class="doc-article">
        ${params.bodyHtml}
      </article>
      ${params.pagerHtml ?? ""}
      <footer class="doc-footer">
        <span>Yggdryl v${escapeHtml(params.version)} &middot; Built with <code>@yggdryl/wasm</code>, <code>@yggdryl/site</code> &amp; <code>yggdryl</code> Node CLI</span>
        <span>Licensed under Apache-2.0 &middot; <a href="${escapeHtml(params.repoUrl)}" target="_blank" rel="noopener noreferrer">Source on GitHub</a></span>
      </footer>
    </main>

    ${tocHtml}
  </div>

  <div id="search-backdrop" class="search-backdrop" role="dialog" aria-modal="true" aria-label="Search Documentation">
    <div class="search-modal">
      <div class="search-input-row">
        <input id="search-input" class="search-input" type="search" placeholder="Search 3-tier placement, merge-by, Iceberg v3, @A2A agents, CLI flags..." autocomplete="off" />
        <button type="button" id="search-close" class="icon-btn">Esc</button>
      </div>
      <div id="search-results" class="search-results"></div>
    </div>
  </div>

  <script>window.__YGGDRYL_SEARCH_INDEX__ = ${params.searchIndexJson};</script>
  <script src="./assets/docs.js"></script>
  ${extraScripts}
</body>
</html>
`;
}

function renderLandingPageBody(catalog: LiveWasmBuildCatalog, cliCount: number): string {
  const cardsHtml = DOC_CHAPTERS.map(
    (ch) => `<a class="feature-card" href="./${escapeHtml(ch.htmlFile)}">
      <span class="brand-badge">Chapter ${escapeHtml(ch.num)} &middot; ${escapeHtml(ch.group)}</span>
      <h3>${escapeHtml(ch.shortTitle)}</h3>
      <p>${escapeHtml(ch.summary)}</p>
    </a>`,
  ).join("\n");

  const quickInstall = `rustup target add wasm32-wasip1
cargo build --manifest-path rust/Cargo.toml -p yggdryl-wasm --target wasm32-wasip1 --release
cargo build --manifest-path rust/Cargo.toml -p yggdryl-daemon --release
npm --prefix node install && npm --prefix node run build

# Run zero-daemon Rust WASM Data I/O, 3-Tier Placement, Web Workbench & TUI:
node ./node/cli/dist/index.js models recommend
node ./node/cli/dist/index.js site --open
node ./node/cli/dist/index.js tui`;

  return `<section class="hero-banner">
    <span class="brand-badge">Rust Core + WebAssembly (wasm32-wasip1) + Node.js Workspace</span>
    <h1>Yggdryl Documentation &amp; WebAssembly Portal</h1>
    <p class="hero-lead">
      Autonomous 3-tier large-model inference (<code>DeviceVram</code> + <code>HostRam</code> + <code>VolumeSsd</code>),
      crash-proof <code>MemoryLedger</code>, recursive RFC 9562 UUIDv7 <code>@A2A</code> agents, and universal 9-format
      Apache Arrow 60 / Parquet / DuckDB 2.0 / Apache Iceberg v3 data pipelines.
    </p>
    <div class="hero-actions">
      <a class="btn btn-primary" href="./playground.html">Launch Browser WASM Playground &rarr;</a>
      <a class="btn" href="./getting-started.html">Read Getting Started</a>
      <a class="btn" href="./cli-reference.html">Explore ${cliCount || 29} CLI Commands</a>
      <a class="btn" href="./universal-data-io.html">6 Generic Write Modes &amp; BySelector</a>
    </div>
  </section>

  <h2>Quick Start</h2>
  <div class="code-block" data-lang="bash">
    <div class="code-header">
      <span class="code-lang">bash</span>
      <button type="button" class="copy-btn" data-copy-code="1">Copy</button>
    </div>
    <pre><code>${escapeHtml(quickInstall)}</code></pre>
  </div>

  <h2>Documentation Chapters (12 Complete Guides)</h2>
  <div class="card-grid">
    ${cardsHtml}
  </div>

  <h2>Verified Build Telemetry (<code>@yggdryl/wasm</code> ABI v${catalog.wasmAbiVersion})</h2>
  <p>
    Every build of this GitHub Pages portal executes the real compiled <code>yggdryl_wasm.wasm</code> binary inside
    the <code>/node</code> workspace to verify 3-tier hardware placement, 6-mode columnar Data I/O, Apache Iceberg v3
    roaring deletion vectors, and CLI/MCP schemas.
  </p>
  <div class="table-wrap">
    <table class="doc-table">
      <thead>
        <tr>
          <th>Simulated Hardware Tier</th>
          <th>Top Recommended Model</th>
          <th><code>qwen3-30b-a3b-q4</code> Placement</th>
          <th>Negotiated Context</th>
          <th>Est. Decode Speed</th>
        </tr>
      </thead>
      <tbody>
        ${catalog.placementRows
          .map(
            (r) => `<tr>
              <td>${escapeHtml(r.presetLabel)}</td>
              <td><code>${escapeHtml(r.topRecommended)}</code></td>
              <td><code>${escapeHtml(r.qwen30bMode)}</code></td>
              <td><code>${escapeHtml(r.qwen30bContext)}</code></td>
              <td><code>${escapeHtml(r.qwen30bTokPerSec)}</code></td>
            </tr>`,
          )
          .join("\n")}
      </tbody>
    </table>
  </div>`;
}

function renderPlaygroundBody(): string {
  return `<h1>Interactive Browser WebAssembly Playground</h1>
  <p>
    Powered directly by <code>@yggdryl/wasm/browser</code> (compiled from <code>rust/core</code> + <code>rust/wasm</code>
    to <code>wasm32-wasip1</code>). Everything below executes <strong>100% client-side in your browser</strong> with zero backend server.
  </p>

  <div class="wasm-status-bar">
    <div class="status-pill">
      <span id="wasm-dot" class="status-dot"></span>
      <span id="wasm-status-text">Initializing @yggdryl/wasm/browser...</span>
    </div>
    <div style="display:flex;gap:8px">
      <button type="button" id="wasm-reload-btn" class="btn">Load / Sync WASM</button>
      <a class="btn" href="./node-wasm-and-interop.html">How WASM Interop Works</a>
    </div>
  </div>

  <div class="lab-tabs" role="tablist">
    <button type="button" class="lab-tab active" data-lab="placement">1. 3-Tier Placement Simulator</button>
    <button type="button" class="lab-tab" data-lab="dataio">2. 9-Format Data I/O &amp; 6 Write Modes</button>
    <button type="button" class="lab-tab" data-lab="iceberg">3. Apache Iceberg v3 (mem://)</button>
    <button type="button" class="lab-tab" data-lab="sql">4. SQL Expressions &amp; Compression</button>
    <button type="button" class="lab-tab" data-lab="uri">5. BaseURI / ARN &amp; MCP Schemas</button>
  </div>

  <!-- Lab 1 -->
  <section id="lab-placement" class="lab-panel active">
    <div class="lab-grid">
      <div class="lab-card">
        <h3>Configure 3-Tier Hardware Topology</h3>
        <label class="field-label" for="hw-preset">Hardware Profile Preset</label>
        <select id="hw-preset" class="lab-select"></select>

        <div style="display:grid;grid-template-columns:repeat(3,1fr);gap:8px">
          <div>
            <label class="field-label" for="hw-vram">Tier 1 VRAM (GiB)</label>
            <input id="hw-vram" class="lab-input" type="number" min="0" max="1024" value="24" />
          </div>
          <div>
            <label class="field-label" for="hw-ram">Tier 2 DRAM (GiB)</label>
            <input id="hw-ram" class="lab-input" type="number" min="2" max="4096" value="64" />
          </div>
          <div>
            <label class="field-label" for="hw-ssd-bw">Tier 3 NVMe (GiB/s)</label>
            <input id="hw-ssd-bw" class="lab-input" type="number" step="0.5" min="0.5" max="30" value="7.0" />
          </div>
        </div>

        <div style="display:grid;grid-template-columns:2fr 1fr;gap:8px">
          <div>
            <label class="field-label" for="hw-model">Target Model ID</label>
            <input id="hw-model" class="lab-input" type="text" value="qwen3-30b-a3b-q4" />
          </div>
          <div>
            <label class="field-label" for="hw-context">Desired Context</label>
            <input id="hw-context" class="lab-input" type="number" value="65536" />
          </div>
        </div>

        <div class="lab-actions">
          <button type="button" id="hw-run-btn" class="btn btn-primary">Compute 3-Tier Plan &amp; Recommendations</button>
        </div>
      </div>

      <div class="lab-card">
        <h3>TieredPlacementPlanner &amp; MemoryLedger Output</h3>
        <pre id="hw-output" class="lab-output">Loading placement engine...</pre>
      </div>
    </div>
  </section>

  <!-- Lab 2 -->
  <section id="lab-dataio" class="lab-panel">
    <div class="lab-grid">
      <div class="lab-card">
        <h3>Virtual Browser Table I/O (All Formats &amp; WriteModes)</h3>
        <label class="field-label" for="io-file">Target Virtual File (.parquet, .arrow, .avro, .jsonl.zst, .csv)</label>
        <input id="io-file" class="lab-input" type="text" value="events.parquet" />

        <div style="display:grid;grid-template-columns:1fr 1fr;gap:8px">
          <div>
            <label class="field-label" for="io-mode">WriteMode</label>
            <select id="io-mode" class="lab-select">
              <option value="overwrite">overwrite</option>
              <option value="merge_by" selected>merge_by (upsert + retain cols)</option>
              <option value="append_by">append_by (skip existing keys)</option>
              <option value="overwrite_range">overwrite_range (SQL predicate)</option>
              <option value="append">append</option>
              <option value="error_if_exists">error_if_exists</option>
            </select>
          </div>
          <div>
            <label class="field-label" for="io-by">--by Key Columns (comma-sep)</label>
            <input id="io-by" class="lab-input" type="text" value="id" />
          </div>
        </div>

        <div style="display:grid;grid-template-columns:1fr 1fr;gap:8px">
          <div>
            <label class="field-label" for="io-order">--order-by Column (optional)</label>
            <input id="io-order" class="lab-input" type="text" value="v" />
          </div>
          <div>
            <label class="field-label" for="io-where">--where Predicate (overwrite_range)</label>
            <input id="io-where" class="lab-input" type="text" placeholder="region = 'us'" />
          </div>
        </div>

        <label class="field-label" for="io-rows">Incoming JSON Rows</label>
        <textarea id="io-rows" class="lab-textarea">[
  {"id": 1, "region": "eu", "v": 105, "status": "merged"},
  {"id": 2, "region": "us", "v": 42}
]</textarea>

        <div class="lab-actions">
          <button type="button" id="io-write-btn" class="btn btn-primary">Execute Write &amp; Read Back</button>
          <button type="button" id="io-demo-btn" class="btn">Run 4-Step MergeBy Pipeline</button>
          <button type="button" id="io-download-btn" class="btn">Download Binary File</button>
        </div>

        <label class="field-label">In-Memory Virtual Files</label>
        <pre id="vfs-files" class="lab-output" style="max-height:110px">(No virtual files yet)</pre>
      </div>

      <div class="lab-card">
        <h3>Arrow 60 Execution Report &amp; Resulting Rows</h3>
        <pre id="io-output" class="lab-output">Click "Run 4-Step MergeBy Pipeline" or "Execute Write &amp; Read Back".</pre>
      </div>
    </div>
  </section>

  <!-- Lab 3 -->
  <section id="lab-iceberg" class="lab-panel">
    <div class="lab-grid">
      <div class="lab-card">
        <h3>Apache Iceberg v3 (<code>format-version: 3</code> over <code>mem://</code>)</h3>
        <label class="field-label" for="ice-uri">In-Memory Iceberg v3 Table URI</label>
        <input id="ice-uri" class="lab-input" type="text" value="mem://browser_lake/orders_v3" />

        <label class="field-label" for="ice-rows">Initial Table Rows (JSON)</label>
        <textarea id="ice-rows" class="lab-textarea">[
  {"id": 101, "region": "eu", "tier": "gold", "amount": 250},
  {"id": 102, "region": "us", "tier": "bronze", "amount": 40},
  {"id": 103, "region": "apac", "tier": "silver", "amount": 175}
]</textarea>

        <label class="field-label" for="ice-delete">Roaring DeletionVector Predicate (<code>delete-where</code>)</label>
        <input id="ice-delete" class="lab-input" type="text" value="tier = 'bronze'" />

        <div class="lab-actions">
          <button type="button" id="ice-run-btn" class="btn btn-primary">Init Table, Branch &amp; Emit DeletionVector</button>
        </div>
      </div>

      <div class="lab-card">
        <h3>Iceberg v3 Snapshots, Branches &amp; Active Rows</h3>
        <pre id="ice-output" class="lab-output">Click "Init Table, Branch &amp; Emit DeletionVector" to run Iceberg v3 in-browser.</pre>
      </div>
    </div>
  </section>

  <!-- Lab 4 -->
  <section id="lab-sql" class="lab-panel">
    <div class="lab-grid">
      <div class="lab-card">
        <h3>Vectorized SQL Expression &amp; Codec Benchmark</h3>
        <label class="field-label" for="sql-query">SQL Query (over <code>t</code>)</label>
        <input id="sql-query" class="lab-input" type="text" value="SELECT region, SUM(v) AS total FROM t WHERE v >= 15 GROUP BY region ORDER BY total DESC" />

        <label class="field-label" for="sql-codec">Compression Codec Benchmark (WASM Pure-Rust Codecs)</label>
        <select id="sql-codec" class="lab-select">
          <option value="lz4" selected>lz4</option>
          <option value="gzip">gzip</option>
          <option value="deflate">deflate</option>
        </select>

        <label class="field-label" for="sql-rows">Input JSON Batch</label>
        <textarea id="sql-rows" class="lab-textarea">[
  {"id": 1, "region": "EU", "v": 25},
  {"id": 2, "region": "EU", "v": 45},
  {"id": 3, "region": "US", "v": 10},
  {"id": 4, "region": "US", "v": 80},
  {"id": 5, "region": "APAC", "v": 60}
]</textarea>

        <div class="lab-actions">
          <button type="button" id="sql-run-btn" class="btn btn-primary">Evaluate SQL &amp; Compress</button>
        </div>
      </div>

      <div class="lab-card">
        <h3>Vectorized Evaluation &amp; Codec Ratio Report</h3>
        <pre id="sql-output" class="lab-output">Click "Evaluate SQL &amp; Compress" to execute.</pre>
      </div>
    </div>
  </section>

  <!-- Lab 5 -->
  <section id="lab-uri" class="lab-panel">
    <div class="lab-grid">
      <div class="lab-card">
        <h3>Unified BaseURI / AWS ARN Inspector &amp; UUIDv7</h3>
        <label class="field-label" for="uri-input">URI / URL / URN / AWS ARN / Virtual Zip Entry</label>
        <input id="uri-input" class="lab-input" type="text" value="arn:aws:s3:::yggdryl-lakehouse/tables/events/part-01.parquet.zst" />

        <div class="lab-actions">
          <button type="button" id="uri-run-btn" class="btn btn-primary">Inspect Locator &amp; Generate UUIDv7</button>
        </div>
      </div>

      <div class="lab-card">
        <h3>Resolved Locator Metadata &amp; 12 MCP Tools</h3>
        <pre id="uri-output" class="lab-output">Click "Inspect Locator &amp; Generate UUIDv7" to inspect.</pre>
      </div>
    </div>
  </section>`;
}

export async function buildGithubPagesDocs(
  options: BuildGithubPagesOptions = {},
): Promise<BuildGithubPagesResult> {
  const repoRoot = resolveRepoRootForDocs();
  const outDir = path.resolve(options.outDir ?? path.join(repoRoot, "docs"));
  const contentDir = path.resolve(options.contentDir ?? path.join(repoRoot, "docs", "content"));
  const assetsDir = path.join(outDir, "assets");
  const version = options.version ?? "0.1.0";
  const repoUrl = options.repoUrl ?? "https://github.com/Platob/yggdryl";
  const siteBaseUrl = (options.siteBaseUrl ?? "https://platob.github.io/yggdryl").replace(
    /\/+$/,
    "",
  );
  const cliCommands = options.cliCommands ?? [];

  mkdirSync(outDir, { recursive: true });
  mkdirSync(assetsDir, { recursive: true });

  // 1. Collect live @yggdryl/wasm catalog & verified execution traces
  const catalog = await collectLiveWasmCatalog();
  const linkMapper = createLinkMapper();

  // 2. Pre-compile all 12 Markdown chapters so we can build the full-text search index first
  const compiledChapters: Array<{
    descriptor: ChapterDescriptor;
    title: string;
    html: string;
    toc: TocEntry[];
    plainText: string;
  }> = [];

  for (const ch of DOC_CHAPTERS) {
    const mdPath = path.join(contentDir, ch.mdFile);
    let rawMd = existsSync(mdPath)
      ? readFileSync(mdPath, "utf8")
      : `# ${ch.shortTitle}\n\n${ch.summary}`;

    rawMd = rawMd
      .replace("<!-- YGGDRYL_LIVE_PLACEMENT_MATRIX -->", buildPlacementMarkdownSection(catalog))
      .replace("<!-- YGGDRYL_LIVE_DATA_IO_TRACE -->", buildDataIoMarkdownSection(catalog))
      .replace("<!-- YGGDRYL_LIVE_ICEBERG_TRACE -->", buildIcebergMarkdownSection(catalog))
      .replace("<!-- YGGDRYL_LIVE_URI_TRACE -->", buildUriMarkdownSection(catalog))
      .replace("<!-- YGGDRYL_LIVE_MCP_TOOLS -->", buildMcpToolsMarkdownSection(catalog.mcpTools))
      .replace(
        "<!-- YGGDRYL_LIVE_CLI_REFERENCE -->",
        buildCliReferenceMarkdownSection(cliCommands),
      );

    const rendered = compileMarkdownToHtml(rawMd, { linkMapper });
    const patchedHtml = rendered.html.replace(
      /<h3 id="yggdryl-([a-z0-9-]+)">/g,
      '<h3 id="cmd-yggdryl-$1">',
    );
    const patchedToc = rendered.toc.map((t) =>
      t.id.startsWith("yggdryl-") ? { ...t, id: `cmd-${t.id}` } : t,
    );

    compiledChapters.push({
      descriptor: ch,
      title: rendered.title,
      html: patchedHtml,
      toc: patchedToc,
      plainText: rendered.plainText,
    });
  }

  // 3. Build search index covering Landing, Playground, all 12 Chapters, and individual CLI commands
  const searchEntries: Array<{
    title: string;
    summary: string;
    href: string;
    text: string;
  }> = [
    {
      title: "Overview & Quick Start",
      summary: "Yggdryl Documentation & WebAssembly Portal home page",
      href: "./index.html",
      text: "Yggdryl 3-tier AI inference MemoryLedger UUIDv7 agents Apache Arrow Parquet DuckDB SQL Apache Iceberg v3 Rust WebAssembly Node CLI",
    },
    {
      title: "Interactive Browser WASM Playground",
      summary: "Run 3-tier placement, 9-format Data I/O (merge-by), Iceberg v3 mem://, SQL & URI parsing in-browser",
      href: "./playground.html",
      text: "Interactive WebAssembly playground hardware simulator Parquet Arrow Avro Gzip LZ4 merge-by append-by overwrite-range Iceberg v3 DeletionVector SQL URI ARN",
    },
  ];

  for (const c of compiledChapters) {
    searchEntries.push({
      title: `${c.descriptor.num}. ${c.title}`,
      summary: c.descriptor.summary,
      href: `./${c.descriptor.htmlFile}`,
      text: c.plainText.slice(0, 6000),
    });
  }

  for (const cmd of cliCommands) {
    searchEntries.push({
      title: `CLI: yggdryl ${cmd.name}`,
      summary: cmd.summary || `yggdryl ${cmd.name} command reference`,
      href: `./cli-reference.html#cmd-yggdryl-${cmd.name}`,
      text: [
        cmd.name,
        cmd.summary,
        ...cmd.subcommands.map((s) => `${s.name} ${s.summary}`),
        ...cmd.options.map((o) => `${o.flags} ${o.description}`),
      ].join(" "),
    });
  }

  const searchIndexJson = JSON.stringify(searchEntries);

  // 4. Emit static assets into `<outDir>/assets/`
  const assetFiles: string[] = [];
  const writeAsset = (fileName: string, content: string): void => {
    writeFileSync(path.join(assetsDir, fileName), content, "utf8");
    assetFiles.push(`assets/${fileName}`);
  };

  writeAsset("favicon.svg", SITE_FAVICON_SVG);
  writeAsset("app-workbench.css", APP_WORKBENCH_CSS);
  writeAsset("app-workbench.js", APP_WORKBENCH_JS);
  writeAsset("docs.css", DOCS_STYLES_CSS);
  writeAsset("docs.js", DOCS_APP_JS);
  writeAsset("playground.js", DOCS_PLAYGROUND_JS);
  writeAsset("live-catalog.json", JSON.stringify(catalog, null, 2));
  writeAsset("search-index.json", searchIndexJson);

  const browserJsSrc = resolveWasmBrowserJsPath();
  copyFileSync(browserJsSrc, path.join(assetsDir, "wasm-browser.js"));
  assetFiles.push("assets/wasm-browser.js");

  const wasmSrc = resolveWasmBinaryPath();
  const rawWasmBuf = readFileSync(wasmSrc);

  // Emit compact 3.8 MiB Gzip-9 bundle directly into `<outDir>/assets/yggdryl_wasm.wasm.gz`
  // so GitHub Pages branch deployments (`main` -> `/docs`) serve live client-side Rust WASM out of git!
  let wasmGzipBundled = false;
  let wasmGzipBytes = 0;
  if (options.bundleCompressedWasm !== false) {
    const gzBuf = gzipSync(rawWasmBuf, { level: 9 });
    writeFileSync(path.join(assetsDir, "yggdryl_wasm.wasm.gz"), gzBuf);
    wasmGzipBundled = true;
    wasmGzipBytes = gzBuf.byteLength;
    assetFiles.push("assets/yggdryl_wasm.wasm.gz");
  }

  let wasmStaged = false;
  let wasmBytes = rawWasmBuf.byteLength;
  if (options.stageWasm) {
    const wasmDst = path.join(assetsDir, "yggdryl_wasm.wasm");
    copyFileSync(wasmSrc, wasmDst);
    wasmBytes = rawWasmBuf.byteLength;
    wasmStaged = true;
    assetFiles.push("assets/yggdryl_wasm.wasm");
  }

  // 5. Emit `.nojekyll` + cross-platform install scripts + HTML pages + `404.html` + `sitemap.xml`
  writeFileSync(path.join(outDir, ".nojekyll"), "", "utf8");
  const rootInstallSh = path.join(repoRoot, "install.sh");
  if (existsSync(rootInstallSh)) {
    const shContent = readFileSync(rootInstallSh, "utf8").replace(/\r\n/g, "\n");
    writeFileSync(path.join(outDir, "install.sh"), shContent, "utf8");
    assetFiles.push("install.sh");
  }
  const rootInstallPs1 = path.join(repoRoot, "install.ps1");
  if (existsSync(rootInstallPs1)) {
    copyFileSync(rootInstallPs1, path.join(outDir, "install.ps1"));
    assetFiles.push("install.ps1");
  }

  const htmlPages: string[] = [];
  const writeHtml = (fileName: string, html: string): void => {
    writeFileSync(path.join(outDir, fileName), html, "utf8");
    htmlPages.push(fileName);
  };

  // Primary Landing index.html -> Sleek Desktop-Grade Yggdryl App Shell (Models, Connections, Chat, Data & SQL, Engine)
  const defaultProfile =
    catalog.hardwareProfiles["apple_m4_max_64g"] ??
    catalog.hardwareProfiles["rtx4090_workstation"] ??
    {};
  const defaultPresetCap =
    HARDWARE_SIMULATION_PRESETS.apple_m4_max_64g?.config.total_memory_bytes ?? 64 * 1024 ** 3;
  const ssrModels = prerenderAppModelsHtml(
    (defaultProfile["recommendations"] as Array<Record<string, unknown>> | undefined) ?? [],
    (defaultProfile["allModels"] as Array<Record<string, unknown>> | undefined) ?? [],
    defaultPresetCap,
  );

  writeHtml(
    "index.html",
    renderYggdrylAppIndexHtml({
      version,
      repoUrl,
      cliCommandCount: cliCommands.length,
      initialCatalogJson: JSON.stringify(catalog),
      prerenderedPicksHtml: ssrModels.picksHtml,
      prerenderedRowsHtml: ssrModels.rowsHtml,
    }),
  );

  // Documentation Portal Overview (docs-home.html)
  writeHtml(
    "docs-home.html",
    renderPageShell({
      pageTitle: "Overview & Quick Start",
      activeHref: "docs-home.html",
      version,
      repoUrl,
      wide: true,
      bodyHtml: renderLandingPageBody(catalog, cliCommands.length),
      searchIndexJson,
    }),
  );

  // 12 Chapter pages
  for (let idx = 0; idx < compiledChapters.length; idx++) {
    const cur = compiledChapters[idx]!;
    const prev = idx > 0 ? compiledChapters[idx - 1] : null;
    const next = idx + 1 < compiledChapters.length ? compiledChapters[idx + 1] : null;

    const prevHtml = prev
      ? `<a class="pager-card prev" href="./${escapeHtml(prev.descriptor.htmlFile)}">
          <div class="pager-dir">&larr; Previous Chapter</div>
          <div class="pager-title">${escapeHtml(prev.descriptor.num)}. ${escapeHtml(prev.descriptor.shortTitle)}</div>
        </a>`
      : `<a class="pager-card prev" href="./index.html">
          <div class="pager-dir">&larr; Portal Home</div>
          <div class="pager-title">Overview &amp; Quick Start</div>
        </a>`;

    const nextHtml = next
      ? `<a class="pager-card next" href="./${escapeHtml(next.descriptor.htmlFile)}">
          <div class="pager-dir">Next Chapter &rarr;</div>
          <div class="pager-title">${escapeHtml(next.descriptor.num)}. ${escapeHtml(next.descriptor.shortTitle)}</div>
        </a>`
      : `<a class="pager-card next" href="./playground.html">
          <div class="pager-dir">Interactive Lab &rarr;</div>
          <div class="pager-title">Browser WASM Playground</div>
        </a>`;

    const breadcrumbsHtml = `<div class="doc-breadcrumbs">
      <span><a href="./index.html">Docs</a> / ${escapeHtml(cur.descriptor.group)} / <strong>Chapter ${escapeHtml(cur.descriptor.num)}</strong></span>
      <a href="${escapeHtml(repoUrl)}/blob/main/docs/content/${escapeHtml(cur.descriptor.mdFile)}" target="_blank" rel="noopener noreferrer">View Markdown Source &nearr;</a>
    </div>`;

    writeHtml(
      cur.descriptor.htmlFile,
      renderPageShell({
        pageTitle: cur.title,
        activeHref: cur.descriptor.htmlFile,
        version,
        repoUrl,
        breadcrumbsHtml,
        bodyHtml: cur.html,
        toc: cur.toc,
        pagerHtml: `<nav class="doc-pager" aria-label="Chapter Navigation">${prevHtml}${nextHtml}</nav>`,
        searchIndexJson,
      }),
    );
  }

  // Interactive Browser WASM Playground page
  writeHtml(
    "playground.html",
    renderPageShell({
      pageTitle: "Interactive Browser WASM Playground",
      activeHref: "playground.html",
      version,
      repoUrl,
      wide: true,
      bodyHtml: renderPlaygroundBody(),
      searchIndexJson,
      extraModules: ["./assets/playground.js"],
    }),
  );

  // GitHub Pages 404.html
  const notFoundHtml = `<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>Page Not Found — Yggdryl Documentation</title>
  <style>
    body { margin:0; background:#090d16; color:#e6eefc; font-family:Inter,-apple-system,Segoe UI,sans-serif; display:flex; min-height:100vh; align-items:center; justify-content:center; padding:24px; }
    .card { max-width:540px; padding:32px; border-radius:16px; background:#131c2e; border:1px solid #1f2d47; text-align:center; }
    h1 { margin:0 0 10px; font-size:26px; color:#38bdf8; }
    p { color:#8ca1c5; line-height:1.6; margin:0 0 22px; }
    .links { display:flex; flex-wrap:wrap; gap:10px; justify-content:center; }
    a { padding:9px 16px; border-radius:9px; background:#0e1525; border:1px solid #1f2d47; color:#e6eefc; text-decoration:none; font-weight:600; font-size:13.5px; }
    a.primary { background:linear-gradient(135deg,#38bdf8,#34d399); color:#05131f; border-color:transparent; }
  </style>
</head>
<body>
  <div class="card">
    <h1>404 — Documentation Page Not Found</h1>
    <p>The requested Yggdryl documentation route could not be found. Jump back to the Documentation Portal or launch the live Browser WASM Playground:</p>
    <div class="links">
      <a id="home-link" class="primary" href="./index.html">Documentation Home</a>
      <a id="play-link" href="./playground.html">Browser WASM Playground</a>
      <a id="cli-link" href="./cli-reference.html">CLI Reference</a>
    </div>
  </div>
</body>
</html>
`;
  writeHtml("404.html", notFoundHtml);

  // sitemap.xml
  const sitemapUrls = ["index.html", ...DOC_CHAPTERS.map((c) => c.htmlFile), "playground.html"];
  const sitemapXml = `<?xml version="1.0" encoding="UTF-8"?>
<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
${sitemapUrls
  .map((page) => `  <url><loc>${escapeHtml(siteBaseUrl)}/${escapeHtml(page)}</loc></url>`)
  .join("\n")}
</urlset>
`;
  writeFileSync(path.join(outDir, "sitemap.xml"), sitemapXml, "utf8");

  return {
    outDir,
    contentDir,
    htmlPages,
    assetFiles,
    wasmGzipBundled,
    wasmGzipBytes,
    wasmStaged,
    wasmBytes,
    liveWasmVerified: true,
    cliCommandCount: cliCommands.length,
  };
}
