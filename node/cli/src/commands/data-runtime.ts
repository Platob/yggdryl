import type { CliContext } from "../lib/context.js";
import { formatBytes, renderTable, type TableStyle } from "../lib/format.js";
import { resolveInputRows } from "../lib/io-input.js";
import { pickArr, pickBool, pickNum, pickStr } from "../lib/normalize.js";

function parseSelectorCols(by?: string): string[] | undefined {
  if (!by) return undefined;
  const lower = by.trim().toLowerCase();
  const isPredicate =
    lower.startsWith("where ") ||
    by.includes("=") ||
    by.includes("<") ||
    by.includes(">") ||
    lower.includes(" between ") ||
    lower.includes(" in ") ||
    lower.includes(" and ") ||
    lower.includes(" or ");
  if (isPredicate) return undefined;
  const cols = by
    .split(",")
    .map((s) => s.trim())
    .filter(Boolean);
  return cols.length > 0 ? cols : undefined;
}

export function renderDatasetResultRows(
  ctx: CliContext,
  result: Record<string, unknown>,
  style: TableStyle = "box",
): void {
  const rows = Array.isArray(result)
    ? (result as Record<string, unknown>[])
    : pickArr<Record<string, unknown>>(result, "rows", "records", "data", "items");

  const colsRaw = pickArr<unknown>(result, "columns", "fields", "schema");
  const colDefs = colsRaw
    .map((col) => {
      if (typeof col === "string") return { key: col, header: col };
      const name = pickStr(col, "name", "key", "column");
      return name ? { key: name, header: name } : null;
    })
    .filter((c): c is { key: string; header: string } => c !== null);

  ctx.out.println(renderTable(colDefs, rows, { style, color: ctx.out.c }));
  if (style !== "json" && style !== "jsonl" && style !== "csv" && style !== "tsv") {
    const total = pickNum(result, "totalRows", "total_rows", "rowCount", "row_count") ?? rows.length;
    const elapsedMs = pickNum(result, "elapsedMs", "elapsed_ms");
    ctx.out.println(
      ctx.out.c.dim(
        `(${rows.length}${total > rows.length ? ` of ${total}` : ""} rows${elapsedMs !== undefined ? ` · ${elapsedMs.toFixed(1)} ms` : ""})`,
      ),
    );
  }
}

