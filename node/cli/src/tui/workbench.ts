import { appendFile, mkdir, readFile } from "node:fs/promises";
import path from "node:path";
import readline from "node:readline";
import type { CliContext } from "../lib/context.js";
import { isRecord, pickStr } from "../lib/normalize.js";
import { resolveYggdrylCacheDir } from "../server/daemon-manager.js";
import { DOC_TOPICS } from "../commands/docs.js";
import { SUPPORTED_HARNESSES } from "../commands/connections.js";

export interface WorkbenchSection {
  id: 1 | 2 | 3 | 4 | 5 | 6;
  shortTitle: string;
  hint: string;
}

export const WORKBENCH_SECTIONS: readonly WorkbenchSection[] = [
  {
    id: 1,
    shortTitle: "Chat & Agents",
    hint: "Type any message to stream chat, or `/agents`, `/agent <name>`, `/tree`.",
  },
  {
    id: 2,
    shortTitle: "Models & Placement",
    hint: "Explore 3-tier & AWS models with `/models --provider aws`, `/recommend`, `/plan <model>`, `/load <model>`.",
  },
  {
    id: 3,
    shortTitle: "Engine & Ledger",
    hint: "Inspect MemoryLedger & adaptive goals with `/ledger`, `/flex`, `/goal <balanced|low_latency|low_cost|max_quality>`.",
  },
  {
    id: 4,
    shortTitle: "Data, SQL & Iceberg",
    hint: "Query datasets with `/sql <SELECT ...>`, `/table read <uri>`, `/fs stat <uri>`, `/iceberg query <uri>`.",
  },
  {
    id: 5,
    shortTitle: "AI Memory & DRAM",
    hint: "Manage memory with `/memory stats`, `/memory remember <text>`, `/memory recall [q]`, `/dram status`.",
  },
  {
    id: 6,
    shortTitle: "Connections & Cloud",
    hint: "Manage harnesses & cloud with `/connections`, `/aws iam|sso|bedrock`, `/hf status`, `/mcp tools`.",
  },
] as const;

export const WORKBENCH_SLASH_COMMANDS = [
  "/1",
  "/2",
  "/3",
  "/4",
  "/5",
  "/6",
  "/section",
  "/status",
  "/hardware",
  "/models",
  "/recommend",
  "/plan",
  "/load",
  "/flex",
  "/ledger",
  "/goal",
  "/agents",
  "/agent",
  "/tree",
  "/fs",
  "/table",
  "/data",
  "/sql",
  "/iceberg",
  "/memory",
  "/ai-memory",
  "/dram",
  "/connections",
  "/hf",
  "/aws",
  "/mcp",
  "/doctor",
  "/docs",
  "/help",
  "/quit",
  "/exit",
] as const;

export interface WorkbenchState {
  section: 1 | 2 | 3 | 4 | 5 | 6;
  activeModel: string;
  activeAgent: string;
  daemonOnline: boolean;
  shouldExit: boolean;
}

export function tokenizeCommandLine(input: string): string[] {
  const tokens: string[] = [];
  let current = "";
  let quote: "'" | '"' | null = null;
  let escaped = false;

  for (let i = 0; i < input.length; i++) {
    const ch = input[i]!;
    if (escaped) {
      current += ch;
      escaped = false;
      continue;
    }
    if (ch === "\\" && quote !== "'") {
      escaped = true;
      continue;
    }
    if (quote) {
      if (ch === quote) {
        quote = null;
      } else {
        current += ch;
      }
      continue;
    }
    if (ch === "'" || ch === '"') {
      quote = ch;
      continue;
    }
    if (/\s/.test(ch)) {
      if (current.length > 0) {
        tokens.push(current);
        current = "";
      }
      continue;
    }
    current += ch;
  }
  if (current.length > 0) {
    tokens.push(current);
  }
  return tokens;
}

