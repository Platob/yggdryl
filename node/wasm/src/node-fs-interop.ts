import { mkdir, open, readFile, rename, rm, stat, writeFile } from "node:fs/promises";
import path from "node:path";
import { fileURLToPath } from "node:url";
import type { YggdrylWasmCore } from "./index.js";

const WASM_SINGLE_FILE_EXTENSIONS = [
  ".parquet",
  ".pq",
  ".arrow",
  ".ipc",
  ".feather",
  ".avro",
  ".xlsx",
  ".xlsm",
  ".jsonl",
  ".ndjson",
  ".json",
  ".csv",
  ".tsv",
];

const WASM_COMPRESSION_SUFFIXES = [".gz", ".gzip", ".lz4", ".deflate"];

export interface ResolvedLocalTarget {
  kind: "mem" | "file" | "unsupported";
  uri: string;
  filePath?: string;
}

/**
 * Classifies a URI or local path into `"mem"` (handled natively inside WASM `Mrl`),
 * `"file"` (single-file optimistic Node FS <-> WASM `Uint8Array` bridge), or `"unsupported"`
 * (remote `s3://`, `https://`, `hf://`, `iceberg://`, `.zip#entry`, `#Sheet`, or `.zst` C-codec -> native daemon).
 */
export function classifyWasmStorageUri(rawUri: string, cwd: string = process.cwd()): ResolvedLocalTarget {
  const trimmed = rawUri.trim();
  if (!trimmed) return { kind: "unsupported", uri: rawUri };

  const lower = trimmed.toLowerCase();
  if (
    lower.includes(".zip#") ||
    lower.includes("?entry=") ||
    lower.includes("?sheet=") ||
    lower.endsWith(".zst")
  ) {
    return { kind: "unsupported", uri: trimmed };
  }

  if (lower.startsWith("mem://")) {
    return { kind: "mem", uri: trimmed };
  }

  if (
    lower.startsWith("s3://") ||
    lower.startsWith("s3tables://") ||
    lower.startsWith("http://") ||
    lower.startsWith("https://") ||
    lower.startsWith("hf://") ||
    lower.startsWith("iceberg://") ||
    lower.startsWith("arn:") ||
    lower.startsWith("urn:")
  ) {
    return { kind: "unsupported", uri: trimmed };
  }

  if (lower.startsWith("file://")) {
    if (trimmed.includes("?") || trimmed.includes("#")) {
      return { kind: "unsupported", uri: trimmed };
    }
    try {
      const filePath = fileURLToPath(trimmed);
      return { kind: "file", uri: trimmed, filePath };
    } catch {
      return { kind: "unsupported", uri: trimmed };
    }
  }

  // Plain local path (Windows drive C:\... or relative/POSIX path)
  if (!trimmed.includes("://")) {
    if (trimmed.includes("#") || trimmed.includes("?")) {
      return { kind: "unsupported", uri: trimmed };
    }
    const resolved = path.resolve(cwd, trimmed);
    return { kind: "file", uri: trimmed, filePath: resolved };
  }

  return { kind: "unsupported", uri: trimmed };
}

export function isSingleFileTableCandidate(
  filePath: string,
  explicitFormat?: string,
): boolean {
  const fmt = explicitFormat?.trim().toLowerCase();
  if (fmt === "iceberg" || fmt === "iceberg_v3" || fmt === "dram") {
    return false;
  }
  let clean = filePath.toLowerCase();
  if (clean.endsWith("/") || clean.endsWith("\\")) {
    return false;
  }
  for (const comp of WASM_COMPRESSION_SUFFIXES) {
    if (clean.endsWith(comp)) {
      clean = clean.slice(0, -comp.length);
      break;
    }
  }
  if (fmt && fmt !== "auto") {
    return true;
  }
  return WASM_SINGLE_FILE_EXTENSIONS.some((ext) => clean.endsWith(ext));
}

async function readSingleFileOptimistic(filePath: string): Promise<Uint8Array | "is_dir" | null> {
  try {
    const buf = await readFile(filePath);
    return new Uint8Array(buf.buffer, buf.byteOffset, buf.byteLength);
  } catch (err) {
    const code = (err as NodeJS.ErrnoException).code;
    if (code === "ENOENT") {
      return null;
    }
    if (code === "EISDIR") {
      return "is_dir";
    }
    // On Windows, reading a directory can throw EPERM; confirm via stat
    if (code === "EPERM" || code === "EACCES") {
      const st = await stat(filePath).catch(() => null);
      if (st?.isDirectory()) return "is_dir";
    }
    throw err;
  }
}

