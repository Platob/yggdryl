import type { CliContext } from "../lib/context.js";
import { formatBytes, renderTable, type TableStyle } from "../lib/format.js";
import { isRecord, pickArr, pickBool, pickNum, pickStr } from "../lib/normalize.js";
import { DaemonRpcError } from "../server/types.js";
import { renderDatasetResultRows } from "./data-runtime.js";

function parseBindings(bindSpecs?: string[]): Record<string, string> {
  const bindings: Record<string, string> = {};
  if (!bindSpecs) return bindings;
  for (const spec of bindSpecs) {
    const eq = spec.indexOf("=");
    if (eq <= 0 || eq === spec.length - 1) {
      throw new Error(`Invalid --bind "${spec}". Expected "<table_name>=<uri>".`);
    }
    const name = spec.slice(0, eq).trim();
    const uri = spec.slice(eq + 1).trim();
    bindings[name] = uri;
  }
  return bindings;
}

const DEFAULT_DUCKDB_EXT_INFO: Record<string, unknown> = {
  extension_name: "yggdryl",
  embedded_cli: "Zero-install active inside `yggdryl sql \"...\"` and MCP `yggdryl_sql`",
  standalone_install_sql: [
    "INSTALL yggdryl FROM community;",
    "LOAD yggdryl;",
  ],
  local_unsigned_load_sql: "duckdb -unsigned -c \"LOAD 'yggdryl.duckdb_extension'; SELECT * FROM yggdryl_ls('.', false);\"",
  functions: [
    { name: "yggdryl_scan(uri)", kind: "table", description: "Zero-copy Arrow C Data scan across all 10 table formats, .gz/.zst/.lz4, .zip#entry, Excel #Sheet, s3:// & mem://" },
    { name: "yggdryl_iceberg(uri)", kind: "table", description: "Read Apache Iceberg v3 tables with roaring DeletionVectors, branches & snapshot time-travel" },
    { name: "yggdryl_ls(uri, recursive)", kind: "table", description: "Stream directory/bucket listings as relational rows (uri, scheme, size_bytes, media_type)" },
    { name: "yggdryl_glob(pattern)", kind: "table", description: "Stream wildcard URI matches across local filesystems and S3 prefixes" },
    { name: "yggdryl_xxh3_64(val [, seed])", kind: "scalar", description: "Deterministic 64-bit XXH3 hash over strings or blobs" },
    { name: "yggdryl_xxh3_128(val [, seed])", kind: "scalar", description: "Deterministic 128-bit XXH3 hex digest over strings or blobs" },
    { name: "yggdryl_uuid_v7()", kind: "scalar", description: "Monotonic RFC 9562 time-ordered UUIDv7 generator" },
    { name: "yggdryl_uuid_event(ts_ns, key)", kind: "scalar", description: "Deterministic nanosecond-timestamped event UUIDv7 derived from (ts_ns, key)" },
  ],
  docs_command: "yggdryl docs show duckdb-ext",
};

