import type { CliContext } from "../lib/context.js";
import { formatBytes, renderTable, type TableStyle } from "../lib/format.js";
import { resolveInputRows } from "../lib/io-input.js";
import { isRecord, pickArr, pickBool, pickNum, pickStr } from "../lib/normalize.js";
import { DaemonRpcError } from "../server/types.js";
import { renderDatasetResultRows } from "./data-runtime.js";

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

async function callTableWithDataFallback(
  ctx: CliContext,
  method: string,
  fallbackDataMethod: string,
  params: Record<string, unknown>,
): Promise<Record<string, unknown>> {
  try {
    return await ctx.transport.call<Record<string, unknown>>(method, params, ctx.rpcOptions());
  } catch (err) {
    if (err instanceof DaemonRpcError && err.code === -32601) {
      return await ctx.transport.call<Record<string, unknown>>(
        fallbackDataMethod,
        params,
        ctx.rpcOptions(),
      );
    }
    throw err;
  }
}

export async function runTableRead(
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
  const result = await callTableWithDataFallback(ctx, "table.read", "data.read", {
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
  });

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  renderDatasetResultRows(ctx, result, opts.style ?? "box");
}

export async function runTableWrite(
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

  const result = await callTableWithDataFallback(ctx, "table.write", "data.write", {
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
  });

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const written = pickNum(result, "rowsWritten", "rows_written", "written", "count") ?? rows.length;
  const mode = pickStr(result, "mode") ?? opts.mode ?? "append";
  ctx.out.println(
    `${ctx.out.c.boldGreen("✓")} Wrote ${ctx.out.c.bold(String(written))} row(s) to ${ctx.out.c.cyan(uri)} (mode: ${mode}${opts.sheet ? `, sheet: ${opts.sheet}` : ""}${opts.by ? `, by: ${opts.by}` : ""}).`,
  );
}

export async function runTableConvert(
  ctx: CliContext,
  sourceUri: string,
  targetUri: string,
  opts: {
    sourceFormat?: string;
    targetFormat?: string;
    sheet?: string;
    sourceSheet?: string;
    targetSheet?: string;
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
  const result = await callTableWithDataFallback(ctx, "table.convert", "data.convert", {
    sourceUri,
    source_uri: sourceUri,
    targetUri,
    target_uri: targetUri,
    sourceFormat: opts.sourceFormat,
    source_format: opts.sourceFormat,
    targetFormat: opts.targetFormat,
    target_format: opts.targetFormat,
    ...(opts.sheet ? { sheet: opts.sheet } : {}),
    ...(opts.sourceSheet ? { source_sheet: opts.sourceSheet, sourceSheet: opts.sourceSheet } : {}),
    ...(opts.targetSheet ? { target_sheet: opts.targetSheet, targetSheet: opts.targetSheet } : {}),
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
  });

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const rows = pickNum(result, "rowsWritten", "rows_written", "rows", "count");
  ctx.out.println(
    `${ctx.out.c.boldGreen("✓")} Converted ${ctx.out.c.cyan(sourceUri)} -> ${ctx.out.c.cyan(targetUri)}${rows !== undefined ? ` (${rows} rows, mode: ${opts.mode ?? "overwrite"})` : ""}.`,
  );
}

export async function runTableSchema(
  ctx: CliContext,
  uri: string,
  opts: { format?: string; sheet?: string; json?: boolean },
): Promise<void> {
  const result = await callTableWithDataFallback(ctx, "table.schema", "data.schema", {
    uri,
    format: opts.format,
    ...(opts.sheet ? { sheet: opts.sheet } : {}),
  });

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const fields = Array.isArray(result)
    ? (result as Record<string, unknown>[])
    : pickArr<Record<string, unknown>>(result, "fields", "columns", "schema");

  ctx.out.section(`Arrow Table Schema: ${uri}${opts.sheet ? ` (sheet: ${opts.sheet})` : ""}`);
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

  const meta = result["metadata"] ?? result["schema_metadata"];
  if (isRecord(meta) && Object.keys(meta).length > 0) {
    const metaBytes = pickNum(result, "metadata_bytes", "metadataBytes");
    ctx.out.println(
      ctx.out.c.dim(
        `  Schema metadata (${Object.keys(meta).length} key(s)${metaBytes !== undefined ? `, ${formatBytes(metaBytes)} / <65 KB cap` : ""})`,
      ),
    );
  }
}

export async function runTableStats(
  ctx: CliContext,
  uri: string,
  opts: { format?: string; sheet?: string; json?: boolean },
): Promise<void> {
  const result = await callTableWithDataFallback(ctx, "table.stats", "data.stats", {
    uri,
    format: opts.format,
    ...(opts.sheet ? { sheet: opts.sheet } : {}),
  });

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const { out } = ctx;
  out.section(`Table Statistics: ${uri}${opts.sheet ? ` (sheet: ${opts.sheet})` : ""}`);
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

export async function runTableCompact(
  ctx: CliContext,
  uri: string,
  opts: { format?: string; chunkRows?: number; json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "table.compact",
    {
      uri,
      ...(opts.format ? { format: opts.format } : {}),
      ...(opts.chunkRows !== undefined
        ? { target_chunk_rows: opts.chunkRows, targetChunkRows: opts.chunkRows }
        : {}),
    },
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const filesWritten = pickNum(result, "files_written", "filesWritten", "files");
  ctx.out.println(
    `${ctx.out.c.boldGreen("✓")} Compacted table ${ctx.out.c.cyan(uri)}${filesWritten !== undefined ? ` (${filesWritten} file(s) written)` : ""}.`,
  );
}