async function writeFileAtomicOptimistic(filePath: string, data: Uint8Array): Promise<void> {
  const tmpPath = `${filePath}.yggwasm-${process.pid}-${Date.now()}.tmp`;
  try {
    await writeFile(tmpPath, data);
  } catch (err) {
    if ((err as NodeJS.ErrnoException).code === "ENOENT") {
      await mkdir(path.dirname(filePath), { recursive: true });
      await writeFile(tmpPath, data);
    } else {
      throw err;
    }
  }
  try {
    await rename(tmpPath, filePath);
  } catch {
    await rm(filePath, { force: true }).catch(() => {});
    await rename(tmpPath, filePath);
  }
}

export async function tryReadTableViaWasm(
  wasm: YggdrylWasmCore,
  params: Record<string, unknown>,
  cwd: string = process.cwd(),
): Promise<Record<string, unknown> | null> {
  const rawUri = typeof params["uri"] === "string" ? params["uri"] : "";
  const format = typeof params["format"] === "string" ? params["format"] : undefined;
  const target = classifyWasmStorageUri(rawUri, cwd);

  if (target.kind === "mem") {
    return wasm.rpc("data.read", params);
  }
  if (target.kind !== "file" || !target.filePath || !isSingleFileTableCandidate(target.filePath, format)) {
    return null;
  }

  const bytes = await readSingleFileOptimistic(target.filePath);
  if (bytes === "is_dir") return null; // Multi-part directory table -> delegate to native daemon
  if (bytes === null) {
    return {
      uri: rawUri,
      row_count: 0,
      columns: [],
      rows: [],
      rendered_table: "(0 rows)",
    };
  }

  const res = wasm.readTableBytes(bytes, { ...params, uri: rawUri });
  return { uri: rawUri, ...res };
}

export async function tryWriteTableViaWasm(
  wasm: YggdrylWasmCore,
  params: Record<string, unknown>,
  cwd: string = process.cwd(),
): Promise<Record<string, unknown> | null> {
  const rawUri = typeof params["uri"] === "string" ? params["uri"] : "";
  const format = typeof params["format"] === "string" ? params["format"] : undefined;
  if (Array.isArray(params["partition_by"]) && params["partition_by"].length > 0) {
    return null;
  }

  const target = classifyWasmStorageUri(rawUri, cwd);
  if (target.kind === "mem") {
    return wasm.rpc("data.write", params);
  }
  if (target.kind !== "file" || !target.filePath || !isSingleFileTableCandidate(target.filePath, format)) {
    return null;
  }

  const mode = typeof params["mode"] === "string" ? params["mode"].toLowerCase() : "append";
  let existing: Uint8Array | null = null;
  if (mode !== "overwrite") {
    const readRes = await readSingleFileOptimistic(target.filePath);
    if (readRes === "is_dir") return null;
    existing = readRes;
  } else {
    const st = await stat(target.filePath).catch(() => null);
    if (st?.isDirectory()) return null;
  }

  const { data, report } = wasm.writeTableBytes(existing, { ...params, uri: rawUri });
  await writeFileAtomicOptimistic(target.filePath, data);
  return { uri: rawUri, ...report };
}

export async function tryConvertTableViaWasm(
  wasm: YggdrylWasmCore,
  params: Record<string, unknown>,
  cwd: string = process.cwd(),
): Promise<Record<string, unknown> | null> {
  const srcRaw =
    (typeof params["src_uri"] === "string" && params["src_uri"]) ||
    (typeof params["source_uri"] === "string" && params["source_uri"]) ||
    (typeof params["sourceUri"] === "string" && params["sourceUri"]) ||
    "";
  const dstRaw =
    (typeof params["dst_uri"] === "string" && params["dst_uri"]) ||
    (typeof params["target_uri"] === "string" && params["target_uri"]) ||
    (typeof params["targetUri"] === "string" && params["targetUri"]) ||
    "";
  const srcFmt =
    (typeof params["src_format"] === "string" && params["src_format"]) ||
    (typeof params["source_format"] === "string" && params["source_format"]) ||
    undefined;
  const dstFmt =
    (typeof params["dst_format"] === "string" && params["dst_format"]) ||
    (typeof params["target_format"] === "string" && params["target_format"]) ||
    undefined;

  if (Array.isArray(params["partition_by"]) && params["partition_by"].length > 0) {
    return null;
  }

  const srcTarget = classifyWasmStorageUri(srcRaw, cwd);
  const dstTarget = classifyWasmStorageUri(dstRaw, cwd);

  if (srcTarget.kind === "mem" && dstTarget.kind === "mem") {
    return wasm.rpc("data.convert", params);
  }
  if (
    srcTarget.kind !== "file" ||
    dstTarget.kind !== "file" ||
    !srcTarget.filePath ||
    !dstTarget.filePath ||
    !isSingleFileTableCandidate(srcTarget.filePath, srcFmt) ||
    !isSingleFileTableCandidate(dstTarget.filePath, dstFmt)
  ) {
    return null;
  }

  const srcBytes = await readSingleFileOptimistic(srcTarget.filePath);
  if (srcBytes === "is_dir" || srcBytes === null) return null;

  const mode = typeof params["mode"] === "string" ? params["mode"].toLowerCase() : "overwrite";
  let dstExisting: Uint8Array | null = null;
  if (mode !== "overwrite") {
    const existing = await readSingleFileOptimistic(dstTarget.filePath);
    if (existing === "is_dir") return null;
    dstExisting = existing;
  }

  const { data, report } = wasm.convertTableBytes(srcBytes, dstExisting, {
    ...params,
    src_uri: srcRaw,
    dst_uri: dstRaw,
  });
  await writeFileAtomicOptimistic(dstTarget.filePath, data);
  return { src_uri: srcRaw, dst_uri: dstRaw, ...report };
}

