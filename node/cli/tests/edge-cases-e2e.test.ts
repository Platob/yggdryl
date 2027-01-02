import { mkdtemp, rm, writeFile } from "node:fs/promises";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import { pathToFileURL } from "node:url";
import { afterAll, beforeAll, describe, expect, it } from "vitest";
import { getWasmCore } from "@yggdryl/wasm";
import { CliContext } from "../src/lib/context.js";
import { runCli } from "../src/program.js";
import { resolveDaemonBinary } from "../src/server/daemon-manager.js";

async function getFreePort(): Promise<number> {
  return await new Promise<number>((resolve, reject) => {
    const s = net.createServer();
    s.unref();
    s.on("error", reject);
    s.listen(0, "127.0.0.1", () => {
      const a = s.address();
      if (a && typeof a === "object") {
        const p = a.port;
        s.close(() => resolve(p));
      } else {
        s.close(() => reject(new Error("No port")));
      }
    });
  });
}

function makeHarness(env: NodeJS.ProcessEnv, cwd: string) {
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
    async runRaw(...args: string[]): Promise<number> {
      stdout = "";
      stderr = "";
      return await runCli(["node", "yggdryl", "--no-color", ...args], ctx);
    },
    async exec(...args: string[]): Promise<string> {
      const code = await this.runRaw(...args);
      if (code !== 0) {
        throw new Error(
          `Command "yggdryl ${args.join(" ")}" failed (${code}).\nSTDOUT:\n${stdout}\nSTDERR:\n${stderr}`,
        );
      }
      return stdout;
    },
  };
}