export function completeWorkbenchInput(line: string): [string[], string] {
  const trimmedLeft = line.trimStart();
  if (!trimmedLeft.startsWith("/")) {
    return [[], line];
  }

  const parts = trimmedLeft.split(/\s+/);
  if (parts.length <= 1 && !line.endsWith(" ")) {
    const prefix = parts[0] ?? "/";
    const hits = WORKBENCH_SLASH_COMMANDS.filter((cmd) => cmd.startsWith(prefix));
    return [hits.length > 0 ? [...hits] : [...WORKBENCH_SLASH_COMMANDS], prefix];
  }

  const cmd = (parts[0] ?? "").toLowerCase();
  const argPrefix = line.endsWith(" ") ? "" : (parts[parts.length - 1] ?? "");

  let candidates: string[] = [];
  if (cmd === "/section") {
    candidates = ["1", "2", "3", "4", "5", "6"];
  } else if (cmd === "/docs") {
    candidates = [...DOC_TOPICS];
  } else if (cmd === "/goal") {
    candidates = ["balanced", "low_latency", "low_cost", "max_quality"];
  } else if (cmd === "/connections") {
    candidates = ["list", "add", "connect", "sync", "remove", ...SUPPORTED_HARNESSES];
  } else if (cmd === "/fs") {
    candidates = ["ls", "glob", "cat", "put", "cp", "mv", "rm", "stat", "hash", "compress", "decompress", "zip"];
  } else if (cmd === "/table") {
    candidates = ["read", "head", "write", "convert", "schema", "stats", "compact"];
  } else if (cmd === "/data") {
    candidates = ["read", "write", "convert", "schema", "stats", "ls", "glob", "compress", "decompress", "zip"];
  } else if (cmd === "/aws") {
    candidates = ["status", "validate", "s3tables", "iam", "sso", "bedrock"];
  } else if (cmd === "/iceberg") {
    candidates = ["query", "schema", "stats", "properties", "partition-spec", "branches", "snapshots", "explain", "compact", "expire", "delete-where"];
  } else if (cmd === "/memory" || cmd === "/ai-memory") {
    candidates = ["stats", "remember", "recall", "audit", "training", "branches", "compact", "show", "set", "reset"];
  } else if (cmd === "/models") {
    candidates = ["list", "recommend", "search", "show", "plan", "pull", "load", "stop", "context", "drafter", "sampling", "families", "--provider"];
  } else if (cmd === "/agents") {
    candidates = ["list", "show", "tree", "use", "new", "fork", "mode", "tune", "child", "route", "delegate", "optimize", "history"];
  }

  const hits = candidates.filter((c) => c.startsWith(argPrefix));
  return [hits, argPrefix];
}

export function renderWorkbenchHeader(ctx: CliContext, state: WorkbenchState): string {
  const { c } = ctx.out;
  const tabs = WORKBENCH_SECTIONS.map((sec) => {
    const label = `[${sec.id}] ${sec.shortTitle}`;
    return sec.id === state.section ? c.boldCyan(label) : c.dim(label);
  }).join("  ");

  const statusBadge = state.daemonOnline ? c.boldGreen("● daemon live") : c.yellow("○ direct rpc");
  const metaLine = `${c.bold("Yggdryl Workbench")}  ${statusBadge}  ${c.dim("model:")} ${c.cyan(state.activeModel)}  ${c.dim("agent:")} ${c.green(state.activeAgent)}`;
  const activeSec = WORKBENCH_SECTIONS.find((s) => s.id === state.section) ?? WORKBENCH_SECTIONS[0]!;
  const divider = c.dim("─".repeat(92));

  return [divider, metaLine, tabs, c.dim(`Tip: ${activeSec.hint}`), divider].join("\n");
}

