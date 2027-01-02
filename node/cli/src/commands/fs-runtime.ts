import type { CliContext } from "../lib/context.js";
import { formatBytes, renderTable } from "../lib/format.js";
import { isRecord, pickArr, pickBool, pickNum, pickStr } from "../lib/normalize.js";
import { DaemonRpcError } from "../server/types.js";

/**
 * Windows-1252 (CP-1252) 0x80..0x9F Unicode mapping table for sanitizing C1 control codepoints
 * when legacy Western European text arrives in UTF-8 / Latin-1 pipelines.
 */
const CP1252_C1_MAP: Readonly<Record<number, string>> = {
  0x80: "\u20AC",
  0x82: "\u201A",
  0x83: "\u0192",
  0x84: "\u201E",
  0x85: "\u2026",
  0x86: "\u2020",
  0x87: "\u2021",
  0x88: "\u02C6",
  0x89: "\u2030",
  0x8a: "\u0160",
  0x8b: "\u2039",
  0x8c: "\u0152",
  0x8e: "\u017D",
  0x91: "\u2018",
  0x92: "\u2019",
  0x93: "\u201C",
  0x94: "\u201D",
  0x95: "\u2022",
  0x96: "\u2013",
  0x97: "\u2014",
  0x98: "\u02DC",
  0x99: "\u2122",
  0x9a: "\u0161",
  0x9b: "\u203A",
  0x9c: "\u0153",
  0x9e: "\u017E",
  0x9f: "\u0178",
};

export function sanitizeUtf8OrCp1252Text(raw: string): string {
  let out = "";
  for (let i = 0; i < raw.length; i++) {
    const code = raw.charCodeAt(i);
    if (code >= 0x80 && code <= 0x9f) {
      out += CP1252_C1_MAP[code] ?? "";
    } else if (code === 0x00) {
      // Strip embedded NUL bytes for safe terminal output
    } else {
      out += raw[i]!;
    }
  }
  return out;
}

async function readStdinText(ctx: CliContext): Promise<string | undefined> {
  if (typeof ctx.stdin === "string") {
    return ctx.stdin;
  }
  if (!ctx.stdin || ctx.isTTY) {
    return undefined;
  }
  const chunks: Uint8Array[] = [];
  const encoder = new TextEncoder();
  for await (const chunk of ctx.stdin) {
    if (typeof chunk === "string") {
      chunks.push(encoder.encode(chunk));
    } else {
      chunks.push(new Uint8Array(chunk.buffer, chunk.byteOffset, chunk.byteLength));
    }
  }
  let total = 0;
  for (const c of chunks) total += c.byteLength;
  const merged = new Uint8Array(total);
  let offset = 0;
  for (const c of chunks) {
    merged.set(c, offset);
    offset += c.byteLength;
  }
  return new TextDecoder().decode(merged);
}

async function callWithLegacyDataFallback(
  ctx: CliContext,
  method: string,
  legacyMethod: string,
  params: Record<string, unknown>,
): Promise<Record<string, unknown>> {
  try {
    return await ctx.transport.call<Record<string, unknown>>(method, params, ctx.rpcOptions());
  } catch (err) {
    if (err instanceof DaemonRpcError && err.code === -32601) {
      return await ctx.transport.call<Record<string, unknown>>(legacyMethod, params, ctx.rpcOptions());
    }
    throw err;
  }
}

export async function runFsLs(
  ctx: CliContext,
  uri: string,
  opts: { recursive?: boolean; json?: boolean },
): Promise<void> {
  const result = await callWithLegacyDataFallback(ctx, "fs.ls", "data.ls", {
    uri,
    recursive: Boolean(opts.recursive),
  });

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const entries = Array.isArray(result)
    ? (result as unknown[])
    : pickArr<unknown>(result, "entries", "items", "files");

  ctx.out.section(`URI Listing: ${uri} (${entries.length})`);
  for (const item of entries) {
    if (typeof item === "string") {
      ctx.out.println(`  ${item}`);
    } else {
      const entryUri = pickStr(item, "uri", "path", "name") ?? JSON.stringify(item);
      const size = pickNum(item, "sizeBytes", "size_bytes", "size");
      ctx.out.println(
        `  ${entryUri}${size !== undefined ? ` ${ctx.out.c.dim(`(${formatBytes(size)})`)}` : ""}`,
      );
    }
  }
}

