import { describe, expect, it } from "vitest";
import { DOC_TOPICS } from "../src/commands/docs.js";
import { COMPLETION_SHELLS } from "../src/commands/completion.js";
import {
  completeWorkbenchInput,
  createInitialWorkbenchState,
  dispatchWorkbenchInput,
  renderWorkbenchHeader,
  tokenizeCommandLine,
} from "../src/tui/workbench.js";
import { createTestHarness } from "./test-helpers.js";

describe("Yggdryl built-in docs, shell completions & 6-section interactive TUI workbench", () => {
  it("lists and renders all 11 built-in docs topics in human and --json modes", async () => {
    const h = createTestHarness();
    expect(await h.exec("docs")).toBe(0);
    for (const topic of DOC_TOPICS) {
      expect(h.stdout).toContain(topic);
    }

    for (const topic of DOC_TOPICS) {
      h.clearOutput();
      expect(await h.exec("docs", topic)).toBe(0);
      expect(h.stdout.length).toBeGreaterThan(80);

      h.clearOutput();
      expect(await h.exec("docs", topic, "--json")).toBe(0);
      const parsed = JSON.parse(h.stdout) as { topic: string; title: string; body: string };
      expect(parsed.topic).toBe(topic);
      expect(parsed.body.length).toBeGreaterThan(80);
    }

    h.clearOutput();
    expect(await h.exec("docs", "show", "duckdb-ext")).toBe(0);
    expect(h.stdout).toContain("Yggdryl DuckDB Extension Guide");
    expect(h.stdout).toContain("yggdryl_scan");

    h.clearOutput();
    expect(await h.exec("docs", "nonexistent-topic")).toBe(1);
    expect(h.stderr).toContain("Unknown docs topic");
  });

  it("generates complete shell completion scripts for bash, zsh, fish, and powershell", async () => {
    const requiredTokens = [
      "status",
      "serve",
      "hardware",
      "devices",
      "memory",
      "models",
      "engine",
      "agents",
      "fs",
      "table",
      "data",
      "sql",
      "iceberg",
      "uri",
      "ai-memory",
      "dram",
      "connections",
      "aws",
      "mcp",
      "docs",
      "completion",
    ];

    for (const shell of COMPLETION_SHELLS) {
      const h = createTestHarness();
      expect(await h.exec("completion", shell)).toBe(0);
      for (const token of requiredTokens) {
        expect(h.stdout).toContain(token);
      }
    }
  });

  it("provides tab completion across TUI workbench slash commands and topic/goal arguments", () => {
    const [recHits] = completeWorkbenchInput("/rec");
    expect(recHits).toEqual(["/recommend"]);

    const [docHits] = completeWorkbenchInput("/docs ice");
    expect(docHits).toEqual(["iceberg"]);

    const [duckDocHits] = completeWorkbenchInput("/docs duck");
    expect(duckDocHits).toEqual(["duckdb-ext"]);

    const [fsHits] = completeWorkbenchInput("/fs ha");
    expect(fsHits).toEqual(["hash"]);

    const [tableHits] = completeWorkbenchInput("/table com");
    expect(tableHits).toEqual(["compact"]);

    const [awsHits] = completeWorkbenchInput("/aws ");
    expect(awsHits).toContain("iam");
    expect(awsHits).toContain("sso");
    expect(awsHits).toContain("bedrock");

    const [goalHits] = completeWorkbenchInput("/goal low_");
    expect(goalHits).toEqual(["low_latency", "low_cost"]);

    const [secHits] = completeWorkbenchInput("/section ");
    expect(secHits).toEqual(["1", "2", "3", "4", "5", "6"]);

    const [connHits] = completeWorkbenchInput("/connections cl");
    expect(connHits).toEqual(["claude-code", "cline"]);

    const [chatHits] = completeWorkbenchInput("Hello world");
    expect(chatHits).toEqual([]);
  });

  it("tokenizes quoted slash command lines accurately", () => {
    expect(
      tokenizeCommandLine('/data read ./events.parquet --where "latency_ms > 50" --limit 5'),
    ).toEqual(["/data", "read", "./events.parquet", "--where", "latency_ms > 50", "--limit", "5"]);
  });

  it("dispatches 6-section switching, slash commands, and live streaming chat in the TUI workbench", async () => {
    const h = createTestHarness();
    const state = await createInitialWorkbenchState(h.ctx, { section: 1 });
    expect(state.activeModel).toBe("qwen3-8b-q4_k_m");
    expect(state.activeAgent).toBe("root-architect");

    const header = renderWorkbenchHeader(h.ctx, state);
    expect(header).toContain("[1] Chat & Agents");
    expect(header).toContain("[2] Models & Placement");
    expect(header).toContain("[3] Engine & Ledger");
    expect(header).toContain("[4] Data, SQL & Iceberg");
    expect(header).toContain("[5] AI Memory & DRAM");
    expect(header).toContain("[6] Connections & Cloud");

    await dispatchWorkbenchInput(h.ctx, state, "/4");
    expect(state.section).toBe(4);

    await dispatchWorkbenchInput(h.ctx, state, "/section 3");
    expect(state.section).toBe(3);

    await dispatchWorkbenchInput(h.ctx, state, "/load qwen3-32b-q4");
    expect(state.activeModel).toBe("qwen3-32b-q4");
    expect(h.transport.calls.at(-1)?.method).toBe("models.load");

    await dispatchWorkbenchInput(h.ctx, state, "/agent sql-architect");
    expect(state.activeAgent).toBe("sql-architect");
    expect(h.transport.calls.at(-1)?.method).toBe("agents.use");

    await dispatchWorkbenchInput(h.ctx, state, "/sql SELECT COUNT(*) FROM events");
    expect(h.transport.calls.at(-1)?.method).toBe("sql.query");

    await dispatchWorkbenchInput(h.ctx, state, "/fs hash ./events.parquet");
    expect(h.transport.calls.at(-1)?.method).toBe("fs.hash");

    await dispatchWorkbenchInput(h.ctx, state, "/table compact ./events");
    expect(h.transport.calls.at(-1)?.method).toBe("table.compact");

    await dispatchWorkbenchInput(h.ctx, state, "/aws bedrock models");
    expect(h.transport.calls.at(-1)?.method).toBe("aws.bedrock");

    await dispatchWorkbenchInput(h.ctx, state, "/flex");
    expect(h.transport.calls.at(-1)?.method).toBe("engine.flex");

    await dispatchWorkbenchInput(h.ctx, state, "/memory remember Always prune zone maps");
    expect(h.transport.calls.at(-1)?.method).toBe("ai_memory.remember");

    h.clearOutput();
    await dispatchWorkbenchInput(h.ctx, state, "Summarize active placement plan");
    expect(h.transport.streamCalls).toHaveLength(1);
    expect(h.transport.streamCalls[0]?.agent).toBe("sql-architect");
    expect(h.transport.streamCalls[0]?.model).toBe("qwen3-32b-q4");
    expect(h.stdout).toContain("Hello from Yggdryl 3-Tier Engine!");

    await dispatchWorkbenchInput(h.ctx, state, "/quit");
    expect(state.shouldExit).toBe(true);
  });

  it("runs an interactive readline TUI session over a stream and persists cli_history.txt", async () => {
    const { PassThrough } = await import("node:stream");
    const { mkdtemp, readFile, rm } = await import("node:fs/promises");
    const os = await import("node:os");
    const path = await import("node:path");
    const { runWorkbenchTui } = await import("../src/tui/workbench.js");

    const cacheDir = await mkdtemp(path.join(os.tmpdir(), "yggdryl-tui-hist-"));
    try {
      const input = new PassThrough();
      const h = createTestHarness({
        stdin: input,
        isTTY: false,
        env: { YGGDRYL_HOME_CACHE: cacheDir, NO_COLOR: "1" },
      });

      const sessionPromise = runWorkbenchTui(h.ctx, { section: 2 });
      input.write("/help\n");
      input.write("/recommend\n");
      input.write("Hello TUI stream\n");
      input.write("/quit\n");
      input.end();

      await sessionPromise;

      expect(h.stdout).toContain("[2] Models & Placement");
      expect(h.stdout).toContain("Yggdryl Multi-Section Workbench Commands");
      expect(h.stdout).toContain("Hello from Yggdryl 3-Tier Engine!");

      const historyText = await readFile(path.join(cacheDir, "cli_history.txt"), "utf8");
      expect(historyText).toContain("/recommend");
      expect(historyText).toContain("Hello TUI stream");
    } finally {
      await rm(cacheDir, { recursive: true, force: true });
    }
  });
});