function renderWorkbenchHelp(ctx: CliContext): void {
  const { out } = ctx;
  const { c } = out;
  out.section("Yggdryl Multi-Section Workbench Commands");
  const entries: Array<[string, string]> = [
    ["/1 .. /6, /section <1-6>", "Switch active workbench section header"],
    ["/status, /hardware, /doctor", "Inspect Yggdryl service, 3-tier hardware & diagnostics"],
    ["/models [--provider aws]", "List local 3-tier & live AWS Bedrock/SageMaker models"],
    ["/recommend, /plan <model>", "Show >= 10 tok/s recommendations or 3-tier VRAM/DRAM/SSD plan"],
    ["/load <model>", "Load active model into the 3-tier Yggdryl Engine"],
    ["/ledger, /flex, /goal [g]", "Inspect MemoryLedger, reclaim idle KV cache, or set optimization goal"],
    ["/agents, /agent <id>, /tree", "List UUIDv7 agents, switch active agent, or view @A2A specialist tree"],
    ["/fs <subcommand...>", "Run `yggdryl fs` (ls, glob, cat, put, cp, mv, rm, stat, hash, compress, zip)"],
    ["/table <subcommand...>", "Run `yggdryl table` across all 10 formats (read, write, convert, schema, stats, compact)"],
    ["/data <subcommand...>", "Backwards-compatible `yggdryl data` alias"],
    ["/sql <SELECT | MERGE INTO>", "Execute URI-native DuckDB 2.0 SQL or MERGE INTO / WRITE INTO DML"],
    ["/iceberg <subcommand...>", "Query or inspect Apache Iceberg v3 tables"],
    ["/memory <subcommand...>", "Manage ArrowMemoryStore (`stats`, `remember`, `recall`) or RAM/VRAM limits (`show`, `set`)"],
    ["/aws <iam|sso|bedrock|...>", "Manage AWS IAM, SSO PKCE login, S3 Tables, and Bedrock/SageMaker models"],
    ["/connections [sub...]", "Inspect or connect Claude Code, Cursor, OpenCode, Codex, Cline, Continue"],
    ["/docs [topic]", "Open built-in Yggdryl reference guides (`duckdb-ext`, `mcp`, `fs`, `table`, `aws`)"],
    ["/quit", "Exit interactive workbench"],
  ];
  for (const [cmd, desc] of entries) {
    out.println(`  ${c.cyan(cmd.padEnd(28))} ${desc}`);
  }
}

async function runSubCliArgs(ctx: CliContext, argv: string[]): Promise<void> {
  const { runCli } = await import("../program.js");
  await runCli(["node", "yggdryl", ...argv], ctx);
}