async function runDuckDbExtensionInfo(ctx: CliContext, json?: boolean): Promise<void> {
  let info: Record<string, unknown> = DEFAULT_DUCKDB_EXT_INFO;
  try {
    const remote = await ctx.transport.call<Record<string, unknown>>(
      "sql.duckdb_ext_info",
      {},
      ctx.rpcOptions(),
    );
    if (isRecord(remote) && Object.keys(remote).length > 0 && remote["method"] !== "sql.duckdb_ext_info") {
      info = { ...DEFAULT_DUCKDB_EXT_INFO, ...remote };
    }
  } catch (err) {
    if (!(err instanceof DaemonRpcError)) {
      // Keep built-in extension manifest so offline/WASM environments always succeed
    }
  }

  if (json) {
    ctx.out.json(info);
    return;
  }

  const { out } = ctx;
  const { c } = out;
  out.section("Yggdryl DuckDB 2.0 Extension & Registered Functions");
  out.kv("Extension", c.boldCyan(String(info["extension_name"] ?? "yggdryl")));
  out.kv("Embedded mode", c.boldGreen("Zero-install inside `yggdryl sql` & MCP `yggdryl_sql`"));
  if (typeof info["extension_path"] === "string") {
    out.kv("Local binary", String(info["extension_path"]));
  }
  out.println();
  out.println(`  ${c.bold("Standalone DuckDB CLI / Python / Node.js:")}`);
  const sqlLines = pickArr<string>(info, "standalone_install_sql");
  for (const line of sqlLines.length > 0 ? sqlLines : ["INSTALL yggdryl FROM community;", "LOAD yggdryl;"]) {
    out.println(`    ${c.cyan(line)}`);
  }
  const localUnsigned = pickStr(info, "local_unsigned_load_sql");
  if (localUnsigned) {
    out.println(`    ${c.dim(`# Or load local build:`)} ${localUnsigned}`);
  }

  const funcs = pickArr<Record<string, unknown>>(info, "functions");
  if (funcs.length > 0) {
    out.println();
    out.println(
      renderTable(
        [
          { key: "name", header: "FUNCTION" },
          { key: "kind", header: "KIND" },
          { key: "description", header: "DESCRIPTION" },
        ],
        funcs.map((f) => ({
          name: pickStr(f, "name", "signature") ?? "yggdryl_fn",
          kind: pickStr(f, "kind", "type") ?? "table",
          description: pickStr(f, "description", "summary") ?? "—",
        })),
        { style: "box", color: c, indent: "  " },
      ),
    );
  }

  out.println(
    c.dim("\n  Full guide & URI-native MERGE INTO examples: `yggdryl docs show duckdb-ext`"),
  );
}

export async function runSqlCommand(
  ctx: CliContext,
  query: string | undefined,
  opts: {
    bind?: string[];
    out?: string;
    mode?: string;
    by?: string;
    orderBy?: string;
    keep?: "first" | "last";
    limit?: number;
    style?: TableStyle;
    installDuckdbExt?: boolean;
    json?: boolean;
  },
): Promise<void> {
  if (opts.installDuckdbExt) {
    await runDuckDbExtensionInfo(ctx, opts.json);
    if (!query) return;
  }

  const trimmedQuery = query?.trim() ?? "";
  if (!trimmedQuery) {
    throw new Error(
      "Missing SQL <query>. Provide a SQL query (e.g. `yggdryl sql \"SELECT * FROM './users.parquet'\"`) or pass `--install-duckdb-ext` (see `yggdryl docs show duckdb-ext`).",
    );
  }

  const bindings = parseBindings(opts.bind);
  const result = await ctx.transport.call<Record<string, unknown>>(
    "sql.query",
    {
      query: trimmedQuery,
      bindings,
      bind: opts.bind,
      out: opts.out,
      outputUri: opts.out,
      output_uri: opts.out,
      mode: opts.mode,
      by: opts.by,
      orderBy: opts.orderBy,
      order_by: opts.orderBy,
      keep: opts.keep,
      limit: opts.limit,
    },
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  if (pickBool(result, "dml") === true) {
    const targetUri = pickStr(result, "target_uri", "targetUri", "uri") ?? opts.out ?? "target";
    const dmlMode = pickStr(result, "mode") ?? opts.mode ?? "dml";
    const report = isRecord(result["write_report"]) ? result["write_report"] : {};
    const rowsAffected =
      pickNum(result, "rows_affected", "rowsAffected", "rows_written", "rowsWritten") ??
      pickNum(report, "rows_written", "rowsWritten", "rows_affected");
    const bytesWritten = pickNum(report, "bytes_written", "bytesWritten", "size_bytes");
    const extraParts = [
      `mode: ${dmlMode}`,
      rowsAffected !== undefined ? `${rowsAffected} row(s) affected` : undefined,
      bytesWritten !== undefined ? formatBytes(bytesWritten) : undefined,
    ]
      .filter(Boolean)
      .join(", ");
    ctx.out.println(
      `${ctx.out.c.boldGreen("✓")} Executed URI-SQL DML -> ${ctx.out.c.cyan(targetUri)} (${extraParts}).`,
    );
    return;
  }

  if (opts.out && !Array.isArray(result["rows"])) {
    const written = pickNum(result, "rowsWritten", "rows_written", "rowCount", "row_count");
    ctx.out.println(
      `${ctx.out.c.boldGreen("✓")} Executed SQL query -> ${ctx.out.c.cyan(opts.out)}${written !== undefined ? ` (${written} rows, mode: ${opts.mode ?? "overwrite"})` : ""}.`,
    );
    return;
  }

  renderDatasetResultRows(ctx, result, opts.style ?? "box");
}