export async function trySchemaTableViaWasm(
  wasm: YggdrylWasmCore,
  params: Record<string, unknown>,
  cwd: string = process.cwd(),
): Promise<Record<string, unknown> | null> {
  const rawUri = typeof params["uri"] === "string" ? params["uri"] : "";
  const format = typeof params["format"] === "string" ? params["format"] : undefined;
  const target = classifyWasmStorageUri(rawUri, cwd);
  if (target.kind === "mem") return wasm.rpc("data.schema", params);
  if (target.kind !== "file" || !target.filePath || !isSingleFileTableCandidate(target.filePath, format)) {
    return null;
  }
  const bytes = await readSingleFileOptimistic(target.filePath);
  if (bytes === "is_dir" || bytes === null) return null;
  return { uri: rawUri, ...wasm.inferTableSchemaBytes(bytes, { ...params, uri: rawUri }) };
}

export async function tryStatsTableViaWasm(
  wasm: YggdrylWasmCore,
  params: Record<string, unknown>,
  cwd: string = process.cwd(),
): Promise<Record<string, unknown> | null> {
  const rawUri = typeof params["uri"] === "string" ? params["uri"] : "";
  const format = typeof params["format"] === "string" ? params["format"] : undefined;
  const target = classifyWasmStorageUri(rawUri, cwd);
  if (target.kind === "mem") return wasm.rpc("data.stats", params);
  if (target.kind !== "file" || !target.filePath || !isSingleFileTableCandidate(target.filePath, format)) {
    return null;
  }
  const bytes = await readSingleFileOptimistic(target.filePath);
  if (bytes === "is_dir" || bytes === null) return null;
  return { uri: rawUri, ...wasm.tableStatsBytes(bytes, { ...params, uri: rawUri }) };
}

export async function tryCompressViaWasm(
  wasm: YggdrylWasmCore,
  params: Record<string, unknown>,
  cwd: string = process.cwd(),
): Promise<Record<string, unknown> | null> {
  const codec = (typeof params["codec"] === "string" ? params["codec"] : "auto").toLowerCase();
  if (codec === "zstd" || codec === "zst" || codec === "zstandard") {
    return null; // C zstd codec runs in native daemon
  }
  const srcRaw =
    (typeof params["src_uri"] === "string" && params["src_uri"]) ||
    (typeof params["source_uri"] === "string" && params["source_uri"]) ||
    (typeof params["source"] === "string" && params["source"]) ||
    (typeof params["uri"] === "string" && params["uri"]) ||
    "";
  const dstRawOpt =
    (typeof params["dst_uri"] === "string" && params["dst_uri"]) ||
    (typeof params["target_uri"] === "string" && params["target_uri"]) ||
    (typeof params["target"] === "string" && params["target"]) ||
    (typeof params["output"] === "string" && params["output"]) ||
    undefined;

  if (dstRawOpt?.toLowerCase().endsWith(".zst")) return null;

  const srcTarget = classifyWasmStorageUri(srcRaw, cwd);
  if (srcTarget.kind === "mem" && (!dstRawOpt || dstRawOpt.toLowerCase().startsWith("mem://"))) {
    return wasm.rpc("data.compress", params);
  }
  if (srcTarget.kind !== "file" || !srcTarget.filePath) return null;

  const rawBytes = await readSingleFileOptimistic(srcTarget.filePath);
  if (rawBytes === "is_dir" || rawBytes === null) return null;

  const level = typeof params["level"] === "string" ? params["level"] : "default";
  const { data, report } = wasm.compressBytes(rawBytes, { codec, level });
  const chosenCodec = typeof report["codec"] === "string" ? report["codec"] : "gzip";
  const ext = chosenCodec === "lz4" ? "lz4" : chosenCodec === "deflate" ? "deflate" : "gz";
  const dstRaw = dstRawOpt ?? `${srcRaw}.${ext}`;
  const dstTarget = classifyWasmStorageUri(dstRaw, cwd);
  if (dstTarget.kind !== "file" || !dstTarget.filePath) return null;

  await writeFileAtomicOptimistic(dstTarget.filePath, data);
  return {
    src_uri: srcRaw,
    dst_uri: dstRaw,
    ...report,
  };
}