export async function dispatchWorkbenchInput(
  ctx: CliContext,
  state: WorkbenchState,
  rawInput: string,
): Promise<void> {
  const line = rawInput.trim();
  if (!line) return;

  if (!line.startsWith("/")) {
    const { runAskCommand } = await import("../commands/chat-runtime.js");
    await runAskCommand(ctx, line, {
      agent: state.activeAgent !== "default" ? state.activeAgent : undefined,
      model: state.activeModel !== "auto" ? state.activeModel : undefined,
    });
    return;
  }

  const tokens = tokenizeCommandLine(line);
  const slash = (tokens[0] ?? "").toLowerCase();
  const rest = tokens.slice(1);

  if (slash === "/quit" || slash === "/exit" || slash === "/q") {
    state.shouldExit = true;
    return;
  }

  if (slash === "/help" || slash === "/?") {
    renderWorkbenchHelp(ctx);
    return;
  }

  if (/^\/[1-6]$/.test(slash)) {
    state.section = Number(slash.slice(1)) as WorkbenchState["section"];
    ctx.out.println(renderWorkbenchHeader(ctx, state));
    return;
  }

  if (slash === "/section") {
    const num = Number(rest[0]);
    if (!Number.isInteger(num) || num < 1 || num > 6) {
      throw new Error("Expected section number between 1 and 6 (e.g. `/section 4`).");
    }
    state.section = num as WorkbenchState["section"];
    ctx.out.println(renderWorkbenchHeader(ctx, state));
    return;
  }

  switch (slash) {
    case "/status":
      await runSubCliArgs(ctx, ["status", ...rest]);
      return;
    case "/hardware":
      await runSubCliArgs(ctx, ["hardware", ...rest]);
      return;
    case "/doctor":
      await runSubCliArgs(ctx, ["doctor", ...rest]);
      return;
    case "/models":
      await runSubCliArgs(ctx, ["models", ...(rest.length > 0 ? rest : ["list"])]);
      return;
    case "/recommend":
      await runSubCliArgs(ctx, ["models", "recommend", ...rest]);
      return;
    case "/plan":
      if (!rest[0]) throw new Error("Usage: `/plan <model>`");
      await runSubCliArgs(ctx, ["models", "show", ...rest]);
      return;
    case "/load":
      if (!rest[0]) throw new Error("Usage: `/load <model-id>`");
      await runSubCliArgs(ctx, ["models", "load", ...rest]);
      state.activeModel = rest[0];
      return;
    case "/flex":
      await runSubCliArgs(ctx, ["engine", "flex", ...rest]);
      return;
    case "/ledger":
      await runSubCliArgs(ctx, ["engine", "ledger", ...rest]);
      return;
    case "/goal":
      await runSubCliArgs(ctx, ["engine", "goal", ...rest]);
      return;
    case "/agents":
      await runSubCliArgs(ctx, ["agents", ...(rest.length > 0 ? rest : ["list"])]);
      return;
    case "/agent":
      if (!rest[0]) {
        await runSubCliArgs(ctx, ["agents", "show"]);
        return;
      }
      await runSubCliArgs(ctx, ["agents", "use", rest[0]]);
      state.activeAgent = rest[0];
      return;
    case "/tree":
      await runSubCliArgs(ctx, ["agents", "tree", ...rest]);
      return;
    case "/fs":
      await runSubCliArgs(ctx, ["fs", ...(rest.length > 0 ? rest : ["--help"])]);
      return;
    case "/table":
      await runSubCliArgs(ctx, ["table", ...(rest.length > 0 ? rest : ["--help"])]);
      return;
    case "/data":
      await runSubCliArgs(ctx, ["data", ...(rest.length > 0 ? rest : ["--help"])]);
      return;
    case "/sql": {
      const rawQuery = line.replace(/^\/sql\s+/i, "").trim();
      if (!rawQuery) throw new Error("Usage: `/sql <SELECT ...>`");
      if (rest.some((t) => t.startsWith("--"))) {
        await runSubCliArgs(ctx, ["sql", ...rest]);
      } else {
        await runSubCliArgs(ctx, ["sql", rawQuery]);
      }
      return;
    }
    case "/iceberg":
      await runSubCliArgs(ctx, ["iceberg", ...(rest.length > 0 ? rest : ["--help"])]);
      return;
    case "/memory": {
      const sub = (rest[0] ?? "stats").toLowerCase();
      if (sub === "show" || sub === "set" || sub === "reset") {
        await runSubCliArgs(ctx, ["memory", ...rest]);
      } else {
        await runSubCliArgs(ctx, ["ai-memory", ...(rest.length > 0 ? rest : ["stats"])]);
      }
      return;
    }
    case "/ai-memory":
      await runSubCliArgs(ctx, ["ai-memory", ...(rest.length > 0 ? rest : ["stats"])]);
      return;
    case "/dram":
      await runSubCliArgs(ctx, ["dram", ...(rest.length > 0 ? rest : ["status"])]);
      return;
    case "/connections":
      await runSubCliArgs(ctx, ["connections", ...(rest.length > 0 ? rest : ["list"])]);
      return;
    case "/hf":
      await runSubCliArgs(ctx, ["hf", ...(rest.length > 0 ? rest : ["status"])]);
      return;
    case "/aws":
      await runSubCliArgs(ctx, ["aws", ...(rest.length > 0 ? rest : ["status"])]);
      return;
    case "/mcp":
      await runSubCliArgs(ctx, ["mcp", ...(rest.length > 0 ? rest : ["tools"])]);
      return;
    case "/docs":
      await runSubCliArgs(ctx, ["docs", ...rest]);
      return;
    default:
      throw new Error(`Unknown workbench slash command "${slash}". Type \`/help\` for available commands.`);
  }
}

async function loadHistoryFile(historyPath: string): Promise<string[]> {
  try {
    const content = await readFile(historyPath, "utf8");
    return content
      .split(/\r?\n/)
      .map((l) => l.trim())
      .filter(Boolean)
      .slice(-500)
      .reverse();
  } catch {
    return [];
  }
}

async function appendHistoryLine(historyPath: string, line: string): Promise<void> {
  try {
    await mkdir(path.dirname(historyPath), { recursive: true });
    await appendFile(historyPath, `${line}\n`, "utf8");
  } catch {
    // Non-fatal in read-only sandboxes
  }
}