export async function runDataRead(
  ctx: CliContext,
  uri: string,
  opts: {
    format?: string;
    sheet?: string;
    where?: string;
    select?: string[];
    limit?: number;
    offset?: number;
    by?: string;
    orderBy?: string;
    keep?: "first" | "last";
    deduplicate?: boolean;
    style?: TableStyle;
    json?: boolean;
  },
): Promise<void> {
  const byCols = parseSelectorCols(opts.by);
  const result = await ctx.transport.call<Record<string, unknown>>(
    "data.read",
    {
      uri,
      format: opts.format,
      ...(opts.sheet ? { sheet: opts.sheet } : {}),
      where: opts.where,
      select: opts.select,
      limit: opts.limit,
      offset: opts.offset,
      by: byCols && byCols.length > 1 ? byCols : opts.by,
      byColumns: byCols,
      orderBy: opts.orderBy,
      order_by: opts.orderBy,
      keep: opts.keep,
      deduplicate: Boolean(opts.deduplicate),
    },
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  renderDatasetResultRows(ctx, result, opts.style ?? "box");
}

export async function runDataWrite(
  ctx: CliContext,
  uri: string,
  opts: {
    input?: string;
    format?: string;
    sheet?: string;
    mode?: string;
    by?: string;
    orderBy?: string;
    keep?: "first" | "last";
    compression?: string;
    partitionBy?: string[];
    json?: boolean;
  },
): Promise<void> {
  const rows = await resolveInputRows(opts.input, ctx.cwd, ctx.stdin, ctx.isTTY);
  const byCols = parseSelectorCols(opts.by);

  const result = await ctx.transport.call<Record<string, unknown>>(
    "data.write",
    {
      uri,
      rows,
      format: opts.format,
      ...(opts.sheet ? { sheet: opts.sheet } : {}),
      mode: opts.mode ?? "append",
      by: byCols && byCols.length > 1 ? byCols : opts.by,
      byColumns: byCols,
      orderBy: opts.orderBy,
      order_by: opts.orderBy,
      keep: opts.keep,
      compression: opts.compression,
      partitionBy: opts.partitionBy,
      partition_by: opts.partitionBy,
    },
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const written = pickNum(result, "rowsWritten", "rows_written", "written", "count") ?? rows.length;
  const mode = pickStr(result, "mode") ?? opts.mode ?? "append";
  ctx.out.println(
    `${ctx.out.c.boldGreen("✓")} Wrote ${ctx.out.c.bold(String(written))} row(s) to ${ctx.out.c.cyan(uri)} (mode: ${mode}${opts.by ? `, by: ${opts.by}` : ""}).`,
  );
}

export async function runDataConvert(
  ctx: CliContext,
  sourceUri: string,
  targetUri: string,
  opts: {
    sourceFormat?: string;
    targetFormat?: string;
    sheet?: string;
    mode?: string;
    by?: string;
    orderBy?: string;
    keep?: "first" | "last";
    where?: string;
    select?: string[];
    limit?: number;
    compression?: string;
    partitionBy?: string[];
    json?: boolean;
  },
): Promise<void> {
  const byCols = parseSelectorCols(opts.by);
  const result = await ctx.transport.call<Record<string, unknown>>(
    "data.convert",
    {
      sourceUri,
      source_uri: sourceUri,
      targetUri,
      target_uri: targetUri,
      sourceFormat: opts.sourceFormat,
      source_format: opts.sourceFormat,
      targetFormat: opts.targetFormat,
      target_format: opts.targetFormat,
      ...(opts.sheet ? { sheet: opts.sheet } : {}),
      mode: opts.mode ?? "overwrite",
      by: byCols && byCols.length > 1 ? byCols : opts.by,
      byColumns: byCols,
      orderBy: opts.orderBy,
      order_by: opts.orderBy,
      keep: opts.keep,
      where: opts.where,
      select: opts.select,
      limit: opts.limit,
      compression: opts.compression,
      partitionBy: opts.partitionBy,
      partition_by: opts.partitionBy,
    },
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const rows = pickNum(result, "rowsWritten", "rows_written", "rows", "count");
  ctx.out.println(
    `${ctx.out.c.boldGreen("✓")} Converted ${ctx.out.c.cyan(sourceUri)} -> ${ctx.out.c.cyan(targetUri)}${rows !== undefined ? ` (${rows} rows, mode: ${opts.mode ?? "overwrite"})` : ""}.`,
  );
}

export async function runDataSchema(
  ctx: CliContext,
  uri: string,
  opts: { format?: string; sheet?: string; json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "data.schema",
    { uri, format: opts.format, ...(opts.sheet ? { sheet: opts.sheet } : {}) },
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const fields = Array.isArray(result)
    ? (result as Record<string, unknown>[])
    : pickArr<Record<string, unknown>>(result, "fields", "columns", "schema");

  ctx.out.section(`Arrow Dataset Schema: ${uri}`);
  const rows = fields.map((f, idx) => ({
    index: String(pickNum(f, "id", "index") ?? idx + 1),
    name: pickStr(f, "name", "column") ?? "col",
    type: pickStr(f, "dataType", "data_type", "type", "arrowType") ?? "Utf8",
    nullable: pickBool(f, "nullable") !== false ? "YES" : "NO",
  }));

  ctx.out.println(
    renderTable(
      [
        { key: "index", header: "#", align: "right" },
        { key: "name", header: "COLUMN" },
        { key: "type", header: "ARROW TYPE" },
        { key: "nullable", header: "NULLABLE" },
      ],
      rows,
      { style: "box", color: ctx.out.c, indent: "  " },
    ),
  );
}

export async function runDataStats(
  ctx: CliContext,
  uri: string,
  opts: { format?: string; sheet?: string; json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "data.stats",
    { uri, format: opts.format, ...(opts.sheet ? { sheet: opts.sheet } : {}) },
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const { out } = ctx;
  out.section(`Dataset Statistics: ${uri}`);
  out.kv("Format", pickStr(result, "format") ?? opts.format ?? "auto");
  out.kv("Row count", String(pickNum(result, "rowCount", "row_count", "rows") ?? "—"));
  out.kv("Total size", formatBytes(pickNum(result, "sizeBytes", "size_bytes", "bytes")));
  const files = pickNum(result, "fileCount", "file_count", "files");
  if (files !== undefined) out.kv("Files / segments", String(files));

  const cols = pickArr<Record<string, unknown>>(result, "columns", "columnStats", "column_stats");
  if (cols.length > 0) {
    out.println();
    const rows = cols.map((col) => ({
      name: pickStr(col, "name", "column") ?? "col",
      type: pickStr(col, "type", "dataType", "data_type") ?? "—",
      nulls: String(pickNum(col, "nullCount", "null_count", "nulls") ?? 0),
      min: pickStr(col, "min", "minValue", "min_value") ?? "—",
      max: pickStr(col, "max", "maxValue", "max_value") ?? "—",
    }));
    out.println(
      renderTable(
        [
          { key: "name", header: "COLUMN" },
          { key: "type", header: "TYPE" },
          { key: "nulls", header: "NULLS", align: "right" },
          { key: "min", header: "MIN" },
          { key: "max", header: "MAX" },
        ],
        rows,
        { style: "box", color: out.c, indent: "  " },
      ),
    );
  }
}

export async function runDataLs(
  ctx: CliContext,
  uri: string,
  opts: { recursive?: boolean; json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "data.ls",
    { uri, recursive: Boolean(opts.recursive) },
    ctx.rpcOptions(),
  );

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
      ctx.out.println(`  ${entryUri}${size !== undefined ? ` ${ctx.out.c.dim(`(${formatBytes(size)})`)}` : ""}`);
    }
  }
}

export async function runDataGlob(
  ctx: CliContext,
  pattern: string,
  opts: { json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "data.glob",
    { pattern },
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const matches = Array.isArray(result)
    ? (result as unknown[])
    : pickArr<unknown>(result, "matches", "entries", "items", "files");

  ctx.out.section(`Glob Matches: ${pattern} (${matches.length})`);
  for (const item of matches) {
    ctx.out.println(`  ${typeof item === "string" ? item : (pickStr(item, "uri", "path") ?? JSON.stringify(item))}`);
  }
}

export async function runDataCompress(
  ctx: CliContext,
  source: string,
  target: string,
  opts: { codec?: string; level?: string; json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "data.compress",
    { source, target, codec: opts.codec, level: opts.level },
    ctx.rpcOptions(),
  );
  if (opts.json) {
    ctx.out.json(result);
    return;
  }
  const outBytes = pickNum(result, "outputBytes", "output_bytes", "bytes");
  ctx.out.println(
    `${ctx.out.c.boldGreen("✓")} Compressed ${source} -> ${ctx.out.c.cyan(target)}${outBytes ? ` (${formatBytes(outBytes)})` : ""}.`,
  );
}

export async function runDataDecompress(
  ctx: CliContext,
  source: string,
  target: string,
  opts: { json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "data.decompress",
    { source, target },
    ctx.rpcOptions(),
  );
  if (opts.json) {
    ctx.out.json(result);
    return;
  }
  const outBytes = pickNum(result, "outputBytes", "output_bytes", "bytes");
  ctx.out.println(
    `${ctx.out.c.boldGreen("✓")} Decompressed ${source} -> ${ctx.out.c.cyan(target)}${outBytes ? ` (${formatBytes(outBytes)})` : ""}.`,
  );
}

export async function runDataZip(
  ctx: CliContext,
  action: "list" | "pack" | "unpack",
  archive: string,
  sources: string[],
  targetDir: string | undefined,
  opts: { json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "data.zip",
    {
      action,
      archive,
      ...(sources.length > 0 ? { sources } : {}),
      ...(targetDir ? { targetDir, target_dir: targetDir } : {}),
    },
    ctx.rpcOptions(),
  );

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
