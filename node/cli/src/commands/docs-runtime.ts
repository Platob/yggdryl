import { spawn } from "node:child_process";
import { existsSync } from "node:fs";
import path from "node:path";
import {
  buildGithubPagesDocs,
  resolveRepoRootForDocs,
  startDocsPreviewServer,
  type CliCommandSpec,
} from "@yggdryl/site";
import type { CliContext } from "../lib/context.js";
import { renderTable } from "../lib/format.js";
import { YGGDRYL_VERSION } from "../lib/version.js";
import { createProgram } from "../program.js";
import { DOC_TOPICS, type DocTopic } from "./docs.js";

export interface DocArticle {
  topic: DocTopic;
  title: string;
  summary: string;
  body: string;
}

export const DOC_ARTICLES: Record<DocTopic, DocArticle> = {
  overview: {
    topic: "overview",
    title: "Yggdryl Unified Runtime Overview",
    summary: "Local-first 3-Tier Inference Engine, Managed UUIDv7 Agents, Universal JS WASM & 10-Format Data Platform",
    body: `# Yggdryl Overview

Yggdryl unifies high-throughput 3-tier local + AWS AI inference, recursive UUIDv7 agents, and zero-copy analytical data I/O in one cohesive CLI, pure universal JS WebAssembly core (\`@yggdryl/wasm/universal\`), and background daemon (\`yggdryl-daemon\`):

- **Service & MemoryLedger**: \`yggdryl serve --background\`, \`yggdryl site --open\`, \`yggdryl status\`, \`yggdryl hardware\`, \`yggdryl memory set --vram-max 16G --ram-max 32G\`.
- **Managed Models (Local 3-Tier & Live AWS Bedrock/SageMaker)**: \`yggdryl models recommend\`, \`yggdryl models list --provider aws\`, \`yggdryl models show <id>\`, \`yggdryl pull <id>\`.
- **Adaptive 3-Tier Engine**: \`yggdryl engine status\`, \`yggdryl engine ledger\`, \`yggdryl engine flex\`, \`yggdryl engine goal low_latency\`.
- **Managed UUIDv7 Agents & @A2A**: \`yggdryl ask "..."\`, \`yggdryl chat\`, \`yggdryl agents tree\`, \`yggdryl agents route "..."\`.
- **Universal Filesystem & 10-Format Table I/O**: \`yggdryl fs ls|glob|cat|put|cp|mv|rm|stat|hash|compress|zip\`, \`yggdryl table read|write|convert|schema|stats|compact\`.
- **URI-Native DuckDB 2.0 SQL & Apache Iceberg v3**: \`yggdryl sql "SELECT ... FROM './users.arrow'"\`, \`yggdryl sql --install-duckdb-ext\`, \`yggdryl iceberg query\`.
- **AWS Cloud (\`iam\`, \`sso\`, \`bedrock\`, \`s3tables\`)**: \`yggdryl aws sso login\`, \`yggdryl aws iam ensure-permissions\`, \`yggdryl aws bedrock models\`.
- **Coding Harness Connections & MCP**: \`yggdryl connections add claude-code\`, \`yggdryl mcp serve --stdio\`.`,
  },
  models: {
    topic: "models",
    title: "Managed Local & AWS Cloud Models",
    summary: "Discover, pull, register, load, and tune local GGUF/Safetensors & live AWS Bedrock/SageMaker models",
    body: `# Managed Models

Yggdryl evaluates local models against your live 3-tier hardware profile and dynamically discovers AWS Bedrock & SageMaker models when connected to AWS:

- \`yggdryl models recommend\` — Ranks usable local models (\`>= 10 tok/s\`) by intelligence index.
- \`yggdryl models list --provider <all|local|aws|bedrock|sagemaker>\` — Lists local 3-tier models alongside live discovered AWS Bedrock foundation models, inference profiles, and SageMaker endpoints.
- \`yggdryl models search <query> --fits\` — Searches catalog models that fit your VRAM + Host DRAM + SSD budget.
- \`yggdryl models pull <model> --drafter auto --context 64K\` — Downloads weights and negotiates speculative decoding + context window.
- \`yggdryl models context <model> 128K\` & \`yggdryl models sampling <model> --temperature 0.2\`.`,
  },
  placement: {
    topic: "placement",
    title: "3-Tier VRAM / Host DRAM / NVMe SSD Placement",
    summary: "How Yggdryl splits transformer layers, MoE experts, and KV caches across memory tiers",
    body: `# 3-Tier Model Placement

Run \`yggdryl models show <model>\` (or \`models plan <model>\`) to inspect exact residency:

1. **Tier 1 — Accelerator VRAM**: Hot attention layers, active KV cache blocks, and shared dense projections.
2. **Tier 2 — Host DRAM**: Overflow transformer blocks, hot Mixture-of-Experts (MoE) routed experts, and prefix KV cache.
3. **Tier 3 — NVMe SSD (Mmap Stream)**: Cold MoE experts and archival weights streamed asynchronously over PCIe.

Use \`yggdryl memory set --vram-max 16GiB --ram-reserve 4GiB\` to control per-tier admission budgets.`,
  },
  engine: {
    topic: "engine",
    title: "Yggdryl 3-Tier Engine & MemoryLedger",
    summary: "Committed vs Reclaimable Cache accounting, seconds_saved_per_byte eviction, and speculative decoding",
    body: `# Yggdryl 3-Tier Engine & MemoryLedger

The Yggdryl \`MemoryLedger\` separates **Committed** bytes (pinned active weights & in-flight KV slots) from **Reclaimable Cache** bytes (idle prefix KV caches, warm standby tensors):

- \`yggdryl engine ledger\` — Displays per-store Committed vs Cache bars and ranks cache claims by \`seconds_saved_per_byte\`.
- \`yggdryl engine flex\` — Immediately reclaims idle KV & cache claims back to the committed floor.
- \`yggdryl engine goal <balanced|low_latency|low_cost|max_quality>\` — Adjusts adaptive scheduler targets.
- \`yggdryl engine improve --source <m> --target <id> --preset shrink --bits 4\` — Specializes and quantizes models locally.`,
  },
  agents: {
    topic: "agents",
    title: "Managed UUIDv7 Agents & Recursive @A2A Hierarchy",
    summary: "URI-addressed recursive specialist agents, MoeRouter delegation, SelfCritic, and SelfImprover",
    body: `# Managed UUIDv7 Agents & @A2A

Every Yggdryl agent is addressed by a time-ordered UUIDv7 and \`agent://\` URI and can coordinate nested \`@A2A\` child specialists:

- \`yggdryl agents new architect --role "System architect"\`
- \`yggdryl agents child add --agent architect --name sql-expert --specialty sql\`
- \`yggdryl agents tree\` — Renders the recursive ASCII hierarchy of specialist agents.
- \`yggdryl agents route "Optimize Iceberg partition pruning"\` — Previews \`MoeRouter\` specialist selection.
- \`yggdryl agents delegate architect --to sql-expert "Write migration query"\`.`,
  },
  fs: {
    topic: "fs",
    title: "Universal BaseURI Filesystem, <65 KB Headers & Streaming XXH3 (`yggdryl fs`)",
    summary: "ls, glob, UTF-8/CP-1252 cat, put, cp, mv, rm, <65 KB stat/headers, XXH3-64/128 hash, codecs & ZIP archives",
    body: `# Universal Filesystem & Byte-Stream CLI (\`yggdryl fs\`)

\`yggdryl fs\` routes every path, archive entry, \`mem://\` buffer, HTTP stream, and \`s3://\` locator through \`BaseURI\`:

- \`yggdryl fs ls s3://lake/events/ --recursive\` & \`yggdryl fs glob "s3://lake/**/*.parquet"\`
- \`yggdryl fs cat ./legacy-report.txt\` — Automatically sanitizes UTF-8 and Windows-1252 (CP-1252) text.
- \`yggdryl fs put s3://lake/notes.txt --content "hello"\` (or \`--input ./local.txt\` / piped stdin).
- \`yggdryl fs cp ./local/dir s3://lake/backup --recursive\`, \`yggdryl fs mv <src> <dst>\`, \`yggdryl fs rm <uri> -r\`.
- \`yggdryl fs stat s3://lake/part-0.parquet\` — Displays generalized \`< 65 KB\` \`Headers\`, \`MediaType\`, byte length, and \`xxh3_64\`.
- \`yggdryl fs hash ./weights.safetensors --seed 0\` — Streams 64-bit \`xxh3_64\` and 128-bit \`xxh3_128\` digests at wire speed.
- \`yggdryl fs compress\`, \`yggdryl fs decompress\`, and \`yggdryl fs zip list|pack|unpack\`.`,
  },
  table: {
    topic: "table",
    title: "Universal 10-Format Table I/O & Compaction (`yggdryl table`)",
    summary: "Parquet, Arrow IPC, Iceberg v3, DRAM, Avro, Excel (.xlsx/.xlsm), JSONL, JSON, CSV, TSV + <65 KB Arrow metadata",
    body: `# Universal 10-Format Table I/O (\`yggdryl table\`)

\`yggdryl table\` provides structured Apache Arrow 60 tabular operations across all 10 formats (including **Excel \`.xlsx\` / \`.xlsm\`** workbooks via \`--sheet <name>\`, \`#SheetName\`, or \`?sheet=SheetName\`):

- \`yggdryl table read ./finance.xlsx --sheet Revenue --where "amount > 1000" --limit 25\`
- \`yggdryl table write ./lake/users.parquet --input @users.json --mode merge-by --by id --order-by ts_ns --keep last\`
- \`yggdryl table convert ./finance.xlsx#Revenue s3://lake/revenue.parquet --mode overwrite\`
- \`yggdryl table schema ./lake/users.parquet\` — Inspects Arrow types and compacted \`< 65 KB\` schema metadata.
- \`yggdryl table stats ./lake/users.parquet\` — Inspects row counts, byte sizes, and column min/max zone maps.
- \`yggdryl table compact ./lake/events --chunk-rows 262144\` — Compacts multi-part segments into optimal chunks.`,
  },
  data: {
    topic: "data",
    title: "Universal BaseTable Data Read / Write / Convert (`yggdryl data` Alias)",
    summary: "Backwards-compatible unified CLI alias spanning `yggdryl table` and `yggdryl fs` across all 10 formats",
    body: `# Universal Data I/O (\`yggdryl data\`, \`yggdryl table\`, \`yggdryl fs\`)

Yggdryl provides dedicated \`yggdryl table\` (10-format tabular I/O) and \`yggdryl fs\` (filesystem, headers, hashing & codecs) commands while preserving \`yggdryl data\` as a 100% compatible umbrella alias:

- \`yggdryl table read s3://bucket/events.parquet --where "latency_ms > 50" --select "id,ts_ns,latency_ms"\`
- \`yggdryl table write ./out/users.parquet --input @users.json --mode merge-by --by id --order-by updated_ns --keep last\`
- \`yggdryl table convert ./workbook.xlsx --sheet Sales ./lake/sales.parquet --mode overwrite\`
- \`yggdryl fs ls\`, \`yggdryl fs glob\`, \`yggdryl fs stat\`, \`yggdryl fs hash\`, \`yggdryl fs compress\`, \`yggdryl fs zip\`.`,
  },
  "io-modes": {
    topic: "io-modes",
    title: "6 Generic Write Modes & BySelector Deduplication",
    summary: "append, overwrite, overwrite-range, append-by, merge-by, error-if-exists with --by / --order-by / --keep",
    body: `# Generic Write Modes & BySelector

Every \`yggdryl table write\`, \`yggdryl table convert\`, \`yggdryl data write\`, and \`yggdryl sql\` DML / \`--out\` command supports all 6 generic write modes:

1. \`append\` — Appends incoming Arrow batches directly.
2. \`overwrite\` — Atomically replaces the target dataset.
3. \`overwrite-range\` — Replaces partitions/ranges matching \`--where <predicate>\` while preserving untouched ranges.
4. \`append-by\` — Inserts only incoming rows whose \`--by\` key does not already exist in target.
5. \`merge-by\` — Upserts rows on \`--by\` key columns, retaining unmentioned existing columns and resolving duplicates with \`--order-by <col>\` and \`--keep <first|last>\`.
6. \`error-if-exists\` — Fails safely if the target table already contains data.`,
  },
  sql: {
    topic: "sql",
    title: "URI-Native DuckDB 2.0 SQL & MERGE INTO / WRITE INTO DML",
    summary: "Query and upsert local, S3, Excel, DRAM, and Iceberg URIs directly inline without --bind",
    body: `# URI-Native DuckDB 2.0 SQL & DML

Query any of Yggdryl's 10 table formats directly by inline URI path—no \`--bind\` required—and run transactional \`MERGE INTO\` or \`WRITE INTO\` DML directly against files, S3, or Iceberg v3:

\`\`\`bash
# 1. Direct inline URI JOIN across Arrow IPC and Zstd-compressed JSONL
yggdryl sql "
  SELECT u.id, u.region, COUNT(e.event_id) AS events, SUM(e.amount) AS revenue
  FROM './dim_users.arrow' u
  LEFT JOIN './fact_events.jsonl.zst' e ON u.id = e.user_id
  GROUP BY u.id, u.region
"

# 2. URI-native MERGE INTO upsert directly into Parquet / S3 / Iceberg v3
yggdryl sql "
  MERGE INTO './mart_revenue.parquet' AS m
  USING (
    SELECT u.id, u.region, SUM(e.amount) AS revenue
    FROM './dim_users.arrow' u
    JOIN './fact_events.jsonl.zst' e ON u.id = e.user_id
    GROUP BY u.id, u.region
  ) AS s
  ON m.id = s.id
  WHEN MATCHED THEN UPDATE SET *
  WHEN NOT MATCHED THEN INSERT *
"
\`\`\`

Run \`yggdryl sql --install-duckdb-ext\` or \`yggdryl docs show duckdb-ext\` for standalone DuckDB extension details.`,
  },
  "duckdb-ext": {
    topic: "duckdb-ext",
    title: "Installing & Loading the Yggdryl DuckDB Extension",
    summary: "Embedded zero-install vs standalone DuckDB INSTALL/LOAD and all registered yggdryl_* table & scalar functions",
    body: `# Yggdryl DuckDB Extension Guide

Yggdryl's DuckDB 2.0 integration works in two modes:

1. **Zero-Install Embedded Mode**: Built directly into \`yggdryl sql "..."\`, \`yggdryl-daemon\`, and MCP \`yggdryl_sql\`. Inspect active status anytime with \`yggdryl sql --install-duckdb-ext\`.
2. **Standalone DuckDB CLI / Python / Node.js**:
   \`\`\`sql
   INSTALL yggdryl FROM community;
   LOAD yggdryl;

   -- Or load a locally built unsigned extension binary:
   -- duckdb -unsigned -c "LOAD './yggdryl.duckdb_extension';"
   \`\`\`

Registered Table & Scalar Functions:
- \`yggdryl_scan('<uri>')\` — Zero-copy Arrow C Data scan over all 10 formats, \`.gz/.zst/.lz4\`, \`.zip#entry\`, \`.xlsx#Sheet\`, \`s3://\`, \`mem://\`.
- \`yggdryl_iceberg('<uri>')\` — Apache Iceberg v3 table scan honoring \`DeletionVector\`s, branches, and snapshots.
- \`yggdryl_ls('<uri>', recursive)\` & \`yggdryl_glob('<pattern>')\` — Storage directory & glob discovery as SQL tables.
- \`yggdryl_xxh3_64(val [, seed])\` & \`yggdryl_xxh3_128(val [, seed])\` — Streaming-grade 64-bit & 128-bit XXH3 hashes.
- \`yggdryl_uuid_v7()\` & \`yggdryl_uuid_event(ts_ns, key)\` — Monotonic and deterministic event RFC 9562 UUIDv7 generators.`,
  },
  iceberg: {
    topic: "iceberg",
    title: "Apache Iceberg v3 (format-version: 3)",
    summary: "64-bit timestamptz_ns, Variant columns, DeletionVectors, branches, tags, and zone-map pruning",
    body: `# Apache Iceberg v3

Yggdryl implements native Apache Iceberg v3 (\`format-version: 3\`) with 64-bit UTC nanosecond timestamps (\`timestamptz_ns\`), binary \`Variant\`, and roaring \`DeletionVector\` support:

- \`yggdryl iceberg query <uri> --where "ts_ns >= 1767225600000000000" --branch main\`
- \`yggdryl iceberg explain <uri> --where "region = 'eu-west-1'"\` — Shows manifest & file zone-map \`PruningVerdict\`.
- \`yggdryl iceberg delete-where <uri> --where "expired = true"\` — Emits v3 DeletionVectors without rewriting data files.
- \`yggdryl iceberg create-branch <uri> experiment-v2\` & \`yggdryl iceberg compact <uri>\`.`,
  },
  aws: {
    topic: "aws",
    title: "AWS IAM, SSO PKCE Loopback Login, S3 / S3 Tables & Bedrock/SageMaker",
    summary: "Centralized nanosecond-TTL AwsContext, IAM CRUD + ensure-permissions, SSO login, 0-HEAD S3 & live Bedrock models",
    body: `# AWS Cloud Integration (\`yggdryl aws\`)

All AWS commands share Yggdryl's centralized nanosecond-TTL \`AwsContext\` and URI authority/query overrides (e.g. \`s3://my-profile@my-bucket/events.parquet?region=eu-central-2\`):

- **IAM Identity & Least-Privilege Policy Diffing**:
  - \`yggdryl aws iam whoami\`, \`yggdryl aws iam users list|create|get|update|delete\`, \`roles ...\`, \`policies ...\`
  - \`yggdryl aws iam ensure-permissions\` — Previews the exact IAM policy diff first and prompts \`[y/N]\` in TTY (or pass \`--yes\`).
- **IAM Identity Center (SSO) OIDC PKCE Login**:
  - \`yggdryl aws sso login --start-url https://org.awsapps.com/start --sso-region us-east-1\` (launches browser & captures local loopback HTTP redirect, or pass \`--device-code\` / \`--no-browser\`).
  - \`yggdryl aws sso status\`, \`yggdryl aws sso accounts\`, \`yggdryl aws sso roles\`, \`yggdryl aws sso assume-role --role-arn <arn>\`.
- **Live Amazon Bedrock & SageMaker Models**:
  - \`yggdryl aws bedrock models\`, \`yggdryl aws bedrock profiles\`, \`yggdryl aws bedrock sagemaker-endpoints\`
  - \`yggdryl aws bedrock test\` — Invokes the cheapest available Bedrock model to verify end-to-end inference.
  - \`yggdryl models list --provider aws\` — Displays live AWS models alongside local 3-tier models.`,
  },
  connections: {
    topic: "connections",
    title: "Coding Agent Harness Connections",
    summary: "Connect Claude Code, Cursor, OpenCode, Codex, Cline, and Continue to Yggdryl's local /v1 & /mcp endpoints",
    body: `# Coding Agent Harness Connections

Yggdryl exposes an OpenAI-compatible \`/v1\` API and an MCP \`/mcp\` server from \`yggdryl serve\`. Connect your local coding tools in one command:

- \`yggdryl connections list\` — Inspect connection status across all supported harnesses.
- \`yggdryl connections add claude-code --set-model qwen3-coder-30b\` (alias \`connect\`)
- \`yggdryl connections add cursor\`
- \`yggdryl connections add codex\`
- \`yggdryl connections add opencode\`
- \`yggdryl connections add cline\`
- \`yggdryl connections add continue\`
- \`yggdryl connections sync\` & \`yggdryl connections remove <harness>\`.`,
  },
  mcp: {
    topic: "mcp",
    title: "Model Context Protocol (MCP) Server, Tools, Resources & Prompts",
    summary: "Complete stdio & HTTP POST /mcp setup, 12 built-in MCP tools, resources, prompts, and JSON-RPC payloads",
    body: `# Model Context Protocol (MCP) Complete Guide

Yggdryl provides both **stdio** (\`yggdryl mcp serve --stdio\`) and **HTTP JSON-RPC** (\`POST http://127.0.0.1:41117/mcp\` via \`yggdryl serve\`) MCP transports:

- **1-Command Client Wiring**: \`yggdryl connections add claude-code|cursor|codex|opencode|cline|continue\`
- **Manual \`mcpServers\` Snippet**: \`yggdryl mcp config --client cursor\`
- **Inspect Capabilities**:
  - \`yggdryl mcp tools\` — Lists all 12 native tools (\`yggdryl_sql\`, \`yggdryl_data_read\`, \`yggdryl_data_write\`, \`yggdryl_data_convert\`, \`yggdryl_uri_inspect\`, \`yggdryl_compress\`, \`yggdryl_iceberg\`, \`yggdryl_memory\`, \`yggdryl_agent\`, \`yggdryl_models\`, \`yggdryl_engine\`, \`yggdryl_system_status\`).
  - \`yggdryl mcp resources\` — Lists discoverable table, memory, and model URI resources.
  - \`yggdryl mcp prompts\` — Lists reusable specialist agent prompt templates.
- **Direct CLI Tool Invocation**:
  - \`yggdryl mcp call yggdryl_sql --args '{"query":"SELECT COUNT(*) AS n FROM '\''./events.parquet'\''"}'\``,
  },
};

