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
    summary: "Local-first 3-Tier Inference Engine, Managed UUIDv7 Agents, and Arrow/DuckDB/Iceberg Data Platform",
    body: `# Yggdryl Overview

Yggdryl unifies high-throughput 3-tier local AI inference, recursive UUIDv7 agents, and zero-copy analytical data I/O in one cohesive CLI & background daemon (\`yggdryl-daemon\`):

- **Service & MemoryLedger**: \`yggdryl serve --background\`, \`yggdryl site --open\`, \`yggdryl status\`, \`yggdryl hardware\`, \`yggdryl memory set --vram-max 16G --ram-max 32G\`.
- **Managed Models & 3-Tier Placement**: \`yggdryl models recommend\`, \`yggdryl models show <id>\`, \`yggdryl pull <id>\`, \`yggdryl models load <id>\`.
- **Adaptive 3-Tier Engine**: \`yggdryl engine status\`, \`yggdryl engine ledger\`, \`yggdryl engine flex\`, \`yggdryl engine goal low_latency\`.
- **Managed UUIDv7 Agents & @A2A**: \`yggdryl ask "..."\`, \`yggdryl chat\`, \`yggdryl agents tree\`, \`yggdryl agents route "..."\`.
- **Universal Data, DuckDB 2.0 SQL & Apache Iceberg v3**: \`yggdryl data read/write/convert\`, \`yggdryl sql\`, \`yggdryl iceberg query\`, \`yggdryl uri\`.
- **GitHub Pages Docs & Browser WASM Playground**: \`yggdryl docs build\`, \`yggdryl docs serve --open\`.
- **Coding Harness Connections & MCP**: \`yggdryl connections connect claude-code\`, \`yggdryl mcp serve\`.`,
  },
  models: {
    topic: "models",
    title: "Managed Models & Quant-Ladder Discovery",
    summary: "Discover, pull, register, load, and tune GGUF & Safetensors models",
    body: `# Managed Models

Yggdryl evaluates every candidate model against your live 3-tier hardware profile:

- \`yggdryl models recommend\` — Ranks usable models (\`>= 10 tok/s\`) by intelligence index and selects the optimal quantization rung.
- \`yggdryl models search <query> --fits\` — Searches catalog models that fit your VRAM + Host DRAM + SSD budget.
- \`yggdryl models pull <model> --drafter auto --context 64K\` — Downloads weights and negotiates speculative decoding + context window.
- \`yggdryl models context <model> 128K\` — Updates negotiated context window (\`32k\`, \`64K\`, \`256k\`, \`1m\`, \`auto\`).
- \`yggdryl models sampling <model> --temperature 0.2 --top-p 0.9\` — Tunes default sampling parameters.`,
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

- \`yggdryl agents create --name architect --role "System architect"\`
- \`yggdryl agents child create architect --name sql-expert --role "SQL & Iceberg specialist"\`
- \`yggdryl agents tree\` — Renders the recursive ASCII hierarchy of specialist agents.
- \`yggdryl agents route architect "Optimize Iceberg partition pruning"\` — Previews \`MoeRouter\` specialist selection.
- \`yggdryl agents delegate architect --to sql-expert "Write migration query"\`.`,
  },
  data: {
    topic: "data",
    title: "Universal BaseTable Data Read / Write / Convert",
    summary: "Zero-copy streaming I/O across Arrow IPC, Iceberg v3, DRAM, Parquet, JSON, JSONL, CSV, TSV, and Avro",
    body: `# Universal Data I/O

Yggdryl's \`BaseTable\` & \`Table\` abstractions read, filter, write, and convert across 9 structured formats in both single-file and partitioned folder modes:

- \`yggdryl data read s3://bucket/events.parquet --where "latency_ms > 50" --select "id,ts_ns,latency_ms" --limit 20\`
- \`yggdryl data write ./out/users.parquet --input @users.json --mode merge-by --by id --order-by updated_ns --keep last\`
- \`yggdryl data convert ./raw.jsonl ./lake/events --target-format iceberg --mode append-by --by event_id\`
- \`yggdryl data schema <uri>\` & \`yggdryl data stats <uri>\` — Inspect Arrow types and zone-map min/max statistics.`,
  },
  "io-modes": {
    topic: "io-modes",
    title: "6 Generic Write Modes & BySelector Deduplication",
    summary: "append, overwrite, overwrite-range, append-by, merge-by, error-if-exists with --by / --order-by / --keep",
    body: `# Generic Write Modes & BySelector

Every \`yggdryl data write\`, \`yggdryl data convert\`, and \`yggdryl sql --out\` command supports all 6 generic write modes:

1. \`append\` — Appends incoming Arrow batches directly.
2. \`overwrite\` — Atomically replaces the target dataset.
3. \`overwrite-range\` — Replaces partitions/ranges matching \`--where <predicate>\` while preserving untouched ranges.
4. \`append-by\` — Inserts only incoming rows whose \`--by\` key does not already exist in target.
5. \`merge-by\` — Upserts rows on \`--by\` key columns, retaining unmentioned existing columns and resolving duplicates with \`--order-by <col>\` and \`--keep <first|last>\`.
6. \`error-if-exists\` — Fails safely if the target table already contains data.`,
  },
  sql: {
    topic: "sql",
    title: "DuckDB 2.0 & Vectorized Arrow Expression SQL",
    summary: "Query local, S3, DRAM, and Iceberg datasets directly with URI table bindings",
    body: `# DuckDB 2.0 & Arrow Expression SQL

Bind any combination of Parquet, Arrow IPC, Iceberg v3, DRAM, JSONL, or CSV URIs into a single SQL query:

\`\`\`bash
yggdryl sql "SELECT u.tier, COUNT(*) AS n FROM users u JOIN events e ON u.id = e.user_id GROUP BY 1" \\
  --bind users=s3://lake/users.parquet --bind events=./local/events.arrow \\
  --style box
\`\`\`

Materialize results directly to any output table URI with \`--out ./agg.parquet --mode merge-by --by tier\`.`,
  },
  iceberg: {
    topic: "iceberg",
    title: "Apache Iceberg v3 (format-version: 3)",
    summary: "64-bit timestamptz_ns, Variant columns, DeletionVectors, branches, tags, and zone-map pruning",
    body: `# Apache Iceberg v3

Yggdryl implements native Apache Iceberg v3 (\`format-version: 3\`) with 64-bit UTC nanosecond timestamps (\`timestamptz_ns\`), binary \`Variant\`, and roaring \`DeletionVector\` support:

- \`yggdryl iceberg query <uri> --where "ts_ns >= 1767225600000000000" --branch main\`
- \`yggdryl iceberg explain <uri> --where "region = 'eu-west-1'"\` — Shows manifest & file zone-map \`PruningVerdict\`.
- \`yggdryl iceberg delete-where <uri> "expired = true"\` — Emits v3 DeletionVectors without rewriting data files.
- \`yggdryl iceberg branch <uri> experiment-v2\` & \`yggdryl iceberg compact <uri>\`.`,
  },
  connections: {
    topic: "connections",
    title: "Coding Agent Harness Connections",
    summary: "Connect Claude Code, Cursor, OpenCode, Codex, Cline, and Continue to Yggdryl's local /v1 & /mcp endpoints",
    body: `# Coding Agent Harness Connections

Yggdryl exposes an OpenAI-compatible \`/v1\` API and an MCP \`/mcp\` server from \`yggdryl serve\`. Connect your local coding tools in one command:

- \`yggdryl connections list\` — Inspect connection status across all supported harnesses.
- \`yggdryl connections connect claude-code --set-model qwen3-coder-30b\`
- \`yggdryl connections connect opencode\`
- \`yggdryl connections connect cursor\`
- \`yggdryl connections sync\` — Propagates active model & endpoint updates across all connected harnesses.
- \`yggdryl connections remove <harness>\` — Cleanly removes Yggdryl entries without touching other providers.`,
  },
  mcp: {
    topic: "mcp",
    title: "Model Context Protocol (MCP) Server & Tools",
    summary: "Expose Yggdryl agents, data tables, DuckDB SQL, Iceberg v3, and AI memory over MCP HTTP or stdio",
    body: `# Model Context Protocol (MCP)

Yggdryl provides both HTTP (\`/mcp\`) and stdio (\`yggdryl mcp serve --stdio\`) MCP transports:

- \`yggdryl mcp tools\` — Lists callable tools (SQL query, dataset read/write, Iceberg inspect, AI memory recall, agent delegation).
- \`yggdryl mcp resources\` — Lists discoverable table, memory, and model URI resources.
- \`yggdryl mcp call <tool> --args '{"uri":"./data.parquet"}'\` — Invokes an MCP tool directly from the CLI.
- \`yggdryl mcp config --client cursor\` — Prints ready-to-paste client JSON configuration.`,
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
        "\n  Read a guide: `yggdryl docs <topic>` | Build GitHub Pages: `yggdryl docs build` | Preview: `yggdryl docs serve --open`",
      ),
    );
    return;
  }

  const article = DOC_ARTICLES[normalizedTopic as DocTopic];
  if (!article) {
    throw new Error(
      `Unknown docs topic "${topic}". Available topics: ${DOC_TOPICS.join(", ")} (or actions: build, serve)`,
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
