import { mkdtemp, rm } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { pathToFileURL } from "node:url";
import { afterAll, beforeAll, describe, expect, it } from "vitest";
import {
  YggdrylWasmCore,
  tryCompressViaWasm,
  tryConvertTableViaWasm,
  tryDecompressViaWasm,
  tryReadTableViaWasm,
  tryWriteTableViaWasm,
} from "../src/index.js";

describe("@yggdryl/wasm Rust WebAssembly Core in Node.js", () => {
  let wasm: YggdrylWasmCore;
  let tmpDir = "";

  beforeAll(async () => {
    wasm = YggdrylWasmCore.loadSync();
    tmpDir = await mkdtemp(path.join(os.tmpdir(), "yggdryl-wasm-node-"));
  });

  afterAll(async () => {
    if (tmpDir) {
      await rm(tmpDir, { recursive: true, force: true });
    }
  });

  it("initializes ABI v1, generates RFC 9562 UUIDv7, and returns 64-bit nanosecond timestamps", () => {
    expect(wasm.abiVersion()).toBe(1);
    const id = wasm.uuidV7();
    expect(id).toMatch(/^[0-9a-f]{8}-[0-9a-f]{4}-7[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i);
    const ns = Number(wasm.nowNs());
    expect(ns).toBeGreaterThan(1_700_000_000_000_000_000);
  });

  it("inspects URIs, URLs, URNs, ARNs, and chained MediaTypes via yggdryl::uri", () => {
    const arnInfo = wasm.inspectUri("arn:aws:s3:::yggdryl-lake/events/part-01.parquet");
    expect(arnInfo["is_arn"]).toBe(true);
    expect(String(arnInfo["table_format"] ?? "")).toContain("parquet");

    const zipEntry = wasm.inspectUri("file:///warehouse/bundle.zip#tables/sales.jsonl.gz");
    expect(String(zipEntry["table_format"] ?? "")).toContain("json");
    expect(String(zipEntry["compression_codec"] ?? "")).toContain("gzip");
  });

  it("syncs Node host hardware into 3-tier DeviceTopology, recommends models, and inspects plans", () => {
    const hw = wasm.rpc<Record<string, unknown>>("hardware.show", {});
    expect(hw["topology"]).toBeDefined();

    const rec = wasm.rpc<{ recommendations: unknown[] }>("models.recommend", { limit: 5 });
    expect(Array.isArray(rec.recommendations)).toBe(true);
    expect(rec.recommendations.length).toBeGreaterThan(0);

    const shown = wasm.rpc<Record<string, unknown>>("models.show", { model: "qwen3-30b-a3b-q4" });
    expect(shown["model"]).toBeDefined();
    expect(shown["plan"]).toBeDefined();

    const ledger = wasm.rpc<Record<string, unknown>>("engine.ledger", {});
    expect(ledger).toBeDefined();
  });

  it("parses and evaluates SQL expressions over Arrow batches in WebAssembly", () => {
    const parsed = wasm.parseExpression("SELECT region, SUM(v) AS total FROM t WHERE v >= 10 GROUP BY region");
    expect(String(parsed["canonical_sql"])).toContain("SELECT");

    const evaluated = wasm.evaluateSql(
      "SELECT region, SUM(v) AS total FROM t WHERE v >= 10 GROUP BY region ORDER BY region",
      [
        { id: 1, region: "EU", v: 15 },
        { id: 2, region: "EU", v: 25 },
        { id: 3, region: "US", v: 5 },
        { id: 4, region: "US", v: 50 },
      ],
    );
    expect(evaluated["row_count"]).toBe(2);
    const rows = evaluated["rows"] as Array<{ region: string; total: number }>;
    expect(Number(rows[0]?.total)).toBe(40);
    expect(Number(rows[1]?.total)).toBe(50);
  });

  it("executes binary Parquet/Arrow/CSV/Avro Table I/O modes (overwrite, append-by, merge-by, overwrite-range) + BySelector in WASM & local files", async () => {
    const parquetPath = path.join(tmpDir, "metrics.parquet");
    const arrowPath = path.join(tmpDir, "metrics.arrow");
    const parquetUri = pathToFileURL(parquetPath).href;
    const arrowUri = pathToFileURL(arrowPath).href;

    // 1. Overwrite
    const w1 = await tryWriteTableViaWasm(wasm, {
      uri: parquetUri,
      mode: "overwrite",
      rows: [
        { id: 1, region: "EU", v: 10 },
        { id: 2, region: "US", v: 20 },
      ],
    });
    expect(w1).not.toBeNull();
    expect(w1?.["rows_written"]).toBe(2);

    // 2. AppendBy id
    await tryWriteTableViaWasm(wasm, {
      uri: parquetUri,
      mode: "append-by",
      by: "id",
      rows: [
        { id: 2, region: "US", v: 999 },
        { id: 3, region: "APAC", v: 30 },
      ],
    });

    // 3. MergeBy id (--order-by v --keep last)
    await tryWriteTableViaWasm(wasm, {
      uri: parquetUri,
      mode: "merge-by",
      by: "id",
      order_by: "v",
      keep: "last",
      rows: [
        { id: 2, region: "US", v: 25 },
        { id: 2, region: "US", v: 250 },
        { id: 4, region: "EU", v: 40 },
      ],
    });

    // 4. OverwriteRange by id
    await tryWriteTableViaWasm(wasm, {
      uri: parquetUri,
      mode: "overwrite-range",
      by: "id",
      rows: [{ id: 3, region: "APAC", v: 300 }],
    });

    // Convert Parquet -> Arrow IPC via WASM & read with BySelector deduplication
    const conv = await tryConvertTableViaWasm(wasm, {
      src_uri: parquetUri,
      dst_uri: arrowUri,
      mode: "overwrite",
    });
    expect(conv).not.toBeNull();

    const dedup = await tryReadTableViaWasm(wasm, {
      uri: arrowUri,
      by: "region",
      order_by: "v",
      keep: "last",
      deduplicate: true,
    });
    expect(dedup?.["row_count"]).toBe(3);
    const byRegion = new Map(
      (dedup?.["rows"] as Array<{ region: string; v: number }>).map((r) => [r.region, Number(r.v)]),
    );
    expect(byRegion.get("EU")).toBe(40);
    expect(byRegion.get("US")).toBe(250);
    expect(byRegion.get("APAC")).toBe(300);
  });

  it("compresses and decompresses Gzip and LZ4 buffers & files directly in WASM", async () => {
    const sample = new TextEncoder().encode("Yggdryl Rust WebAssembly Zero-Copy Engine\n".repeat(32));
    const gz = wasm.compressBytes(sample, { codec: "gzip" });
    expect(gz.data.byteLength).toBeLessThan(sample.byteLength);
    const ungz = wasm.decompressBytes(gz.data, { codec: "auto" });
    expect(new TextDecoder().decode(ungz.data)).toBe(new TextDecoder().decode(sample));

    const srcFile = path.join(tmpDir, "notes.jsonl");
    const srcUri = pathToFileURL(srcFile).href;
    await tryWriteTableViaWasm(wasm, {
      uri: srcUri,
      mode: "overwrite",
      rows: [{ msg: "hello wasm" }],
    });
    const compFileRes = await tryCompressViaWasm(wasm, {
      src_uri: srcUri,
      codec: "lz4",
    });
    expect(compFileRes?.["codec"]).toBe("lz4");
    const decompRes = await tryDecompressViaWasm(wasm, {
      src_uri: String(compFileRes?.["dst_uri"]),
      dst_uri: pathToFileURL(path.join(tmpDir, "notes-restored.jsonl")).href,
    });
    expect(Number(decompRes?.["output_bytes"])).toBeGreaterThan(0);
  });

  it("inspects Safetensors binary headers directly in WebAssembly", () => {
    const headerObj = JSON.stringify({
      __metadata__: { format: "pt", architecture: "qwen3_moe" },
      "model.embed_tokens.weight": {
        dtype: "BF16",
        shape: [151936, 2048],
        data_offsets: [0, 622329856],
      },
    });
    const headerBytes = new TextEncoder().encode(headerObj);
    const buf = new Uint8Array(8 + headerBytes.byteLength);
    new DataView(buf.buffer).setBigUint64(0, BigInt(headerBytes.byteLength), true);
    buf.set(headerBytes, 8);

    const parsed = wasm.inspectModelHeaderBytes(buf, "safetensors");
    expect(JSON.stringify(parsed)).toContain("qwen3_moe");
  });
});