export async function tryDecompressViaWasm(
  wasm: YggdrylWasmCore,
  params: Record<string, unknown>,
  cwd: string = process.cwd(),
): Promise<Record<string, unknown> | null> {
  const codec = (typeof params["codec"] === "string" ? params["codec"] : "auto").toLowerCase();
  if (codec === "zstd" || codec === "zst" || codec === "zstandard") return null;

  const srcRaw =
    (typeof params["src_uri"] === "string" && params["src_uri"]) ||
    (typeof params["source_uri"] === "string" && params["source_uri"]) ||
    (typeof params["source"] === "string" && params["source"]) ||
    (typeof params["uri"] === "string" && params["uri"]) ||
    "";
  if (srcRaw.toLowerCase().endsWith(".zst")) return null;

  const dstRawOpt =
    (typeof params["dst_uri"] === "string" && params["dst_uri"]) ||
    (typeof params["target_uri"] === "string" && params["target_uri"]) ||
    (typeof params["target"] === "string" && params["target"]) ||
    (typeof params["output"] === "string" && params["output"]) ||
    undefined;

  const srcTarget = classifyWasmStorageUri(srcRaw, cwd);
  if (srcTarget.kind === "mem" && (!dstRawOpt || dstRawOpt.toLowerCase().startsWith("mem://"))) {
    return wasm.rpc("data.decompress", params);
  }
  if (srcTarget.kind !== "file" || !srcTarget.filePath) return null;

  const srcBytes = await readSingleFileOptimistic(srcTarget.filePath);
  if (srcBytes === "is_dir" || srcBytes === null) return null;
  // Zstd magic check (0x28 B5 2F FD) -> delegate to native daemon
  if (
    srcBytes.byteLength >= 4 &&
    srcBytes[0] === 0x28 &&
    srcBytes[1] === 0xb5 &&
    srcBytes[2] === 0x2f &&
    srcBytes[3] === 0xfd
  ) {
    return null;
  }

  const { data } = wasm.decompressBytes(srcBytes, { codec });
  let dstRaw = dstRawOpt;
  if (!dstRaw) {
    const stripped = srcRaw.replace(/\.(gz|gzip|lz4|deflate)$/i, "");
    dstRaw = stripped !== srcRaw ? stripped : `${srcRaw}.out`;
  }
  const dstTarget = classifyWasmStorageUri(dstRaw, cwd);
  if (dstTarget.kind !== "file" || !dstTarget.filePath) return null;

  await writeFileAtomicOptimistic(dstTarget.filePath, data);
  return {
    src_uri: srcRaw,
    dst_uri: dstRaw,
    output_bytes: data.byteLength,
  };
}

/**
 * Reads only the leading header slice (up to 4 MiB) of a local `.gguf` or `.safetensors` file
 * and parses its binary header via `@yggdryl/wasm` without loading multi-GB tensor weights!
 */
export async function inspectLocalModelHeaderViaWasm(
  wasm: YggdrylWasmCore,
  filePath: string,
): Promise<Record<string, unknown> | null> {
  const fh = await open(filePath, "r").catch(() => null);
  if (!fh) return null;
  try {
    const st = await fh.stat();
    if (!st.isFile() || st.size < 16) return null;
    const cap = Math.min(st.size, 4 * 1024 * 1024);
    const buf = new Uint8Array(cap);
    const { bytesRead } = await fh.read(buf, 0, cap, 0);
    const slice = buf.subarray(0, bytesRead);
    const lower = filePath.toLowerCase();
    const fmt = lower.endsWith(".safetensors") ? "safetensors" : lower.endsWith(".gguf") ? "gguf" : "auto";
    return wasm.inspectModelHeaderBytes(slice, fmt);
  } catch {
    return null;
  } finally {
    await fh.close().catch(() => {});
  }
}
