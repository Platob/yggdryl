import { accessSync, constants as fsConstants } from "node:fs";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import { pathToFileURL } from "node:url";
import { afterAll, beforeAll, describe, expect, it } from "vitest";
import { CliContext } from "../src/lib/context.js";
import { runCli } from "../src/program.js";
import { resolveDaemonBinary } from "../src/server/daemon-manager.js";

async function getFreeLocalPort(): Promise<number> {
  return await new Promise<number>((resolve, reject) => {
    const srv = net.createServer();
    srv.unref();
    srv.on("error", reject);
    srv.listen(0, "127.0.0.1", () => {
      const addr = srv.address();
      if (addr && typeof addr === "object") {
        const port = addr.port;
        srv.close(() => resolve(port));
      } else {
        srv.close(() => reject(new Error("Failed to allocate ephemeral port")));
      }
    });
  });
}

function createLiveHarness(env: NodeJS.ProcessEnv, cwd: string) {
  let stdout = "";
  let stderr = "";
  const ctx = new CliContext({
    env,
    cwd,
    noColor: true,
    isTTY: false,
    stdout: {
      write(chunk: string) {
        stdout += chunk;
      },
    },
    stderr: {
      write(chunk: string) {
        stderr += chunk;
      },
    },
  });

  return {
    ctx,
    get stdout() {
      return stdout;
    },
    get stderr() {
      return stderr;
    },
    clear() {
      stdout = "";
      stderr = "";
    },
    async exec(...args: string[]): Promise<number> {
      stdout = "";
      stderr = "";
      const code = await runCli(["node", "yggdryl", "--no-color", ...args], ctx);
      if (code !== 0) {
        throw new Error(
          `CLI command "yggdryl ${args.join(" ")}" exited with ${code}.\nSTDOUT:\n${stdout}\nSTDERR:\n${stderr}`,
        );
      }
      return code;
    },
  };
}