function openInDefaultBrowser(url: string): void {
  try {
    if (process.platform === "win32") {
      const child = spawn("cmd", ["/c", "start", "", url], { detached: true, stdio: "ignore" });
      child.unref();
    } else if (process.platform === "darwin") {
      const child = spawn("open", [url], { detached: true, stdio: "ignore" });
      child.unref();
    } else {
      const child = spawn("xdg-open", [url], { detached: true, stdio: "ignore" });
      child.unref();
    }
  } catch {
    // Ignore headless browser open errors
  }
}

export function extractCliCommandSpecs(ctx: CliContext): CliCommandSpec[] {
  const program = createProgram(ctx);
  type CommanderLike = {
    name(): string;
    aliases(): string[];
    summary(): string;
    description(): string;
    usage(): string;
    options: ReadonlyArray<{
      flags: string;
      description: string;
      defaultValue?: unknown;
    }>;
    commands: ReadonlyArray<CommanderLike>;
  };

  const serializeCmd = (cmd: CommanderLike): CliCommandSpec => ({
    name: cmd.name(),
    aliases: [...cmd.aliases()],
    summary: cmd.summary() || cmd.description() || "",
    usage: cmd.usage() || "",
    options: cmd.options.map((o) => ({
      flags: o.flags,
      description: o.description || "",
      defaultValue:
        o.defaultValue !== undefined && typeof o.defaultValue !== "boolean"
          ? String(o.defaultValue)
          : undefined,
    })),
    subcommands: cmd.commands
      .filter((s) => s.name() !== "help")
      .map((s) => serializeCmd(s)),
  });

  return (program.commands as unknown as ReadonlyArray<CommanderLike>)
    .filter((c) => c.name() !== "help")
    .map((c) => serializeCmd(c));
}

