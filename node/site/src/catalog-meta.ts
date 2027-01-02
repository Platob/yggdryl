/**
 * Pure Universal Documentation Chapter & Built-In MCP Tool Metadata (`@yggdryl/site/universal`).
 *
 * Contains ZERO `node:*` imports, ZERO `Buffer`, and ZERO `process` references so static
 * browser UIs and Node.js builders can share identical catalog schemas.
 */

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

export interface ChapterDescriptor {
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
    shortTitle: "Universal 10-Format Data I/O",
    summary: "Parquet, Arrow IPC, Iceberg v3, DRAM, Avro, Excel (.xlsx), JSON, JSONL, CSV, TSV + yggdryl fs/table & 6 WriteModes.",
  },
  {
    num: "07",
    group: "Data Lakehouse & SQL",
    mdFile: "07-duckdb-sql-and-expressions.md",
    htmlFile: "duckdb-sql-and-expressions.html",
    shortTitle: "DuckDB 2.0 SQL & Expressions",
    summary: "Yggdryl DuckDB extension install/load, URI-native SQL & MERGE INTO / WRITE INTO DML, and vectorized BaseExpression AST.",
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
    shortTitle: "URI / URN, AWS IAM/SSO/Bedrock",
    summary: "BaseURI <65 KB Headers, HTTP Arrow IPC, AWS IAM CRUD, SSO PKCE login, 0-HEAD S3 / S3 Tables, and Bedrock & SageMaker.",
  },
  {
    num: "10",
    group: "Storage, Interop & APIs",
    mdFile: "10-node-wasm-and-interop.md",
    htmlFile: "node-wasm-and-interop.html",
    shortTitle: "Universal JS & WASM Interop",
    summary: "@yggdryl/wasm/universal, @yggdryl/wasm/browser, @yggdryl/site/universal, pure-JS WASI preview1, and 19 C-ABI exports.",
  },
  {
    num: "11",
    group: "Storage, Interop & APIs",
    mdFile: "11-cli-tui-and-site-reference.md",
    htmlFile: "cli-reference.html",
    shortTitle: "CLI, TUI & Site Reference",
    summary: "Complete auto-generated CLI reference (yggdryl fs, table, aws iam/sso/bedrock), 6-section TUI, and Web Workbench.",
  },
  {
    num: "12",
    group: "Storage, Interop & APIs",
    mdFile: "12-api-openai-mcp-and-connections.md",
    htmlFile: "api-openai-mcp.html",
    shortTitle: "OpenAI /v1, MCP Guide & Harnesses",
    summary: "End-to-end Yggdryl MCP guide (stdio & HTTP /mcp), 12 MCP tools/resources/prompts, JSON-RPC payloads, and 1-command connections.",
  },
];

export const BUILTIN_MCP_TOOLS: readonly MpcToolSpec[] = [
  {
    name: "yggdryl_sql",
    description:
      "Execute DuckDB 2.0 + Yggdryl Extension URI-native SQL & DML (SELECT, JOIN, MERGE INTO, WRITE INTO, yggdryl_scan, yggdryl_iceberg, yggdryl_ls, yggdryl_glob, yggdryl_xxh3_64, yggdryl_xxh3_128, yggdryl_uuid_v7, yggdryl_uuid_event) over any URI or Iceberg v3 table.",
    keyParameters: ["query", "bindings?", "output_uri?", "mode?", "by?"],
  },
  {
    name: "yggdryl_data_read",
    description:
      "Stream rows from any of Yggdryl's 10 tabular formats (.parquet, .arrow, .avro, .xlsx/.xlsm#Sheet, .jsonl, .json, .csv, .tsv, .gz/.zst/.lz4, .zip#entry, folder, mem://, iceberg://) with 3-pass column resolution, SQL filter pushdown, and BySelector deduplication.",
    keyParameters: ["uri", "sheet?", "select?", "where?", "by?", "order_by?", "keep?", "limit?"],
  },
  {
    name: "yggdryl_data_write",
    description:
      "Write JSON rows into any of Yggdryl's 10 table formats (including Excel .xlsx sheets) using append, overwrite, overwrite_range, append_by, merge_by, or error_if_exists with <65 KB Arrow metadata compaction and UTF-8/CP-1252 sanitization.",
    keyParameters: ["uri", "rows", "sheet?", "mode?", "by?", "order_by?", "keep?", "where?"],
  },
  {
    name: "yggdryl_data_convert",
    description:
      "Stream-convert or upsert any source table URI into any destination format (Parquet, Arrow, Iceberg v3, Avro, Excel .xlsx, JSONL, CSV, TSV), compression codec, or .zip#entry using all 6 WriteModes.",
    keyParameters: ["src_uri", "dst_uri", "sheet?", "mode?", "by?", "compression?"],
  },
  {
    name: "yggdryl_uri_inspect",
    description:
      "Parse and inspect any URI, URL, URN, AWS ARN, or local path: returns canonical locator, scheme, <65 KB Headers, MediaType<MimeType, MimeType>, chained codecs, inferred Arrow Schema, and optional ls/glob listing.",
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
      "Rank, plan, list, or inspect local 3-tier models (DeviceVram, HostRam, VolumeSsd) and live discovered AWS Bedrock & SageMaker models, including negotiated context, KV precision, and .gguf/.safetensors headers.",
    keyParameters: ["action", "model?", "provider?", "context?", "limit?"],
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