export async function createInitialWorkbenchState(
  ctx: CliContext,
  opts: { agent?: string; model?: string; section?: number } = {},
): Promise<WorkbenchState> {
  const rawSec = opts.section ?? 1;
  const section = (rawSec >= 1 && rawSec <= 6 ? rawSec : 1) as WorkbenchState["section"];

  let activeModel = opts.model ?? "auto";
  let activeAgent = opts.agent ?? "default";
  let daemonOnline = false;

  try {
    const health = await ctx.transport.health();
    if (health?.ok) {
      daemonOnline = true;
      if (!opts.model && typeof health.activeModel === "string" && health.activeModel) {
        activeModel = health.activeModel;
      }
      if (!opts.agent && typeof health.activeAgent === "string" && health.activeAgent) {
        activeAgent = health.activeAgent;
      }
    }
  } catch {
    // Offline initialization is fine
  }

  if (activeModel === "auto" || activeAgent === "default") {
    try {
      const status = await ctx.transport.call<Record<string, unknown>>("system.status", {}, ctx.rpcOptions());
      if (!opts.model) {
        const m = status["activeModel"] ?? status["active_model"];
        if (typeof m === "string" && m) activeModel = m;
        else if (isRecord(m)) activeModel = pickStr(m, "id", "name") ?? activeModel;
      }
      if (!opts.agent) {
        const a = status["activeAgent"] ?? status["active_agent"];
        if (typeof a === "string" && a) activeAgent = a;
        else if (isRecord(a)) activeAgent = pickStr(a, "name", "id") ?? activeAgent;
      }
    } catch {
      // Ignore if daemon binary isn't built yet
    }
  }

  return {
    section,
    activeModel,
    activeAgent,
    daemonOnline,
    shouldExit: false,
  };
}

export async function runWorkbenchTui(
  ctx: CliContext,
  opts: { agent?: string; model?: string; section?: number } = {},
): Promise<void> {
  const state = await createInitialWorkbenchState(ctx, opts);
  const historyPath = path.join(resolveYggdrylCacheDir(ctx.env), "cli_history.txt");
  const priorHistory = await loadHistoryFile(historyPath);

  ctx.out.println(renderWorkbenchHeader(ctx, state));

  const inputStream =
    typeof ctx.stdin === "object" && ctx.stdin !== null
      ? ctx.stdin
      : process.stdin;

  const rl = readline.createInterface({
    input: inputStream,
    output: ctx.stdout as NodeJS.WritableStream,
    terminal: ctx.isTTY,
    history: priorHistory,
    historySize: 500,
    completer: (line: string) => completeWorkbenchInput(line),
  });

  const makePrompt = () =>
    ctx.out.c.boldCyan(`yggdryl[${state.section}:${state.activeAgent}]> `);

  await new Promise<void>((resolve) => {
    let busy = false;
    let streamClosed = false;
    let resolved = false;
    const queue: string[] = [];

    const finish = () => {
      if (!resolved) {
        resolved = true;
        resolve();
      }
    };

    const processNext = async () => {
      if (busy) return;
      if (state.shouldExit) {
        rl.close();
        finish();
        return;
      }
      const next = queue.shift();
      if (next === undefined) {
        if (streamClosed) {
          finish();
          return;
        }
        rl.setPrompt(makePrompt());
        rl.prompt();
        return;
      }

      busy = true;
      const trimmed = next.trim();
      if (trimmed) {
        await appendHistoryLine(historyPath, trimmed);
      }
      try {
        await dispatchWorkbenchInput(ctx, state, trimmed);
      } catch (err) {
        const msg = err instanceof Error ? err.message : String(err);
        if (!msg.includes("(outputHelp)")) {
          ctx.out.errorln(`Error: ${msg}`);
        }
      } finally {
        busy = false;
        if (state.shouldExit) {
          rl.close();
          finish();
        } else {
          void processNext();
        }
      }
    };

    rl.on("line", (line) => {
      queue.push(line);
      void processNext();
    });

    rl.on("close", () => {
      streamClosed = true;
      if (!busy && queue.length === 0) {
        finish();
      }
    });

    rl.setPrompt(makePrompt());
    rl.prompt();
  });
}