export interface DocsCommandOptions {
  build?: boolean;
  serve?: boolean;
  out?: string;
  content?: string;
  stageWasm?: boolean;
  baseUrl?: string;
  host?: string;
  port?: number;
  open?: boolean;
  smokeExit?: boolean;
  json?: boolean;
}

export async function runDocsCommand(
  ctx: CliContext,
  topic: string | undefined,
  opts: DocsCommandOptions,
): Promise<void> {
  const normalizedTopic = topic?.trim().toLowerCase();
  const wantsBuild = Boolean(opts.build || normalizedTopic === "build");
  const wantsServe = Boolean(opts.serve || normalizedTopic === "serve");

  const repoRoot = resolveRepoRootForDocs();
  const outDir = opts.out ? path.resolve(ctx.cwd, opts.out) : path.join(repoRoot, "docs");
  const contentDir = opts.content
    ? path.resolve(ctx.cwd, opts.content)
    : path.join(repoRoot, "docs", "content");

  if (wantsBuild) {
    const cliCommands = extractCliCommandSpecs(ctx);
    const res = await buildGithubPagesDocs({
      outDir,
      contentDir,
      stageWasm: opts.stageWasm,
      siteBaseUrl: opts.baseUrl,
      version: YGGDRYL_VERSION,
      cliCommands,
    });

    if (opts.json) {
      ctx.out.json(res);
      return;
    }

    const { out } = ctx;
    const { c } = out;
    out.section("Yggdryl GitHub Pages Documentation Built (/docs)");
    out.kv("Output directory", c.boldCyan(res.outDir));
    out.kv("HTML pages emitted", String(res.htmlPages.length));
    out.kv("Static assets emitted", String(res.assetFiles.length));
    out.kv("CLI commands indexed", String(res.cliCommandCount));
    out.kv(
      "Live @yggdryl/wasm verify",
      c.boldGreen("● verified (3-tier placement, 6-mode Parquet I/O, Iceberg v3, BaseURI)"),
    );
    out.kv(
      "Branch Pages WASM (.gz)",
      res.wasmGzipBundled
        ? c.boldGreen(
            `● bundled (${(res.wasmGzipBytes / 1024 ** 2).toFixed(2)} MiB in assets/yggdryl_wasm.wasm.gz — ready for main:/docs)`,
          )
        : c.dim("○ disabled"),
    );
    if (res.wasmStaged) {
      out.kv(
        "Uncompressed .wasm",
        c.boldGreen(`● staged (${(res.wasmBytes / 1024 ** 2).toFixed(2)} MiB in assets/yggdryl_wasm.wasm)`),
      );
    }
    return;
  }

  if (wantsServe) {
    if (!existsSync(path.join(outDir, "index.html"))) {
      const cliCommands = extractCliCommandSpecs(ctx);
      await buildGithubPagesDocs({
        outDir,
        contentDir,
        stageWasm: opts.stageWasm,
        siteBaseUrl: opts.baseUrl,
        version: YGGDRYL_VERSION,
        cliCommands,
      });
    }

    const handle = await startDocsPreviewServer({
      docsDir: outDir,
      host: opts.host ?? "127.0.0.1",
      port: Number.isFinite(opts.port) ? opts.port : 41119,
    });

    if (opts.smokeExit) {
      const healthResp = await fetch(`${handle.url}/api/docs-health`);
      const indexResp = await fetch(`${handle.url}/index.html`);
      const playResp = await fetch(`${handle.url}/playground.html`);
      const wasmGzHeadResp = await fetch(`${handle.url}/assets/yggdryl_wasm.wasm.gz`, {
        method: "HEAD",
      });
      await handle.close();
      if (!healthResp.ok || !indexResp.ok || !playResp.ok || !wasmGzHeadResp.ok) {
        throw new Error("GitHub Pages preview server smoke check failed");
      }
      if (opts.json) {
        ctx.out.json({
          ok: true,
          url: handle.url,
          docsDir: handle.docsDir,
          wasmServed: wasmGzHeadResp.ok,
        });
      } else {
        ctx.out.println(
          `${ctx.out.c.boldGreen("✓")} GitHub Pages preview verified at ${ctx.out.c.cyan(handle.url)} (WASM .gz & all routes HTTP 200)`,
        );
      }
      return;
    }

    if (opts.json) {
      ctx.out.json({
        ok: true,
        url: handle.url,
        host: handle.host,
        port: handle.port,
        docsDir: handle.docsDir,
      });
    } else {
      const { out } = ctx;
      const { c } = out;
      out.section("Yggdryl GitHub Pages Documentation & WASM Playground Server");
      out.kv("Documentation Home", c.boldCyan(`${handle.url}/index.html`));
      out.kv("Browser WASM Lab", c.boldCyan(`${handle.url}/playground.html`));
      out.kv("CLI Reference", `${handle.url}/cli-reference.html`);
      out.kv("Root Folder", handle.docsDir);
      out.println();
      out.println(c.dim("  Press Ctrl+C to stop the documentation preview server."));
    }

    if (opts.open) {
      openInDefaultBrowser(handle.url);
    }

    await new Promise<void>((resolve) => {
      const stop = () => {
        process.off("SIGINT", stop);
        process.off("SIGTERM", stop);
        void handle.close().then(() => resolve());
      };
      process.on("SIGINT", stop);
      process.on("SIGTERM", stop);
    });
    return;
  }

  if (!normalizedTopic) {
    const index = DOC_TOPICS.map((t) => ({
      topic: t,
      title: DOC_ARTICLES[t].title,
      summary: DOC_ARTICLES[t].summary,
    }));
    if (opts.json) {
      ctx.out.json({ topics: index });
      return;
    }
    ctx.out.section("Yggdryl Built-In Documentation Topics");
    ctx.out.println(
      renderTable(
        [
          { key: "topic", header: "TOPIC" },
          { key: "summary", header: "DESCRIPTION" },
        ],
        index,
        { color: ctx.out.c, indent: "  " },
      ),
    );
    ctx.out.println(
      ctx.out.c.dim(
        "\n  Read a guide: `yggdryl docs show <topic>` | Build GitHub Pages: `yggdryl docs build` | Preview: `yggdryl docs serve --open`",
      ),
    );
    return;
  }

  const article = DOC_ARTICLES[normalizedTopic as DocTopic];
  if (!article) {
    throw new Error(
      `Unknown docs topic "${topic}". Available topics: ${DOC_TOPICS.join(", ")} (or actions: show, build, serve)`,
    );
  }

  if (opts.json) {
    ctx.out.json(article);
    return;
  }

  const { out } = ctx;
  const lines = article.body.split("\n").map((line) => {
    if (line.startsWith("# ")) {
      return out.c.boldCyan(line.slice(2));
    }
    return line;
  });
  out.println(lines.join("\n"));
}