describe("Live Node CLI <-> Rust yggdryl-daemon End-to-End Integration", () => {
  let tmpDir = "";
  let freePort = 0;
  let daemonBin = "";
  let env: NodeJS.ProcessEnv = {};

  beforeAll(async () => {
    daemonBin = resolveDaemonBinary();
    accessSync(daemonBin, fsConstants.R_OK);
    tmpDir = await mkdtemp(path.join(os.tmpdir(), "yggdryl-live-e2e-"));
    freePort = await getFreeLocalPort();
    env = {
      ...process.env,
      NO_COLOR: "1",
      YGGDRYL_DAEMON_BIN: daemonBin,
      YGGDRYL_HOME_CACHE: path.join(tmpDir, "cache"),
      YGGDRYL_DAEMON_URL: `http://127.0.0.1:${freePort}`,
    };
  });

  afterAll(async () => {
    if (tmpDir) {
      try {
        const cleanupHarness = createLiveHarness(env, tmpDir);
        await runCli(["node", "yggdryl", "serve", "--stop"], cleanupHarness.ctx);
      } catch {
        // Ignore if already stopped
      }
      await rm(tmpDir, { recursive: true, force: true });
    }
  });

  it(
    "executes 3-tier hardware topology, devices, memory limits, model placement & engine ledger via real yggdryl-daemon",
    async () => {
      const h = createLiveHarness(env, tmpDir);

      await h.exec("hardware");
      expect(h.stdout).toContain("Yggdryl 3-Tier Hardware Profile");
      expect(h.stdout).toContain("3-Tier Memory Stores");
      expect(h.stdout).not.toContain("0 B");

      await h.exec("devices", "list");
      expect(h.stdout).toContain("Compute Devices");

      await h.exec("memory", "set", "--ram-max", "16G");
      expect(h.stdout).toContain("Updated inference memory limits");
      expect(h.stdout).toContain("16.00 GiB");

      await h.exec("memory", "reset");
      expect(h.stdout).toContain("Reset inference memory limits");

      await h.exec("models", "recommend", "--limit", "5");
      expect(h.stdout).toContain("Recommended Models for This Machine");
      expect(h.stdout).toContain("tok/s");

      await h.exec("models", "show", "qwen3-30b-a3b-q4");
      expect(h.stdout).toContain("Model & 3-Tier Placement Plan: qwen3-30b-a3b-q4");
      expect(h.stdout).toContain("Context & KV cache");
      expect(h.stdout).toContain("of 256K");

      await h.exec("engine", "ledger");
      expect(h.stdout).toContain("Yggdryl MemoryLedger");

      await h.exec("doctor");
      expect(h.stdout).toContain("Yggdryl System Doctor");
    },
    45_000,
  );

  it(
    "executes universal Table I/O (overwrite, append-by, merge-by, overwrite-range, BySelector), DuckDB SQL, compression, zip & URI inspection",
    async () => {
      const h = createLiveHarness(env, tmpDir);
      const dataDir = path.join(tmpDir, "datasets");
      const parquetPath = path.join(dataDir, "events.parquet");
      const arrowPath = path.join(dataDir, "events.arrow");
      const parquetUri = pathToFileURL(parquetPath).href;
      const arrowUri = pathToFileURL(arrowPath).href;

      // 1. Overwrite initial rows
      await h.exec(
        "data",
        "write",
        parquetUri,
        "--mode",
        "overwrite",
        "--input",
        JSON.stringify([
          { id: 1, region: "EU", v: 10 },
          { id: 2, region: "US", v: 20 },
        ]),
      );
      expect(h.stdout).toContain("Wrote 2 row(s)");

      // 2. AppendBy id: id=2 skipped, id=3 inserted
      await h.exec(
        "data",
        "write",
        parquetUri,
        "--mode",
        "append-by",
        "--by",
        "id",
        "--input",
        JSON.stringify([
          { id: 2, region: "US", v: 99 },
          { id: 3, region: "APAC", v: 30 },
        ]),
      );

      // 3. MergeBy id (--order-by v --keep last): id=2 updated to 250, id=4 inserted
      await h.exec(
        "data",
        "write",
        parquetUri,
        "--mode",
        "merge-by",
        "--by",
        "id",
        "--order-by",
        "v",
        "--keep",
        "last",
        "--input",
        JSON.stringify([
          { id: 2, region: "US", v: 25 },
          { id: 2, region: "US", v: 250 },
          { id: 4, region: "EU", v: 40 },
        ]),
      );

      // 4. OverwriteRange by id: replaces [3..3] with v=300 while preserving 1, 2, 4
      await h.exec(
        "data",
        "write",
        parquetUri,
        "--mode",
        "overwrite-range",
        "--by",
        "id",
        "--input",
        JSON.stringify([{ id: 3, region: "APAC", v: 300 }]),
      );

      // Verify exact dataset rows via --json
      await h.exec("data", "read", parquetUri, "--json");
      const readJson = JSON.parse(h.stdout) as {
        row_count: number;
        rows: Array<{ id: number; region: string; v: number }>;
      };
      expect(readJson.row_count).toBe(4);
      const byId = new Map(readJson.rows.map((r) => [Number(r.id), Number(r.v)]));
      expect(byId.get(1)).toBe(10);
      expect(byId.get(2)).toBe(250);
      expect(byId.get(3)).toBe(300);
      expect(byId.get(4)).toBe(40);

      // 5. Convert Parquet -> Arrow IPC & read with BySelector deduplication (--by region --order-by v --keep last)
      await h.exec("data", "convert", parquetUri, arrowUri, "--mode", "overwrite");
      await h.exec(
        "data",
        "read",
        arrowUri,
        "--by",
        "region",
        "--order-by",
        "v",
        "--keep",
        "last",
        "--deduplicate",
        "--json",
      );
      const dedupJson = JSON.parse(h.stdout) as {
        row_count: number;
        rows: Array<{ id: number; region: string; v: number }>;
      };
      expect(dedupJson.row_count).toBe(3); // EU (40), US (250), APAC (300)
      const byRegion = new Map(dedupJson.rows.map((r) => [r.region, Number(r.v)]));
      expect(byRegion.get("EU")).toBe(40);
      expect(byRegion.get("US")).toBe(250);
      expect(byRegion.get("APAC")).toBe(300);

      // 6. DuckDB 2.0 SQL query bound to Parquet URI
      await h.exec(
        "sql",
        "SELECT region, SUM(v) AS total FROM ev GROUP BY region ORDER BY region",
        "--bind",
        `ev=${parquetPath}`,
        "--json",
      );
      const sqlJson = JSON.parse(h.stdout) as {
        row_count: number;
        rows: Array<{ region: string; total: number }>;
      };
      expect(sqlJson.row_count).toBe(3);
      expect(Number(sqlJson.rows[0]?.total)).toBe(300); // APAC
      expect(Number(sqlJson.rows[1]?.total)).toBe(50); // EU (10 + 40)
      expect(Number(sqlJson.rows[2]?.total)).toBe(250); // US

      // 7. Compress / Decompress / Zip / URI inspect
      const rawTxtPath = path.join(tmpDir, "sample.txt");
      await writeFile(rawTxtPath, "Yggdryl 3-Tier Engine & Universal Data Fabric\n".repeat(16), "utf8");
      const rawUri = pathToFileURL(rawTxtPath).href;
      const zstUri = `${rawUri}.zst`;
      const restoredUri = pathToFileURL(path.join(tmpDir, "restored.txt")).href;

      await h.exec("data", "compress", rawUri, zstUri, "--codec", "zstd");
      await h.exec("data", "decompress", zstUri, restoredUri);

      const zipUri = pathToFileURL(path.join(tmpDir, "bundle.zip")).href;
      await h.exec("data", "zip", "pack", zipUri, rawUri);
      await h.exec("data", "zip", "list", zipUri);
      expect(h.stdout).toContain("sample.txt");

      await h.exec("uri", "inspect", zstUri, "--json");
      const uriInfo = JSON.parse(h.stdout) as Record<string, unknown>;
      expect(JSON.stringify(uriInfo).toLowerCase()).toContain("zst");
    },
    45_000,
  );

  it(
    "executes Apache Iceberg v3 branching/partitioning/queries, AI Memory remember/recall, and MCP tools inspection",
    async () => {
      const h = createLiveHarness(env, tmpDir);
      const iceDir = path.join(tmpDir, "iceberg_events");
      const iceFileUrl = pathToFileURL(iceDir).href;
      const iceUri = `iceberg://${iceFileUrl.replace(/^file:\/\//, "file://")}`;

      await h.exec(
        "data",
        "write",
        iceFileUrl,
        "--format",
        "iceberg",
        "--mode",
        "overwrite",
        "--input",
        JSON.stringify([
          { id: 10, region: "EU", score: 85 },
          { id: 20, region: "US", score: 140 },
        ]),
      );

      await h.exec("iceberg", "stats", iceFileUrl);
      expect(h.stdout).toContain("Format version");

      await h.exec("iceberg", "create-branch", iceFileUrl, "exp-branch");
      await h.exec("iceberg", "branches", iceFileUrl);
      expect(h.stdout).toContain("exp-branch");

      await h.exec("iceberg", "set-property", iceFileUrl, "write.summary.note", "e2e-verified");
      await h.exec("iceberg", "properties", iceFileUrl);
      expect(h.stdout).toContain("e2e-verified");

      await h.exec("iceberg", "update-partition-spec", iceFileUrl, "region");
      await h.exec("iceberg", "partition-spec", iceFileUrl);
      expect(h.stdout).toContain("region");

      await h.exec("iceberg", "query", iceFileUrl, "--where", "score >= 100", "--json");
      const iceQuery = JSON.parse(h.stdout) as { row_count: number };
      expect(iceQuery.row_count).toBe(1);
      expect(iceUri).toContain("iceberg://");

      // AI Memory remember + recall
      await h.exec(
        "ai-memory",
        "remember",
        "TieredPlacementPlanner streams inactive MoE experts directly from NVMe SSD",
        "--category",
        "architecture",
        "--importance",
        "0.95",
      );
      await h.exec("ai-memory", "recall", "MoE experts", "--json");
      expect(h.stdout).toContain("TieredPlacementPlanner");

      // MCP tools
      await h.exec("mcp", "tools");
      expect(h.stdout).toContain("yggdryl_models");
      expect(h.stdout).toContain("yggdryl_engine");
      expect(h.stdout).toContain("yggdryl_sql");
    },
    45_000,
  );

  it(
    "starts a live background HTTP/SSE daemon, serves OpenAI /v1/models + MCP /mcp over HTTP, and stops cleanly",
    async () => {
      const h = createLiveHarness(env, tmpDir);
      const addr = `127.0.0.1:${freePort}`;

      await h.exec("serve", "--addr", addr, "--background");
      expect(h.stdout).toContain(addr);

      await h.exec("status");
      expect(h.stdout).toContain("running");

      // Verify OpenAI-compatible GET /v1/models & /inference/v1/models
      const modelsResp = await fetch(`http://${addr}/v1/models`);
      expect(modelsResp.ok).toBe(true);
      const modelsPayload = (await modelsResp.json()) as {
        object: string;
        data: Array<{ id: string }>;
      };
      expect(modelsPayload.object).toBe("list");
      expect(modelsPayload.data.length).toBeGreaterThan(5);

      const infModelsResp = await fetch(`http://${addr}/inference/v1/models`);
      expect(infModelsResp.ok).toBe(true);

      // Verify MCP HTTP JSON-RPC endpoint POST /mcp
      const mcpResp = await fetch(`http://${addr}/mcp`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          jsonrpc: "2.0",
          id: 1,
          method: "tools/list",
          params: {},
        }),
      });
      expect(mcpResp.ok).toBe(true);
      const mcpPayload = (await mcpResp.json()) as {
        result: { tools: Array<{ name: string }> };
      };
      const toolNames = mcpPayload.result.tools.map((t) => t.name);
      expect(toolNames).toContain("yggdryl_models");
      expect(toolNames).toContain("yggdryl_engine");

      // Graceful stop
      await h.exec("serve", "--stop");
      expect(h.stdout.toLowerCase()).toContain("stopped");

      await h.exec("status");
      expect(h.stdout).toContain("standby");
    },
    45_000,
  );

  it(
    "operates in pure zero-daemon Rust WebAssembly (@yggdryl/wasm) mode even without yggdryl-daemon binary",
    async () => {
      const wasmOnlyEnv: NodeJS.ProcessEnv = {
        ...env,
        YGGDRYL_ENGINE_MODE: "wasm",
        YGGDRYL_DAEMON_BIN: path.join(tmpDir, "nonexistent-yggdryl-daemon-bin"),
        YGGDRYL_HOME_CACHE: path.join(tmpDir, "wasm-only-cache"),
      };
      const h = createLiveHarness(wasmOnlyEnv, tmpDir);

      await h.exec("status");
      expect(h.stdout).toContain("@yggdryl/wasm ABI v1");

      await h.exec("hardware");
      expect(h.stdout).toContain("Yggdryl 3-Tier Hardware Profile");

      await h.exec("models", "recommend", "--limit", "3");
      expect(h.stdout).toContain("Recommended Models for This Machine");

      const csvPath = path.join(tmpDir, "wasm_pure_sales.parquet");
      const csvUri = pathToFileURL(csvPath).href;
      await h.exec(
        "data",
        "write",
        csvUri,
        "--mode",
        "overwrite",
        "--input",
        JSON.stringify([
          { id: 1, sku: "A", qty: 5 },
          { id: 2, sku: "B", qty: 10 },
        ]),
      );
      await h.exec(
        "data",
        "write",
        csvUri,
        "--mode",
        "merge-by",
        "--by",
        "id",
        "--input",
        JSON.stringify([
          { id: 2, sku: "B", qty: 25 },
          { id: 3, sku: "C", qty: 15 },
        ]),
      );
      await h.exec("data", "read", csvUri, "--json");
      const parsed = JSON.parse(h.stdout) as { row_count: number; rows: Array<{ id: number; qty: number }> };
      expect(parsed.row_count).toBe(3);
      const map = new Map(parsed.rows.map((r) => [Number(r.id), Number(r.qty)]));
      expect(map.get(2)).toBe(25);
      expect(map.get(3)).toBe(15);

      await h.exec("uri", "inspect", "arn:aws:s3:::yggdryl/models/qwen3.gguf");
      expect(h.stdout.toLowerCase()).toContain("arn");

      await h.exec("doctor");
      expect(h.stdout).toContain("rust_wasm_core");
    },
    30_000,
  );
});
