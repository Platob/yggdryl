import http from "node:http";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { afterEach, describe, expect, it } from "vitest";
import { CliContext } from "../src/lib/context.js";
import { DaemonClient } from "../src/server/daemon-client.js";
import {
  DaemonManager,
  resolveDaemonBinary,
  resolveDaemonStateFile,
} from "../src/server/daemon-manager.js";
import { DaemonRpcError } from "../src/server/types.js";
import { createTestHarness } from "./test-helpers.js";

const tempDirs: string[] = [];

afterEach(async () => {
  while (tempDirs.length > 0) {
    const dir = tempDirs.pop()!;
    await rm(dir, { recursive: true, force: true });
  }
});

describe("Yggdryl end-to-end CLI commands & live HTTP DaemonClient", () => {
  it("renders status overview in human and --json modes", async () => {
    const h = createTestHarness();
    h.transport.on("system.status", () => ({
      version: "0.1.0",
      activeModel: {
        id: "qwen3-32b-q4_k_m",
        placementMode: "VRAM+DRAM",
        tokPerSec: 38.4,
        activeContext: 65536,
        maxContext: 262144,
      },
      activeAgent: {
        id: "01941234-5678-7abc-8def-0123456789ab",
        name: "chief-architect",
        mode: "autonomous",
      },
      topology: {
        cpu: "AMD Ryzen 9 9950X",
        accelerator: "NVIDIA RTX 4090",
        computeTier: "enthusiast",
        tflops: 82.6,
        unifiedMemory: false,
      },
      memoryLedger: {
        stores: [
          {
            name: "VRAM",
            committedBytes: 18 * 1024 ** 3,
            cacheBytes: 4 * 1024 ** 3,
            capacityBytes: 24 * 1024 ** 3,
          },
        ],
      },
      dramPool: {
        ramUsedBytes: 2 * 1024 ** 3,
        ramCapacityBytes: 32 * 1024 ** 3,
      },
      duckdbReady: true,
    }));

    const code = await h.exec("status");
    expect(code).toBe(0);
    expect(h.stdout).toContain("Yggdryl service");
    expect(h.stdout).toContain("http://127.0.0.1:41117/v1");
    expect(h.stdout).toContain("http://127.0.0.1:41117/mcp");
    expect(h.stdout).toContain("ssh -N -L 41117:127.0.0.1:41117");
    expect(h.stdout).toContain("qwen3-32b-q4_k_m");
    expect(h.stdout).toContain("64K of 256K");
    expect(h.stdout).toContain("chief-architect");
    expect(h.stdout).toContain("Yggdryl MemoryLedger");

    h.clearOutput();
    const jsonCode = await h.exec("status", "--json");
    expect(jsonCode).toBe(0);
    const parsed = JSON.parse(h.stdout) as Record<string, unknown>;
    expect(parsed["duckdbReady"]).toBe(true);
  });

  it("manages serve --background, --network, and --stop lifecycle", async () => {
    const h = createTestHarness();
    const startCode = await h.exec("serve", "--background", "--network", "--port", "41999");
    expect(startCode).toBe(0);
    expect(h.daemon.startCalls).toHaveLength(1);
    expect(h.daemon.startCalls[0]?.addr).toBe("0.0.0.0:41999");
    expect(h.stdout).toContain("http://127.0.0.1:41999/v1");

    h.clearOutput();
    const stopCode = await h.exec("serve", "--stop");
    expect(stopCode).toBe(0);
    expect(h.daemon.stopCalls).toBe(1);
    expect(h.stdout).toContain("Stopped Yggdryl daemon");
  });

  it("executes hardware, devices, memory limits (16G/24GiB/512M/auto), and doctor", async () => {
    const h = createTestHarness();
    h.transport.on("hardware.show", () => ({
      cpu: "Apple M4 Max",
      accelerator: "Apple M4 Max GPU (40-core)",
      computeTier: "workstation",
      tflops: 54.2,
      unifiedMemory: true,
      stores: [
        {
          tier: "Unified",
          name: "DRAM+VRAM",
          totalBytes: 128 * 1024 ** 3,
          availableBytes: 96 * 1024 ** 3,
          bandwidthBps: 546_000_000_000,
        },
      ],
    }));

    expect(await h.exec("hardware")).toBe(0);
    expect(h.stdout).toContain("Apple M4 Max");
    expect(h.stdout).toContain("546.0 GB/s");

    h.clearOutput();
    expect(await h.exec("devices", "set", "0", "1")).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("devices.set");
    expect(h.transport.calls.at(-1)?.params["selection"]).toEqual(["0", "1"]);

    h.clearOutput();
    expect(
      await h.exec(
        "memory",
        "set",
        "--ram-max",
        "32G",
        "--ram-reserve",
        "4GiB",
        "--vram-max",
        "16GiB",
        "--vram-reserve",
        "512M",
      ),
    ).toBe(0);
    const memCall = h.transport.calls.at(-1)!;
    expect(memCall.method).toBe("memory.limits.set");
    expect(memCall.params["ramMaxBytes"]).toBe(32 * 1024 ** 3);
    expect(memCall.params["ramReserveBytes"]).toBe(4 * 1024 ** 3);
    expect(memCall.params["vramMaxBytes"]).toBe(16 * 1024 ** 3);
    expect(memCall.params["vramReserveBytes"]).toBe(512 * 1024 ** 2);

    h.clearOutput();
    expect(await h.exec("memory", "reset")).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("memory.limits.reset");

    h.transport.on("system.doctor", () => ({
      ok: true,
      checks: [
        { name: "3-Tier Scheduler", status: "pass", message: "Healthy" },
        { name: "Apache Iceberg v3", status: "pass", message: "Format v3 active" },
      ],
    }));
    h.clearOutput();
    expect(await h.exec("doctor")).toBe(0);
    expect(h.stdout).toContain("PASS");
    expect(h.stdout).toContain("Apache Iceberg v3");
  });

  it("executes models list, recommend, show/plan, pull, context, drafter, and sampling", async () => {
    const h = createTestHarness();
    h.transport.on("models.list", () => ({
      models: [
        {
          id: "qwen3-14b-q4_k_m",
          family: "qwen3",
          quant: "Q4_K_M",
          paramsMillions: 14800,
          placementMode: "VRAM",
          tokPerSec: 61.5,
          activeContext: 65536,
          maxContext: 131072,
          kvPrecision: "FP8",
          loaded: true,
        },
      ],
    }));
    h.transport.on("models.recommend", () => ({
      recommendations: [
        {
          rank: 1,
          intelligenceIndex: 82,
          id: "qwen3-30b-a3b-q4_k_m",
          family: "qwen3_moe",
          quant: "Q4_K_M",
          paramsMillions: 30500,
          placementMode: "VRAM+DRAM",
          tokPerSec: 47.2,
          activeContext: 65536,
          maxContext: 262144,
        },
      ],
    }));
    h.transport.on("models.show", () => ({
      id: "deepseek-v3-lite-moe",
      family: "deepseek_moe",
      quant: "Q4_K_M",
      paramsMillions: 67000,
      placement: {
        mode: "3-Tier Hybrid",
        tokPerSec: 24.8,
        vramBytes: 16 * 1024 ** 3,
        dramBytes: 16 * 1024 ** 3,
        nvmeBytes: 8 * 1024 ** 3,
        vramLayers: 28,
        dramLayers: 24,
        nvmeLayers: 10,
        totalLayers: 62,
        residentMoeExpertsPct: 84.5,
        negotiatedContext: 65536,
        kvPrecision: "FP8",
        speculativeMethod: "ngram-4",
      },
      maxContext: 262144,
      header: {
        format: "GGUF v3",
        tensorCount: 742,
      },
    }));

    expect(await h.exec("models", "list")).toBe(0);
    expect(h.stdout).toContain("qwen3-14b-q4_k_m");
    expect(h.stdout).toContain("64K of 128K");

    h.clearOutput();
    expect(await h.exec("models", "recommend", "--min-speed", "15")).toBe(0);
    expect(h.stdout).toContain("qwen3-30b-a3b-q4_k_m");
    expect(h.transport.calls.at(-1)?.params["minSpeed"]).toBe(15);

    h.clearOutput();
    expect(await h.exec("models", "plan", "deepseek-v3-lite-moe")).toBe(0);
    expect(h.stdout).toContain("3-Tier Hybrid");
    expect(h.stdout).toContain("84.5% hot in fast tiers");
    expect(h.stdout).toContain("GGUF v3");

    h.clearOutput();
    expect(await h.exec("pull", "qwen3-8b", "--drafter", "qwen3-0.6b", "--context", "64K")).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("models.pull");
    expect(h.transport.calls.at(-1)?.params["context"]).toBe(65536);

    h.clearOutput();
    expect(await h.exec("models", "context", "qwen3-8b", "256k")).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("models.context");
    expect(h.transport.calls.at(-1)?.params["context"]).toBe(262144);

    h.clearOutput();
    expect(await h.exec("models", "drafter", "qwen3-8b", "ngram")).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("models.drafter");

    h.clearOutput();
    expect(
      await h.exec("models", "sampling", "qwen3-8b", "--temperature", "0.25", "--top-p", "0.9"),
    ).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("models.sampling");
    expect(h.transport.calls.at(-1)?.params["temperature"]).toBe(0.25);
  });

  it("executes engine status, ledger, flex, goal, finetune, and benchmark", async () => {
    const h = createTestHarness();
    h.transport.on("engine.ledger", () => ({
      stores: [
        {
          name: "VRAM",
          committedBytes: 12 * 1024 ** 3,
          cacheBytes: 3 * 1024 ** 3,
          capacityBytes: 24 * 1024 ** 3,
        },
      ],
      entries: [
        {
          owner: "qwen3-8b:prefix-kv",
          kind: "cache",
          tier: "VRAM",
          bytes: 512 * 1024 ** 2,
          secondsSavedPerByte: 1.4e-8,
        },
      ],
    }));

    expect(await h.exec("engine", "status")).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("engine.status");

    h.clearOutput();
    expect(await h.exec("engine", "ledger")).toBe(0);
    expect(h.stdout).toContain("qwen3-8b:prefix-kv");
    expect(h.stdout).toContain("1.40e-8");

    h.clearOutput();
    expect(await h.exec("engine", "flex")).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("engine.flex");

    h.clearOutput();
    expect(await h.exec("engine", "goal", "low_latency")).toBe(0);
    expect(h.transport.calls.at(-1)?.params["goal"]).toBe("low_latency");

    h.clearOutput();
    expect(await h.exec("finetune", "--source", "qwen3-8b", "--target", "qwen3-8b-proj", "--preset", "shrink", "--bits", "4")).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("engine.improve");
    expect(h.transport.calls.at(-1)?.params["bits"]).toBe(4);
  });

  it("executes agents list, tree, new, fork, child, route, and streaming ask", async () => {
    const h = createTestHarness();
    h.transport.on("agents.tree", () => ({
      id: "01940000-0000-7000-8000-000000000001",
      name: "root-orchestrator",
      model: "qwen3-32b",
      children: [
        {
          id: "01940000-0000-7000-8000-000000000002",
          name: "sql-specialist",
          specialty: "sql",
          model: "qwen3-14b",
        },
        {
          id: "01940000-0000-7000-8000-000000000003",
          name: "rust-specialist",
          specialty: "rust",
          model: "qwen3-coder-30b",
        },
      ],
    }));

    expect(await h.exec("agents", "list")).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("agents.list");

    h.clearOutput();
    expect(await h.exec("agents", "tree")).toBe(0);
    expect(h.stdout).toContain("root-orchestrator");
    expect(h.stdout).toContain("├── sql-specialist");
    expect(h.stdout).toContain("└── rust-specialist");

    h.clearOutput();
    expect(await h.exec("agents", "new", "data-engineer", "--model", "qwen3-14b")).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("agents.create");

    h.clearOutput();
    expect(await h.exec("agents", "fork", "data-engineer-v2", "--from", "data-engineer")).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("agents.fork");

    h.clearOutput();
    expect(
      await h.exec("agents", "child", "add", "--agent", "data-engineer", "--name", "iceberg-bot", "--specialty", "iceberg"),
    ).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("agents.child");
    expect(h.transport.calls.at(-1)?.params["action"]).toBe("add");

    h.clearOutput();
    expect(await h.exec("agents", "route", "Compact Iceberg v3 partition manifests")).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("agents.route");

    h.clearOutput();
    expect(await h.exec("ask", "Explain", "3-tier", "placement")).toBe(0);
    expect(h.transport.streamCalls).toHaveLength(1);
    expect(h.transport.streamCalls[0]?.prompt).toBe("Explain 3-tier placement");
    expect(h.stdout).toContain("Hello from Yggdryl 3-Tier Engine!");
  });

  it("executes data read, write across all 6 I/O modes + BySelector (@file & stdin), and convert", async () => {
    const tmp = await mkdtemp(path.join(os.tmpdir(), "yggdryl-data-test-"));
    tempDirs.push(tmp);
    const jsonFile = path.join(tmp, "events.json");
    await writeFile(
      jsonFile,
      JSON.stringify([
        { id: "e1", ts_ns: 100, val: 42 },
        { id: "e2", ts_ns: 200, val: 99 },
      ]),
      "utf8",
    );

    const h = createTestHarness({ cwd: tmp });
    h.transport.on("data.read", () => ({
      rows: [{ id: "e1", val: 42 }],
    }));

    expect(
      await h.exec(
        "data",
        "read",
        "./lake/events.parquet",
        "--where",
        "val > 10",
        "--select",
        "id,val",
        "--by",
        "id",
        "--order-by",
        "ts_ns",
        "--keep",
        "last",
        "--style",
        "markdown",
      ),
    ).toBe(0);
    expect(h.stdout).toContain("| id | val |");

    for (const mode of [
      "append",
      "overwrite",
      "overwrite-range",
      "append-by",
      "merge-by",
      "error-if-exists",
    ] as const) {
      h.clearOutput();
      const code = await h.exec(
        "data",
        "write",
        "./lake/events.parquet",
        "--input",
        `@${jsonFile}`,
        "--mode",
        mode,
        "--by",
        "id",
        "--order-by",
        "ts_ns",
        "--keep",
        "last",
      );
      expect(code).toBe(0);
      const last = h.transport.calls.at(-1)!;
      expect(last.method).toBe("data.write");
      expect(last.params["mode"]).toBe(mode);
      expect(last.params["by"]).toBe("id");
      expect(last.params["orderBy"]).toBe("ts_ns");
      expect(last.params["keep"]).toBe("last");
      expect(last.params["rows"]).toHaveLength(2);
    }

    // Test piped stdin JSONL support
    const stdinHarness = createTestHarness({
      stdin: '{"id":"s1","v":1}\n{"id":"s2","v":2}\n',
      isTTY: false,
    });
    expect(await stdinHarness.exec("data", "write", "dram://staging", "--mode", "append")).toBe(0);
    expect(stdinHarness.transport.calls.at(-1)?.params["rows"]).toEqual([
      { id: "s1", v: 1 },
      { id: "s2", v: 2 },
    ]);

    h.clearOutput();
    expect(
      await h.exec(
        "data",
        "convert",
        "./raw.jsonl",
        "s3://lake/events",
        "--target-format",
        "iceberg",
        "--mode",
        "merge-by",
        "--by",
        "id,region",
        "--keep",
        "last",
      ),
    ).toBe(0);
    const convCall = h.transport.calls.at(-1)!;
    expect(convCall.method).toBe("data.convert");
    expect(convCall.params["mode"]).toBe("merge-by");
    expect(convCall.params["by"]).toEqual(["id", "region"]);
  });

  it("executes sql, iceberg v3 commands, uri, ai-memory, dram, cloud, mcp, and config", async () => {
    const h = createTestHarness();
    h.transport.on("sql.query", () => ({
      rows: [{ tier: "enterprise", n: 12 }],
    }));

    expect(
      await h.exec(
        "sql",
        "SELECT tier, COUNT(*) AS n FROM users GROUP BY 1",
        "--bind",
        "users=s3://lake/users.parquet",
      ),
    ).toBe(0);
    expect(h.transport.calls.at(-1)?.params["bindings"]).toEqual({
      users: "s3://lake/users.parquet",
    });
    expect(h.stdout).toContain("enterprise");

    h.clearOutput();
    expect(
      await h.exec(
        "iceberg",
        "query",
        "s3://lake/ice_events",
        "--where",
        "ts_ns > 0",
        "--branch",
        "main",
      ),
    ).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("iceberg.query");

    h.clearOutput();
    expect(
      await h.exec("iceberg", "delete-where", "s3://lake/ice_events", "--where", "expired = true"),
    ).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("iceberg.delete_where");

    h.clearOutput();
    expect(await h.exec("uri", "arn:aws:s3:::yggdryl-lake/events.parquet")).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("uri.inspect");

    h.clearOutput();
    expect(await h.exec("ai-memory", "remember", "Use 64-bit UTC nanosecond timestamps", "--category", "fact")).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("ai_memory.remember");

    h.clearOutput();
    expect(await h.exec("dram", "status")).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("dram.status");

    h.clearOutput();
    expect(await h.exec("mcp", "call", "sql_query", "--args", '{"query":"SELECT 1"}')).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("mcp.call");
    expect(h.transport.calls.at(-1)?.params["arguments"]).toEqual({ query: "SELECT 1" });

    h.clearOutput();
    expect(await h.exec("config", "set", "scheduler.goal", "low_latency")).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("config.set");
  });

  it("communicates with a real HTTP JSON-RPC + SSE daemon and resolves binary/state paths", async () => {
    const tmp = await mkdtemp(path.join(os.tmpdir(), "yggdryl-daemon-http-"));
    tempDirs.push(tmp);

    // Verify binary & state file resolution order
    expect(
      resolveDaemonBinary({ YGGDRYL_DAEMON_BIN: "/custom/yggdryl-daemon" }, tmp),
    ).toBe("/custom/yggdryl-daemon");
    expect(
      resolveDaemonStateFile({ YGGDRYL_HOME_CACHE: tmp }),
    ).toBe(path.join(tmp, "daemon.json"));

    const server = http.createServer((req, res) => {
      if (req.method === "GET" && req.url === "/health") {
        res.writeHead(200, { "Content-Type": "application/json" });
        res.end(
          JSON.stringify({
            status: "ok",
            pid: 4242,
            version: "0.1.0",
            activeModel: "smollm2-135m-q4",
          }),
        );
        return;
      }

      if (req.method === "POST" && req.url === "/api/rpc") {
        let body = "";
        req.on("data", (c: Buffer) => {
          body += c.toString("utf8");
        });
        req.on("end", () => {
          const rpc = JSON.parse(body) as { id: number; method: string; params: Record<string, unknown> };
          if (rpc.method === "test.fail") {
            res.writeHead(200, { "Content-Type": "application/json" });
            res.end(
              JSON.stringify({
                jsonrpc: "2.0",
                id: rpc.id,
                error: { code: -32602, message: "Invalid test parameter" },
              }),
            );
            return;
          }
          res.writeHead(200, { "Content-Type": "application/json" });
          res.end(
            JSON.stringify({
              jsonrpc: "2.0",
              id: rpc.id,
              result: {
                echoMethod: rpc.method,
                uri: rpc.params["uri"],
                scheme: "s3",
                kind: "URL",
              },
            }),
          );
        });
        return;
      }

      if (req.method === "POST" && req.url === "/api/chat/stream") {
        res.writeHead(200, { "Content-Type": "text/event-stream" });
        res.write('data: {"type":"delta","delta":"Streamed "}\n\n');
        res.write('data: {"type":"delta","delta":"via SSE!"}\n\n');
        res.write('data: {"type":"done","stats":{"outputTokens":4,"tokPerSec":88.5}}\n\n');
        res.end();
        return;
      }

      res.writeHead(404);
      res.end();
    });

    await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", () => resolve()));
    const addressInfo = server.address() as { port: number };
    const endpoint = `http://127.0.0.1:${addressInfo.port}`;

    try {
      await writeFile(
        path.join(tmp, "daemon.json"),
        JSON.stringify({
          pid: 4242,
          version: "0.1.0",
          address: `127.0.0.1:${addressInfo.port}`,
          endpoint,
          openaiEndpoint: `${endpoint}/v1`,
          mcpEndpoint: `${endpoint}/mcp`,
        }),
        "utf8",
      );

      const env = { YGGDRYL_HOME_CACHE: tmp, NO_COLOR: "1" };
      const manager = new DaemonManager(env, tmp);
      const client = new DaemonClient(manager, env);

      const health = await client.health();
      expect(health?.ok).toBe(true);
      expect(health?.activeModel).toBe("smollm2-135m-q4");

      await expect(client.call("test.fail", {})).rejects.toBeInstanceOf(DaemonRpcError);

      let outBuf = "";
      const liveCtx = new CliContext({
        transport: client,
        daemon: manager,
        env,
        noColor: true,
        isTTY: false,
        stdout: { write: (s) => { outBuf += s; } },
        stderr: { write: (s) => { outBuf += s; } },
      });

      const { runCli } = await import("../src/program.js");
      expect(await runCli(["node", "yggdryl", "uri", "s3://lake/t.parquet", "--json"], liveCtx)).toBe(0);
      expect(JSON.parse(outBuf)).toMatchObject({
        echoMethod: "uri.inspect",
        scheme: "s3",
      });

      outBuf = "";
      expect(await runCli(["node", "yggdryl", "ask", "Test SSE"], liveCtx)).toBe(0);
      expect(outBuf).toContain("Streamed via SSE!");
      expect(outBuf).toContain("88.5 tok/s");
    } finally {
      await new Promise<void>((resolve) => server.close(() => resolve()));
    }
  });

  it("executes models register, load (autoServe), stop, rm (-32601 fallback), hide/unhide, folders, and families", async () => {
    const h = createTestHarness();
    h.transport.on("models.rm", () => {
      throw new DaemonRpcError("models.rm", -32601, "Method not found");
    });
    h.transport.on("models.remove", (p) => ({ removed: p["id"] }));
    h.transport.on("models.families", () => ({
      families: [{ name: "qwen3", attention: "GQA", moe: true }],
    }));

    expect(
      await h.exec(
        "models",
        "register",
        "local-qwen",
        "file:///models/qwen.gguf",
        "--family",
        "qwen3",
        "--precision",
        "Q4_K_M",
        "--params",
        "8000",
        "--context",
        "128K",
      ),
    ).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("models.register");
    expect(h.transport.calls.at(-1)?.params["context"]).toBe(131072);

    expect(await h.exec("models", "load", "local-qwen", "--context", "64K")).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("models.load");
    expect(h.transport.calls.at(-1)?.options?.autoServe).toBe(true);

    expect(await h.exec("models", "stop", "local-qwen")).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("models.stop");

    expect(await h.exec("models", "rm", "local-qwen")).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("models.remove");

    expect(await h.exec("models", "hide", "local-qwen")).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("models.hide");

    expect(await h.exec("models", "unhide", "local-qwen")).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("models.unhide");

    expect(await h.exec("models", "folders", "add", "/mnt/models")).toBe(0);
    expect(h.transport.calls.at(-1)?.params).toMatchObject({ action: "add", path: "/mnt/models" });

    h.clearOutput();
    expect(await h.exec("models", "families")).toBe(0);
    expect(h.stdout).toContain("qwen3");
  });

  it("executes data schema, stats, ls, glob, compress, decompress, and zip pack/list/unpack", async () => {
    const h = createTestHarness();
    h.transport.on("data.schema", () => ({
      fields: [{ id: 1, name: "ts_ns", dataType: "Timestamp(Nanosecond, UTC)", nullable: false }],
    }));
    h.transport.on("data.stats", () => ({
      format: "parquet",
      rowCount: 1024,
      sizeBytes: 65536,
      columns: [{ name: "ts_ns", type: "Int64", nullCount: 0, min: "10", max: "99" }],
    }));

    expect(await h.exec("data", "schema", "./events.parquet")).toBe(0);
    expect(h.stdout).toContain("Timestamp(Nanosecond, UTC)");

    h.clearOutput();
    expect(await h.exec("data", "stats", "./events.parquet")).toBe(0);
    expect(h.stdout).toContain("1024");

    expect(await h.exec("data", "ls", "s3://lake/events", "--recursive")).toBe(0);
    expect(h.transport.calls.at(-1)?.params["recursive"]).toBe(true);

    expect(await h.exec("data", "glob", "s3://lake/**/*.parquet")).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("data.glob");

    expect(await h.exec("data", "compress", "./a.jsonl", "./a.jsonl.zst", "--codec", "zstd", "--level", "best")).toBe(0);
    expect(h.transport.calls.at(-1)?.params["codec"]).toBe("zstd");

    expect(await h.exec("data", "decompress", "./a.jsonl.zst", "./a.jsonl")).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("data.decompress");

    expect(await h.exec("data", "zip", "pack", "./bundle.zip", "./a.jsonl", "./b.jsonl")).toBe(0);
    expect(h.transport.calls.at(-1)?.params).toMatchObject({
      action: "pack",
      archive: "./bundle.zip",
      sources: ["./a.jsonl", "./b.jsonl"],
    });

    expect(await h.exec("data", "zip", "list", "./bundle.zip")).toBe(0);
    expect(await h.exec("data", "zip", "unpack", "./bundle.zip", "./extracted")).toBe(0);
  });

  it("executes all Apache Iceberg v3 metadata, maintenance, branch, tag, and property commands", async () => {
    const h = createTestHarness();
    const uri = "s3://lake/ice_table";

    for (const sub of [
      "schema",
      "stats",
      "properties",
      "partition-spec",
      "branches",
      "snapshots",
      "explain",
    ] as const) {
      expect(await h.exec("iceberg", sub, uri)).toBe(0);
    }

    expect(await h.exec("iceberg", "compact", uri, "--target-size", "128MiB")).toBe(0);
    expect(h.transport.calls.at(-1)?.params["targetSizeBytes"]).toBe(128 * 1024 ** 2);

    expect(await h.exec("iceberg", "expire", uri, "--retain-last", "5")).toBe(0);
    expect(h.transport.calls.at(-1)?.params["retainLast"]).toBe(5);

    expect(await h.exec("iceberg", "create-branch", uri, "dev-branch")).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("iceberg.create_branch");

    expect(await h.exec("iceberg", "create-tag", uri, "v1.0")).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("iceberg.create_tag");

    expect(await h.exec("iceberg", "set-property", uri, "write.parquet.compression-codec", "zstd")).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("iceberg.set_property");

    expect(await h.exec("iceberg", "update-partition-spec", uri, "hour(ts_ns)", "bucket(16,id)")).toBe(0);
    expect(h.transport.calls.at(-1)?.params["spec"]).toEqual(["hour(ts_ns)", "bucket(16,id)"]);
  });

  it("executes extended agent workflows, ai-memory, dram, hf, aws, mcp, and config operations", async () => {
    const h = createTestHarness();

    expect(await h.exec("agents", "mode", "guided", "--agent", "root")).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("agents.mode");

    expect(await h.exec("agents", "tune", "--agent", "root", "--context", "128K", "--temperature", "0.3")).toBe(0);
    expect(h.transport.calls.at(-1)?.params["context"]).toBe(131072);

    expect(await h.exec("agents", "delegate", "Write SQL", "--to", "sql-bot")).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("agents.delegate");

    expect(await h.exec("agents", "optimize")).toBe(0);
    expect(await h.exec("agents", "history", "--limit", "5")).toBe(0);
    expect(await h.exec("agents", "undo")).toBe(0);
    expect(await h.exec("agents", "clear")).toBe(0);
    expect(await h.exec("agents", "consolidate", "--target", "qwen3-spec")).toBe(0);
    expect(await h.exec("agents", "reflections")).toBe(0);
    expect(await h.exec("agents", "moe", "Design 3-tier cache")).toBe(0);
    expect(await h.exec("agents", "gc", "--ttl", "3600")).toBe(0);
    expect(await h.exec("agents", "rm", "temp-agent")).toBe(0);

    expect(await h.exec("ai-memory", "stats")).toBe(0);
    expect(await h.exec("ai-memory", "recall", "nanosecond")).toBe(0);
    expect(await h.exec("ai-memory", "audit")).toBe(0);
    expect(await h.exec("ai-memory", "training")).toBe(0);
    expect(await h.exec("ai-memory", "branches")).toBe(0);
    expect(await h.exec("ai-memory", "compact")).toBe(0);
    expect(await h.exec("dram", "gc")).toBe(0);

    expect(await h.exec("hf", "status")).toBe(0);
    expect(await h.exec("hf", "login", "--token", "hf_test_token")).toBe(0);
    expect(await h.exec("hf", "logout")).toBe(0);
    expect(await h.exec("aws", "status")).toBe(0);

    expect(await h.exec("mcp", "tools")).toBe(0);
    expect(await h.exec("mcp", "resources")).toBe(0);
    expect(await h.exec("mcp", "prompts")).toBe(0);
    expect(await h.exec("mcp", "config", "--client", "codex")).toBe(0);

    expect(await h.exec("config", "show")).toBe(0);
    expect(await h.exec("config", "save")).toBe(0);
    expect(await h.exec("config", "reset")).toBe(0);
  });

  it("falls back to Strategy C direct one-shot CLI execution when HTTP daemon is offline", async () => {
    const tmp = await mkdtemp(path.join(os.tmpdir(), "yggdryl-strategy-c-"));
    tempDirs.push(tmp);

    // Create a cross-platform fake yggdryl-daemon executable (.cmd on win32, .sh on unix)
    const jsPath = path.join(tmp, "fake-daemon.mjs");
    await writeFile(
      jsPath,
      `const args = process.argv.slice(2);
const methodIdx = args.indexOf("--method");
const paramsIdx = args.indexOf("--params");
const method = methodIdx >= 0 ? args[methodIdx + 1] : "unknown";
const params = paramsIdx >= 0 ? JSON.parse(args[paramsIdx + 1]) : {};
console.log(JSON.stringify({ jsonrpc: "2.0", id: 1, result: { strategy: "direct-cli", method, params } }));
`,
      "utf8",
    );

    const env = {
      YGGDRYL_DAEMON_BIN: jsPath,
      YGGDRYL_HOME_CACHE: tmp,
      YGGDRYL_DAEMON_URL: "http://127.0.0.1:1", // unreachable port to trigger Strategy C
    };
    const manager = new DaemonManager(env, tmp);
    const client = new DaemonClient(manager, env);

    const res = await client.call<Record<string, unknown>>("uri.inspect", {
      uri: "dram://fast_table",
    });
    expect(res).toEqual({
      strategy: "direct-cli",
      method: "uri.inspect",
      params: { uri: "dram://fast_table" },
    });
  });

  it("executes all 12 yggdryl fs subcommands (ls, glob, cat CP-1252, put, cp, mv, rm, stat <65 KB headers, hash, compress, decompress, zip)", async () => {
    const h = createTestHarness();
    h.transport.on("fs.ls", () => ({ entries: [{ uri: "s3://lake/a.parquet", size_bytes: 2048 }] }));
    h.transport.on("fs.glob", () => ({ matches: ["s3://lake/a.parquet"] }));
    h.transport.on("fs.cat", () => ({
      uri: "./legacy.txt",
      text: "Smart\x93Quotes\x94 \x80100",
      byte_length: 18,
      media_type: "text/plain",
      xxh3_64: "deadbeef01020304",
    }));
    h.transport.on("fs.put", () => ({ uri: "s3://lake/note.txt", bytes_written: 12, xxh3_64: "cafebabe" }));
    h.transport.on("fs.cp", () => ({ source: "./a", target: "s3://lake/a", files_copied: 3, bytes_copied: 8192 }));
    h.transport.on("fs.mv", () => ({ source: "./a", target: "./b", moved: true }));
    h.transport.on("fs.rm", () => ({ uri: "./b", deleted: true }));
    h.transport.on("fs.stat", () => ({
      uri: "s3://lake/a.parquet",
      exists: true,
      media_type: "application/vnd.apache.parquet",
      byte_length: 4096,
      xxh3_64: "1122334455667788",
      headers: { "content-type": "application/vnd.apache.parquet", etag: "\"abc\"" },
    }));
    h.transport.on("fs.hash", () => ({
      uri: "./weights.gguf",
      xxh3_64: "0123456789abcdef",
      xxh3_128: "0123456789abcdef0123456789abcdef",
      bytes: 1048576,
    }));

    expect(await h.exec("fs", "ls", "s3://lake/", "-r")).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("fs.ls");
    expect(h.stdout).toContain("s3://lake/a.parquet");

    expect(await h.exec("fs", "glob", "s3://lake/**/*.parquet")).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("fs.glob");

    h.clearOutput();
    expect(await h.exec("fs", "cat", "./legacy.txt", "--max-bytes", "4096")).toBe(0);
    expect(h.stdout).toContain("Smart\u201CQuotes\u201D \u20AC100");

    h.clearOutput();
    expect(await h.exec("fs", "put", "s3://lake/note.txt", "-c", "hello lake")).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("fs.put");
    expect(h.stdout).toContain("cafebabe");

    expect(await h.exec("fs", "cp", "./a", "s3://lake/a", "-r")).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("fs.cp");

    expect(await h.exec("fs", "mv", "./a", "./b")).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("fs.mv");

    expect(await h.exec("fs", "rm", "./b", "-r")).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("fs.rm");

    h.clearOutput();
    expect(await h.exec("fs", "stat", "s3://lake/a.parquet")).toBe(0);
    expect(h.stdout).toContain("application/vnd.apache.parquet");
    expect(h.stdout).toContain("etag");

    h.clearOutput();
    expect(await h.exec("fs", "hash", "./weights.gguf", "--seed", "42")).toBe(0);
    expect(h.transport.calls.at(-1)?.params["seed"]).toBe(42);
    expect(h.stdout).toContain("0123456789abcdef0123456789abcdef");

    expect(await h.exec("fs", "compress", "./a.jsonl", "./a.jsonl.zst", "--codec", "zstd")).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("fs.compress");

    expect(await h.exec("fs", "decompress", "./a.jsonl.zst", "./a.jsonl")).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("fs.decompress");

    expect(await h.exec("fs", "zip", "list", "./archive.zip")).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("fs.zip");
  });

  it("executes all yggdryl table subcommands including Excel --sheet and table compact, plus URI-SQL DML & --install-duckdb-ext", async () => {
    const h = createTestHarness();
    h.transport.on("table.read", () => ({
      rows: [{ quarter: "Q1", revenue: 125000 }],
    }));
    h.transport.on("table.compact", () => ({
      uri: "./lake/events",
      files_written: 2,
    }));

    expect(
      await h.exec("table", "head", "./finance.xlsx", "--format", "excel", "--sheet", "Revenue", "--limit", "5"),
    ).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("table.read");
    expect(h.transport.calls.at(-1)?.params["sheet"]).toBe("Revenue");
    expect(h.stdout).toContain("125000");

    expect(
      await h.exec("table", "write", "./finance.xlsx", "--sheet", "Summary", "--input", '[{"ok":true}]', "--mode", "overwrite"),
    ).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("table.write");
    expect(h.transport.calls.at(-1)?.params["sheet"]).toBe("Summary");

    expect(
      await h.exec("table", "convert", "./finance.xlsx", "./revenue.parquet", "--source-sheet", "Revenue"),
    ).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("table.convert");
    expect(h.transport.calls.at(-1)?.params["source_sheet"]).toBe("Revenue");

    expect(await h.exec("table", "schema", "./finance.xlsx", "--sheet", "Revenue")).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("table.schema");

    expect(await h.exec("table", "stats", "./finance.xlsx", "--sheet", "Revenue")).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("table.stats");

    h.clearOutput();
    expect(await h.exec("table", "compact", "./lake/events", "--chunk-rows", "131072")).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("table.compact");
    expect(h.transport.calls.at(-1)?.params["target_chunk_rows"]).toBe(131072);
    expect(h.stdout).toContain("2 file(s) written");

    // URI-native SQL DML (MERGE INTO) without --bind or --out
    h.transport.on("sql.query", () => ({
      dml: true,
      target_uri: "./mart_revenue.parquet",
      mode: "merge_by",
      rows_affected: 18,
      write_report: { rows_written: 18, bytes_written: 4096 },
    }));
    h.clearOutput();
    expect(
      await h.exec(
        "sql",
        "MERGE INTO './mart_revenue.parquet' AS m USING './staging.arrow' AS s ON m.id = s.id WHEN MATCHED THEN UPDATE SET * WHEN NOT MATCHED THEN INSERT *",
      ),
    ).toBe(0);
    expect(h.stdout).toContain("./mart_revenue.parquet");
    expect(h.stdout).toContain("18 row(s) affected");

    // DuckDB extension installation info
    h.clearOutput();
    expect(await h.exec("sql", "--install-duckdb-ext")).toBe(0);
    expect(h.stdout).toContain("yggdryl_scan");
    expect(h.stdout).toContain("yggdryl docs show duckdb-ext");
  });

  it("executes aws iam (CRUD + interactive ensure-permissions [y/N]), aws sso (PKCE loopback redirect), aws bedrock, and models list --provider", async () => {
    const { startLoopbackOidcRedirectServer } = await import("../src/commands/cloud-runtime.js");
    const { shouldRouteModelsListToDaemon } = await import("../src/server/wasm-interop.js");

    // 1. Verify AWS models.list daemon routing heuristic
    expect(shouldRouteModelsListToDaemon({ provider: "aws" }, {})).toBe(true);
    expect(shouldRouteModelsListToDaemon({ provider: "bedrock" }, {})).toBe(true);
    expect(shouldRouteModelsListToDaemon({ provider: "sagemaker" }, {})).toBe(true);
    expect(shouldRouteModelsListToDaemon({ provider: "local" }, { AWS_ACCESS_KEY_ID: "AKIA..." })).toBe(false);
    expect(shouldRouteModelsListToDaemon({}, { AWS_PROFILE: "prod" })).toBe(true);

    // 2. Verify live OIDC PKCE loopback HTTP redirect listener
    const loopback = await startLoopbackOidcRedirectServer({ expectedState: "csrf-123" });
    const cbPromise = loopback.waitForCallback();
    const cbResp = await fetch(`${loopback.redirectUri}?code=auth_code_xyz&state=csrf-123`);
    expect(cbResp.status).toBe(200);
    expect(await cbResp.text()).toContain("Yggdryl AWS SSO Authenticated");
    const captured = await cbPromise;
    expect(captured).toEqual({ code: "auth_code_xyz", state: "csrf-123" });

    // 3. Verify aws iam commands + ensure-permissions interactive decline & confirm
    const hDecline = createTestHarness({ stdin: "n\n", isTTY: true });
    hDecline.transport.on("aws.iam", (p) => ({
      principal: "arn:aws:iam::123456789012:user/dev",
      target_type: "user",
      policy_name: "YggdrylRuntimePermissions",
      missing_actions: ["bedrock:ListFoundationModels", "s3tables:ListTableBuckets"],
      diff: "+ bedrock:ListFoundationModels\n+ s3tables:ListTableBuckets",
      applied: Boolean(p["apply"]),
    }));
    expect(await hDecline.exec("aws", "iam", "ensure-permissions")).toBe(0);
    expect(hDecline.transport.calls).toHaveLength(1);
    expect(hDecline.transport.calls[0]?.params["apply"]).toBe(false);
    expect(hDecline.stdout).toContain("Aborted");

    const hConfirm = createTestHarness({ stdin: "y\n", isTTY: true });
    hConfirm.transport.on("aws.iam", (p) => ({
      principal: "arn:aws:iam::123456789012:user/dev",
      target_type: "user",
      policy_name: "YggdrylRuntimePermissions",
      diff: "+ bedrock:InvokeModel",
      applied: Boolean(p["apply"]),
    }));
    expect(await hConfirm.exec("aws", "iam", "ensure-permissions", "--extra-buckets", "lake-a,lake-b")).toBe(0);
    expect(hConfirm.transport.calls).toHaveLength(2);
    expect(hConfirm.transport.calls[0]?.params["apply"]).toBe(false);
    expect(hConfirm.transport.calls[1]?.params["apply"]).toBe(true);
    expect(hConfirm.transport.calls[1]?.params["extra_buckets"]).toEqual(["lake-a", "lake-b"]);
    expect(hConfirm.stdout).toContain("Applied IAM policy");

    // 4. Verify IAM CRUD, SSO login/accounts/roles/assume-role, Bedrock models/test, and models list --provider aws
    const h = createTestHarness();
    expect(await h.exec("aws", "iam", "whoami")).toBe(0);
    expect(h.transport.calls.at(-1)?.params["action"]).toBe("whoami");

    expect(await h.exec("aws", "iam", "users", "create", "alice")).toBe(0);
    expect(h.transport.calls.at(-1)?.params).toMatchObject({ action: "create-user", user_name: "alice" });

    expect(await h.exec("aws", "iam", "roles", "list")).toBe(0);
    expect(h.transport.calls.at(-1)?.params["action"]).toBe("list-roles");

    expect(
      await h.exec("aws", "sso", "login", "--start-url", "https://org.awsapps.com/start", "--sso-region", "us-east-1", "--no-browser"),
    ).toBe(0);
    expect(h.transport.calls.at(-1)?.method).toBe("aws.sso");
    expect(h.transport.calls.at(-1)?.params).toMatchObject({
      action: "login",
      start_url: "https://org.awsapps.com/start",
      sso_region: "us-east-1",
      open_browser: false,
    });

    expect(await h.exec("aws", "sso", "accounts")).toBe(0);
    expect(await h.exec("aws", "sso", "roles", "--account-id", "123456789012")).toBe(0);
    expect(await h.exec("aws", "sso", "assume-role", "--role-arn", "arn:aws:iam::123456789012:role/Admin")).toBe(0);

    h.transport.on("aws.bedrock", (p) => {
      if (p["action"] === "test") {
        return { model_id: "amazon.nova-micro-v1:0", output: "Bedrock live!", latency_ms: 142 };
      }
      return {
        models: [{ model_id: "amazon.nova-micro-v1:0", provider_name: "Amazon", model_name: "Nova Micro" }],
        profiles: [{ inference_profile_id: "us.anthropic.claude-3-5-haiku-20241022-v1:0", name: "US Claude Haiku" }],
        sagemaker_endpoints: [{ endpoint_name: "yggdryl-qwen-ep", endpoint_status: "InService" }],
      };
    });

    h.clearOutput();
    expect(await h.exec("aws", "bedrock", "models")).toBe(0);
    expect(h.stdout).toContain("amazon.nova-micro-v1:0");
    expect(h.stdout).toContain("us.anthropic.claude-3-5-haiku-20241022-v1:0");
    expect(h.stdout).toContain("yggdryl-qwen-ep");

    h.clearOutput();
    expect(await h.exec("aws", "bedrock", "test")).toBe(0);
    expect(h.stdout).toContain("Bedrock live!");

    h.transport.on("models.list", (p) => ({
      models: [
        {
          id: "amazon.nova-micro-v1:0",
          family: "nova",
          provider: String(p["provider"] ?? "aws"),
          location: { kind: "aws_bedrock" },
          maxContext: 128000,
        },
      ],
    }));
    h.clearOutput();
    expect(await h.exec("models", "list", "--provider", "aws")).toBe(0);
    expect(h.transport.calls.at(-1)?.params["provider"]).toBe("aws");
    expect(h.stdout).toContain("AWS Bedrock");
  });
});