export async function runFsGlob(
  ctx: CliContext,
  pattern: string,
  opts: { json?: boolean },
): Promise<void> {
  const result = await callWithLegacyDataFallback(ctx, "fs.glob", "data.glob", { pattern });

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const matches = Array.isArray(result)
    ? (result as unknown[])
    : pickArr<unknown>(result, "matches", "entries", "items", "files");

  ctx.out.section(`Glob Matches: ${pattern} (${matches.length})`);
  for (const item of matches) {
    ctx.out.println(
      `  ${typeof item === "string" ? item : (pickStr(item, "uri", "path") ?? JSON.stringify(item))}`,
    );
  }
}

export async function runFsCat(
  ctx: CliContext,
  uri: string,
  opts: { maxBytes?: number; encoding?: string; json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "fs.cat",
    {
      uri,
      ...(opts.maxBytes !== undefined ? { max_bytes: opts.maxBytes, maxBytes: opts.maxBytes } : {}),
      ...(opts.encoding && opts.encoding !== "auto" ? { encoding: opts.encoding } : {}),
    },
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const rawText = pickStr(result, "text", "content", "data") ?? "";
  const sanitized = sanitizeUtf8OrCp1252Text(rawText);
  if (sanitized.endsWith("\n")) {
    ctx.out.write(sanitized);
  } else {
    ctx.out.println(sanitized);
  }
}

export async function runFsPut(
  ctx: CliContext,
  uri: string,
  opts: { content?: string; input?: string; json?: boolean },
): Promise<void> {
  let content = opts.content;
  let inputUri = opts.input;

  if (inputUri === "-") {
    inputUri = undefined;
    content = (await readStdinText(ctx)) ?? "";
  } else if (content === undefined && inputUri === undefined) {
    const piped = await readStdinText(ctx);
    if (piped !== undefined) {
      content = piped;
    } else {
      throw new Error(
        "Missing payload for `yggdryl fs put`. Pass `-c, --content <text>`, `-i, --input <source-uri>`, or pipe stdin.",
      );
    }
  }

  const result = await ctx.transport.call<Record<string, unknown>>(
    "fs.put",
    {
      uri,
      ...(content !== undefined ? { content } : {}),
      ...(inputUri !== undefined ? { input_uri: inputUri, inputUri } : {}),
    },
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const bytesWritten =
    pickNum(result, "bytes_written", "bytesWritten", "bytes") ??
    (content !== undefined ? new TextEncoder().encode(content).byteLength : undefined);
  const hash = pickStr(result, "xxh3_64", "xxh3");
  ctx.out.println(
    `${ctx.out.c.boldGreen("✓")} Wrote ${bytesWritten !== undefined ? formatBytes(bytesWritten) : "payload"} to ${ctx.out.c.cyan(uri)}${hash ? ` ${ctx.out.c.dim(`(xxh3_64: ${hash})`)}` : ""}.`,
  );
}

export async function runFsCp(
  ctx: CliContext,
  source: string,
  target: string,
  opts: { recursive?: boolean; json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "fs.cp",
    {
      source,
      target,
      recursive: Boolean(opts.recursive),
    },
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const files = pickNum(result, "files_copied", "filesCopied", "files");
  const bytes = pickNum(result, "bytes_copied", "bytesCopied", "bytes");
  const details = [
    files !== undefined ? `${files} file(s)` : undefined,
    bytes !== undefined ? formatBytes(bytes) : undefined,
  ]
    .filter(Boolean)
    .join(", ");
  ctx.out.println(
    `${ctx.out.c.boldGreen("✓")} Copied ${ctx.out.c.cyan(source)} -> ${ctx.out.c.cyan(target)}${details ? ` (${details})` : ""}.`,
  );
}

export async function runFsMv(
  ctx: CliContext,
  source: string,
  target: string,
  opts: { json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "fs.mv",
    { source, target },
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  ctx.out.println(
    `${ctx.out.c.boldGreen("✓")} Moved ${ctx.out.c.cyan(source)} -> ${ctx.out.c.cyan(target)}.`,
  );
}

export async function runFsRm(
  ctx: CliContext,
  uri: string,
  opts: { recursive?: boolean; json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "fs.rm",
    { uri, recursive: Boolean(opts.recursive) },
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const deleted = result["deleted"];
  const suffix =
    typeof deleted === "number"
      ? ` (${deleted} object(s) deleted)`
      : deleted === false
        ? " (not found)"
        : "";
  ctx.out.println(`${ctx.out.c.boldGreen("✓")} Removed ${ctx.out.c.cyan(uri)}${suffix}.`);
}

export async function runFsStat(
  ctx: CliContext,
  uri: string,
  opts: { json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "fs.stat",
    { uri },
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const { out } = ctx;
  const exists = pickBool(result, "exists") ?? true;
  out.section(`URI Stat & <65 KB Headers: ${uri}`);
  out.kv("Exists", exists ? out.c.boldGreen("Yes") : out.c.yellow("No"));

  const mediaType = result["media_type"] ?? result["mediaType"];
  if (typeof mediaType === "string") {
    out.kv("MediaType", mediaType);
  } else if (isRecord(mediaType)) {
    const inner = pickStr(mediaType, "inner", "semantic", "mime", "content_type") ?? JSON.stringify(mediaType);
    const outer = pickStr(mediaType, "outer", "compression", "encoding");
    out.kv("MediaType", outer ? `${inner} (${outer})` : inner);
  }

  const byteLen = pickNum(result, "byte_length", "byteLength", "size_bytes", "sizeBytes", "bytes");
  if (byteLen !== undefined) {
    out.kv("Size", `${formatBytes(byteLen)} (${byteLen} bytes)`);
  }

  const hash64 = pickStr(result, "xxh3_64", "xxh3");
  if (hash64) {
    out.kv("XXH3-64", out.c.cyan(hash64));
  }

  const rawHeaders = result["headers"];
  if (isRecord(rawHeaders) && Object.keys(rawHeaders).length > 0) {
    out.println();
    const headerRows = Object.entries(rawHeaders).map(([key, val]) => ({
      key,
      value: Array.isArray(val) ? val.map(String).join(", ") : typeof val === "object" && val !== null ? JSON.stringify(val) : String(val),
    }));
    out.println(
      renderTable(
        [
          { key: "key", header: "HEADER (<65 KB BUDGET)" },
          { key: "value", header: "VALUE" },
        ],
        headerRows,
        { style: "box", color: out.c, indent: "  " },
      ),
    );
  } else if (Array.isArray(rawHeaders) && rawHeaders.length > 0) {
    out.println();
    const headerRows = rawHeaders.map((entry) => {
      if (Array.isArray(entry) && entry.length >= 2) {
        return { key: String(entry[0]), value: String(entry[1]) };
      }
      if (isRecord(entry)) {
        return {
          key: pickStr(entry, "name", "key") ?? "header",
          value: pickStr(entry, "value", "val") ?? JSON.stringify(entry),
        };
      }
      return { key: "header", value: String(entry) };
    });
    out.println(
      renderTable(
        [
          { key: "key", header: "HEADER (<65 KB BUDGET)" },
          { key: "value", header: "VALUE" },
        ],
        headerRows,
        { style: "box", color: out.c, indent: "  " },
      ),
    );
  }
}

export async function runFsHash(
  ctx: CliContext,
  uri: string,
  opts: { seed?: string; json?: boolean },
): Promise<void> {
  let parsedSeed: number | string | undefined;
  if (opts.seed !== undefined && opts.seed.trim() !== "") {
    const asNum = Number(opts.seed);
    if (Number.isInteger(asNum) && asNum >= 0 && Number.isSafeInteger(asNum)) {
      parsedSeed = asNum;
    } else if (/^\d+$/.test(opts.seed.trim())) {
      parsedSeed = opts.seed.trim();
    } else {
      throw new Error(`Invalid --seed "${opts.seed}". Expected a non-negative 64-bit integer.`);
    }
  }

  const result = await ctx.transport.call<Record<string, unknown>>(
    "fs.hash",
    {
      uri,
      ...(parsedSeed !== undefined ? { seed: parsedSeed } : {}),
    },
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const { out } = ctx;
  out.section(`Streaming XXH3 Digest: ${uri}`);
  out.kv("XXH3-64", out.c.boldCyan(String(result["xxh3_64"] ?? "—")));
  out.kv("XXH3-128", out.c.cyan(String(result["xxh3_128"] ?? "—")));
  const bytes = pickNum(result, "bytes", "byte_length", "size_bytes");
  if (bytes !== undefined) {
    out.kv("Bytes hashed", `${formatBytes(bytes)} (${bytes} bytes)`);
  }
  if (parsedSeed !== undefined) {
    out.kv("Seed", String(parsedSeed));
  }
}

export async function runFsCompress(
  ctx: CliContext,
  source: string,
  target: string,
  opts: { codec?: string; level?: string; json?: boolean },
): Promise<void> {
  const result = await callWithLegacyDataFallback(ctx, "fs.compress", "data.compress", {
    source,
    target,
    codec: opts.codec,
    level: opts.level,
  });

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const outBytes = pickNum(result, "outputBytes", "output_bytes", "bytes");
  ctx.out.println(
    `${ctx.out.c.boldGreen("✓")} Compressed ${source} -> ${ctx.out.c.cyan(target)}${outBytes ? ` (${formatBytes(outBytes)})` : ""}.`,
  );
}

export async function runFsDecompress(
  ctx: CliContext,
  source: string,
  target: string,
  opts: { json?: boolean },
): Promise<void> {
  const result = await callWithLegacyDataFallback(ctx, "fs.decompress", "data.decompress", {
    source,
    target,
  });

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const outBytes = pickNum(result, "outputBytes", "output_bytes", "bytes");
  ctx.out.println(
    `${ctx.out.c.boldGreen("✓")} Decompressed ${source} -> ${ctx.out.c.cyan(target)}${outBytes ? ` (${formatBytes(outBytes)})` : ""}.`,
  );
}

export async function runFsZip(
  ctx: CliContext,
  action: "list" | "pack" | "unpack",
  archive: string,
  sources: string[],
  targetDir: string | undefined,
  opts: { json?: boolean },
): Promise<void> {
  const result = await callWithLegacyDataFallback(ctx, "fs.zip", "data.zip", {
    action,
    archive,
    ...(sources.length > 0 ? { sources } : {}),
    ...(targetDir ? { targetDir, target_dir: targetDir } : {}),
  });

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  if (action === "list") {
    const entries = Array.isArray(result)
      ? (result as unknown[])
      : pickArr<unknown>(result, "entries", "files", "items");
    ctx.out.section(`ZIP Archive Entries: ${archive} (${entries.length})`);
    for (const entry of entries) {
      if (typeof entry === "string") {
        ctx.out.println(`  ${entry}`);
      } else {
        const name = pickStr(entry, "name", "path") ?? "entry";
        const size = pickNum(entry, "sizeBytes", "size_bytes", "uncompressedBytes");
        ctx.out.println(`  ${name}${size !== undefined ? ` (${formatBytes(size)})` : ""}`);
      }
    }
    return;
  }

  if (action === "pack") {
    ctx.out.println(
      `${ctx.out.c.boldGreen("✓")} Packed ${sources.length} source(s) into ${ctx.out.c.cyan(archive)}.`,
    );
    return;
  }

  ctx.out.println(
    `${ctx.out.c.boldGreen("✓")} Unpacked ${archive} -> ${ctx.out.c.cyan(targetDir ?? ".")}.`,
  );
}