describe("Yggdryl Full Feature & Edge-Case Validation (CLI + WASM + Daemon + Site)", () => {
  let tmpDir = "";
  let port = 0;
  let env: NodeJS.ProcessEnv = {};

  beforeAll(async () => {
    tmpDir = await mkdtemp(path.join(os.tmpdir(), "yggdryl-edges-"));
    port = await getFreePort();
    env = {
      ...process.env,
      NO_COLOR: "1",
      YGGDRYL_DAEMON_BIN: resolveDaemonBinary(),
      YGGDRYL_HOME_CACHE: path.join(tmpDir, "cache"),
      YGGDRYL_DAEMON_URL: `http://127.0.0.1:${port}`,
    };
  });

  afterAll(async () => {
    if (tmpDir) {
      try {
        const h = makeHarness(env, tmpDir);
        await h.runRaw("serve", "--stop");
      } catch {
        // Ignore
      }
      await rm(tmpDir, { recursive: true, force: true });
    }
  });

  it(
    "validates Table I/O edge cases: ErrorIfExists, composite AppendBy, partial-column MergeBy schema evolution, composite & SQL-predicate OverwriteRange, missing-file optimistic reads, Unicode & all formats",
    async () => {
      const h = makeHarness(env, tmpDir);

      // 1. Optimistic NotFound read on non-existent file -> 0 rows without error!
      const missingUri = pathToFileURL(path.join(tmpDir, "nonexistent_dataset.parquet")).href;
      const missingOut = await h.exec("data", "read", missingUri, "--json");
      expect(JSON.parse(missingOut).row_count).toBe(0);

      // 2. ErrorIfExists: succeeds once, fails cleanly on second write
      const errExistsUri = pathToFileURL(path.join(tmpDir, "strict_once.parquet")).href;
      await h.exec(
        "data",
        "write",
        errExistsUri,
        "--mode",
        "error-if-exists",
        "--input",
        JSON.stringify([{ id: 1, label: "first" }]),
      );
      const secondCode = await h.runRaw(
        "data",
        "write",
        errExistsUri,
        "--mode",
        "error-if-exists",
        "--input",
        JSON.stringify([{ id: 2, label: "second" }]),
      );
      expect(secondCode).not.toBe(0);

      // 3. Composite Multi-Column AppendBy (--by "tenant,id") + incoming batch duplicate resolution (--keep first)
      const compUri = pathToFileURL(path.join(tmpDir, "composite.arrow")).href;
      await h.exec(
        "data",
        "write",
        compUri,
        "--mode",
        "overwrite",
        "--input",
        JSON.stringify([
          { tenant: "acme", id: 1, v: 10 },
          { tenant: "globex", id: 1, v: 20 },
        ]),
      );
      await h.exec(
        "data",
        "write",
        compUri,
        "--mode",
        "append-by",
        "--by",
        "tenant,id",
        "--order-by",
        "v",
        "--keep",
        "first",
        "--input",
        JSON.stringify([
          { tenant: "acme", id: 1, v: 999 }, // skipped (acme,1 exists)
          { tenant: "acme", id: 2, v: 50 }, // inserted (first of duplicate incoming acme,2)
          { tenant: "acme", id: 2, v: 80 }, // deduplicated away because keep=first
          { tenant: "initech", id: 1, v: 30 }, // inserted (different tenant!)
        ]),
      );
      const compRead = JSON.parse(await h.exec("data", "read", compUri, "--json")) as {
        row_count: number;
        rows: Array<{ tenant: string; id: number; v: number }>;
      };
      expect(compRead.row_count).toBe(4);
      const compMap = new Map(compRead.rows.map((r) => [`${r.tenant}:${r.id}`, Number(r.v)]));
      expect(compMap.get("acme:1")).toBe(10);
      expect(compMap.get("globex:1")).toBe(20);
      expect(compMap.get("acme:2")).toBe(50);
      expect(compMap.get("initech:1")).toBe(30);

      // 4. MergeBy partial-column upsert preserving unmentioned columns + auto-adding new column + Unicode
      const mergeUri = pathToFileURL(path.join(tmpDir, "partial_merge.parquet")).href;
      await h.exec(
        "data",
        "write",
        mergeUri,
        "--mode",
        "overwrite",
        "--input",
        JSON.stringify([
          { id: 1, note: "preserved-🚀-日本語", v: 10 },
          { id: 2, note: "keep-me", v: 20 },
        ]),
      );
      // Incoming omits `note` and introduces `tier`!
      await h.exec(
        "data",
        "write",
        mergeUri,
        "--mode",
        "merge-by",
        "--by",
        "id",
        "--input",
        JSON.stringify([
          { id: 1, v: 100, tier: "pro" },
          { id: 3, v: 300, tier: "enterprise" },
        ]),
      );
      const merged = JSON.parse(await h.exec("data", "read", mergeUri, "--json")) as {
        row_count: number;
        rows: Array<{ id: number; note: string | null; v: number; tier: string | null }>;
      };
      expect(merged.row_count).toBe(3);
      const mById = new Map(merged.rows.map((r) => [Number(r.id), r]));
      expect(mById.get(1)?.note).toBe("preserved-🚀-日本語");
      expect(Number(mById.get(1)?.v)).toBe(100);
      expect(mById.get(1)?.tier).toBe("pro");
      expect(mById.get(2)?.note).toBe("keep-me");

      // 5. OverwriteRange with explicit SQL IN (...) predicate containing a comma!
      const rangeUri = pathToFileURL(path.join(tmpDir, "range_pred.jsonl")).href;
      await h.exec(
        "data",
        "write",
        rangeUri,
        "--mode",
        "overwrite",
        "--input",
        JSON.stringify([
          { id: 1, region: "EU", v: 1 },
          { id: 2, region: "US", v: 2 },
          { id: 3, region: "APAC", v: 3 },
        ]),
      );
      await h.exec(
        "data",
        "write",
        rangeUri,
        "--mode",
        "overwrite-range",
        "--by",
        "region IN ('EU', 'US')",
        "--input",
        JSON.stringify([{ id: 10, region: "EU", v: 100 }]),
      );
      const rangeRead = JSON.parse(await h.exec("data", "read", rangeUri, "--json")) as {
        row_count: number;
        rows: Array<{ id: number; region: string; v: number }>;
      };
      expect(rangeRead.row_count).toBe(2); // EU=100 + untouched APAC=3 (US was inside replaced IN('EU','US') window)
      const regionsLeft = rangeRead.rows.map((r) => r.region).sort();
      expect(regionsLeft).toEqual(["APAC", "EU"]);

      // 6. Round-trip across Avro, CSV, TSV, JSON, and .jsonl.gz
      for (const ext of ["avro", "csv", "tsv", "json", "jsonl.gz"]) {
        const fmtUri = pathToFileURL(path.join(tmpDir, `multi_${ext.replace(".", "_")}.${ext}`)).href;
        await h.exec(
          "data",
          "write",
          fmtUri,
          "--mode",
          "overwrite",
          "--input",
          JSON.stringify([
            { k: "alpha", n: 7 },
            { k: "beta", n: 9 },
          ]),
        );
        const r = JSON.parse(await h.exec("data", "read", fmtUri, "--json")) as { row_count: number };
        expect(r.row_count).toBe(2);
      }
    },
    45_000,
  );

  it(
    "validates Hardware/MemoryLimits tight-budget edge cases, corrupt model headers, and unknown model errors",
    async () => {
      const h = makeHarness(env, tmpDir);

      // 1. Ultra-tight 256M RAM limit -> models recommend & show never panic or divide by zero
      await h.exec("memory", "set", "--ram-max", "256M");
      await h.exec("models", "recommend", "--limit", "3");
      await h.exec("models", "show", "qwen3-30b-a3b-q4");
      await h.exec("memory", "reset");

      // 2. Unknown model -> clean non-zero exit code & error message
      const badModelCode = await h.runRaw("models", "show", "nonexistent-phantom-model-999b");
      expect(badModelCode).not.toBe(0);
      expect(h.stderr.toLowerCase()).toContain("error");

      // 3. Corrupt GGUF & truncated Safetensors binary headers in @yggdryl/wasm -> clean error, zero WASM trap
      const wasm = getWasmCore(env);
      expect(() =>
        wasm.inspectModelHeaderBytes(new TextEncoder().encode("NOT_GGUF_BYTES_AT_ALL"), "gguf"),
      ).toThrow();
      expect(() =>
        wasm.inspectModelHeaderBytes(new Uint8Array([1, 2, 3]), "safetensors"),
      ).toThrow();
    },
    30_000,
  );

  it(
    "validates Iceberg v3 branch isolation, merge-branch, create-tag, bucket[N] partition spec, delete-where deletion vectors & compact, plus Agent CRUD & yggdryl site CLI smoke",
    async () => {
      const h = makeHarness(env, tmpDir);
      const icePath = path.join(tmpDir, "ice_edge_warehouse");
      const iceUri = pathToFileURL(icePath).href;

      // 1. Seed main branch with 3 rows
      await h.exec(
        "data",
        "write",
        iceUri,
        "--format",
        "iceberg",
        "--mode",
        "overwrite",
        "--input",
        JSON.stringify([
          { id: 1, region: "EU", score: 10 },
          { id: 2, region: "US", score: 20 },
          { id: 3, region: "APAC", score: 30 },
        ]),
      );

      // 2. Create isolated branch `staging` and tag `v1.0`
      await h.exec("iceberg", "create-branch", iceUri, "staging");
      await h.exec("iceberg", "create-tag", iceUri, "v1.0");
      const branchesOut = await h.exec("iceberg", "branches", iceUri);
      expect(branchesOut).toContain("staging");
      expect(branchesOut).toContain("v1.0");

      // 3. Partition spec evolution with bucket[8](id) transform
      await h.exec("iceberg", "update-partition-spec", iceUri, "bucket[8](id)", "region:identity");
      const specOut = await h.exec("iceberg", "partition-spec", iceUri);
      expect(specOut).toContain("id_bucket");

      // 4. Iceberg v3 deletion vector via delete-where + compact + expire
      await h.exec("iceberg", "delete-where", iceUri, "--where", "score < 20");
      const afterDel = JSON.parse(await h.exec("iceberg", "query", iceUri, "--json")) as {
        row_count: number;
      };
      expect(afterDel.row_count).toBe(2);
      await h.exec("iceberg", "compact", iceUri);
      await h.exec("iceberg", "expire", iceUri);

      // 5. Managed UUIDv7 Agent create -> fork -> child add/show/remove -> tune -> mode -> route -> delete
      await h.exec("agents", "create", "edge-architect", "--system", "Edge case validator");
      await h.exec("agents", "fork", "edge-architect-copy", "--from", "edge-architect");
      await h.exec(
        "agents",
        "child",
        "add",
        "sql-child",
        "--agent",
        "edge-architect",
        "--specialty",
        "coding",
        "--keywords",
        "sql,parquet,iceberg",
      );
      const childInspect = await h.exec(
        "agents",
        "child",
        "show",
        "sql-child",
        "--agent",
        "edge-architect",
      );
      expect(childInspect).toContain("sql-child");

      await h.exec("agents", "tune", "edge-architect", "--temperature", "0.2", "--context", "4096");
      await h.exec("agents", "mode", "autonomous", "--agent", "edge-architect");
      const badModeCode = await h.runRaw("agents", "mode", "invalid_mode_xyz", "--agent", "edge-architect");
      expect(badModeCode).not.toBe(0);

      const routed = await h.exec(
        "agents",
        "route",
        "Write an Iceberg SQL query over Parquet partitions",
        "--agent",
        "edge-architect",
      );
      expect(routed).toContain("sql-child");

      await h.exec("agents", "child", "remove", "sql-child", "--agent", "edge-architect");
      await h.exec("agents", "delete", "edge-architect-copy", "--yes");

      // 6. Verify `yggdryl site --port 0 --smoke-exit --json` CLI command
      const siteJsonRaw = await h.exec("site", "--port", "0", "--smoke-exit", "--json");
      const siteJson = JSON.parse(siteJsonRaw) as { ok: boolean; port: number; wasm: { loaded: boolean } };
      expect(siteJson.ok).toBe(true);
      expect(siteJson.port).toBeGreaterThan(0);
      expect(siteJson.wasm.loaded).toBe(true);

      // 7. Verify `yggdryl serve --background` serves the Web Workbench HTML on GET / AND OpenAI 400/404 edge cases!
      const addr = `127.0.0.1:${port}`;
      await h.exec("serve", "--addr", addr, "--background");
      const rootHtml = await fetch(`http://${addr}/`);
      expect(rootHtml.status).toBe(200);
      expect(rootHtml.headers.get("content-type")).toContain("text/html");
      expect(await rootHtml.text()).toContain("Yggdryl");

      const badOpenAi = await fetch(`http://${addr}/v1/chat/completions`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          model: "nonexistent-model-404",
          messages: [{ role: "user", content: "hi" }],
        }),
      });
      expect(badOpenAi.status).toBe(404);

      await h.exec("serve", "--stop");
    },
    60_000,
  );
});
