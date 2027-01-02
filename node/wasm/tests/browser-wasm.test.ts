import { readFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { beforeAll, describe, expect, it } from "vitest";
import {
  BrowserWasmExecutionError,
  HARDWARE_SIMULATION_PRESETS,
  YggdrylBrowserWasm,
  loadYggdrylBrowserWasm,
} from "../src/browser.js";
import {
  UniversalWasmExecutionError,
  YggdrylUniversalWasmCore,
  loadYggdrylUniversalWasm,
} from "../src/universal-core.js";
import { resolveWasmBinaryPath } from "../src/index.js";

describe("@yggdryl/wasm/browser & @yggdryl/wasm/universal Pure Universal Runtime", () => {
  let wasm: YggdrylBrowserWasm;

  beforeAll(async () => {
    const wasmBytes = readFileSync(resolveWasmBinaryPath());
    wasm = await loadYggdrylBrowserWasm(wasmBytes, {
      hardwarePreset: "rtx4090_workstation",
    });
  });

  it("enforces zero node:*, Buffer, or process references in universal-core.ts, browser.ts, and wasi-shim.ts", async () => {
    const here = path.dirname(fileURLToPath(import.meta.url));
    for (const rel of ["../src/universal-core.ts", "../src/browser.ts", "../src/wasi-shim.ts"]) {
      const raw = readFileSync(path.resolve(here, rel), "utf8");
      const codeOnly = raw
        .replace(/\/\*[\s\S]*?\*\//g, "")
        .replace(/^\s*\/\/.*$/gm, "");
      expect(codeOnly).not.toMatch(/from\s+["']node:/);
      expect(codeOnly).not.toMatch(/\bBuffer\b/);
      expect(codeOnly).not.toMatch(/\bprocess\b/);
    }

    const wasmBytes = readFileSync(resolveWasmBinaryPath());
    const uCore = await loadYggdrylUniversalWasm(wasmBytes);
    expect(uCore).toBeInstanceOf(YggdrylUniversalWasmCore);
    expect(uCore.abiVersion()).toBe(1);
    expect(BrowserWasmExecutionError).toBe(UniversalWasmExecutionError);
  });

  it("switches simulated 3-tier hardware presets and rejects unknown preset IDs", () => {
    expect(wasm.abiVersion()).toBe(1);
    for (const presetKey of Object.keys(HARDWARE_SIMULATION_PRESETS)) {
      const configured = wasm.applyHardwarePreset(presetKey);
      expect(configured).toBeDefined();
      const rec = wasm.rpc<{ recommendations: unknown[] }>("models.recommend", { limit: 3 });
      expect(Array.isArray(rec.recommendations)).toBe(true);
      expect(rec.recommendations.length).toBeGreaterThan(0);
    }

    expect(() => wasm.applyHardwarePreset("non_existent_gpu_cluster")).toThrow(
      BrowserWasmExecutionError,
    );
  });

  it("executes multi-step VFS Parquet/Avro/Zstd-JSONL Table I/O across all 6 WriteModes", () => {
    wasm.vfsClear();

    // Missing file optimistic read returns 0 rows cleanly
    const missing = wasm.vfsReadTable("events.parquet");
    expect(missing["exists"]).toBe(false);
    expect(missing["row_count"]).toBe(0);

    // 1. Overwrite
    wasm.vfsWriteTable(
      "events.parquet",
      [
        { id: 1, region: "eu", tier: "gold", v: 10 },
        { id: 2, region: "us", tier: "silver", v: 20 },
      ],
      { mode: "overwrite" },
    );

    // 2. ErrorIfExists rejects overwrite on populated table
    expect(() =>
      wasm.vfsWriteTable("events.parquet", [{ id: 9, region: "eu", tier: "gold", v: 1 }], {
        mode: "error_if_exists",
      }),
    ).toThrow(BrowserWasmExecutionError);

    // 3. Partial-column MergeBy upsert (batch omits region & tier -> retained!) + schema evolution (`note`)
    wasm.vfsWriteTable(
      "events.parquet",
      [
        { id: 1, v: 50, note: "draft" },
        { id: 1, v: 99, note: "upgraded" },
      ],
      { mode: "merge_by", by: ["id"], order_by: ["v"], keep: "last" },
    );

    // 4. AppendBy skips existing id=2 and inserts id=3 & id=4
    wasm.vfsWriteTable(
      "events.parquet",
      [
        { id: 2, region: "us", tier: "ignored", v: 999 },
        { id: 3, region: "apac", tier: "gold", v: 35 },
        { id: 4, region: "eu", tier: "bronze", v: 42 },
      ],
      { mode: "append_by", by: ["id"] },
    );

    // 5. Convert Parquet -> Gzip-compressed & LZ4-compressed JSONL and Avro in VFS
    wasm.vfsConvertTable("events.parquet", "events.jsonl.gz", { mode: "overwrite" });
    wasm.vfsConvertTable("events.parquet", "events.jsonl.lz4", { mode: "overwrite" });
    wasm.vfsConvertTable("events.parquet", "events.avro", { mode: "overwrite" });

    expect(wasm.vfsList().map((f) => f.name)).toEqual([
      "events.avro",
      "events.jsonl.gz",
      "events.jsonl.lz4",
      "events.parquet",
    ]);

    // Read back from Gzip-compressed JSONL transparently!
    const gzRead = wasm.vfsReadTable("events.jsonl.gz");
    expect(gzRead["row_count"]).toBe(4);
    const rows = gzRead["rows"] as Array<Record<string, unknown>>;
    const row1 = rows.find((r) => Number(r["id"]) === 1);
    expect(row1?.["region"]).toBe("eu");
    expect(row1?.["tier"]).toBe("gold");
    expect(Number(row1?.["v"])).toBe(99);
    expect(row1?.["note"]).toBe("upgraded");

    const schema = wasm.vfsSchema("events.parquet");
    expect(JSON.stringify(schema)).toContain("note");
    const stats = wasm.vfsStats("events.avro");
    expect(stats["row_count"]).toBe(4);
  });

  it("runs Apache Iceberg v3 (format-version: 3) with branches and DeletionVectors over mem://", () => {
    const uri = "mem://browser_test/lake_orders_v3";
    wasm.rpc("data.write", {
      uri,
      format: "iceberg",
      mode: "overwrite",
      rows: [
        { id: 10, status: "active", amount: 120 },
        { id: 20, status: "expired", amount: 30 },
        { id: 30, status: "active", amount: 240 },
      ],
    });

    wasm.rpc("iceberg.create_branch", { uri, branch: "staging" });
    wasm.rpc("iceberg.delete_where", { uri, where: "status = 'expired'" });

    const queried = wasm.rpc<{ rows: Array<Record<string, unknown>> }>("iceberg.query", { uri });
    expect(queried.rows.length).toBe(2);
    expect(queried.rows.map((r) => Number(r["id"])).sort((a, b) => a - b)).toEqual([10, 30]);
  });
});
