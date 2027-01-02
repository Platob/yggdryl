import type { CliContext } from "../lib/context.js";
import {
  formatBytes,
  formatTimestampNs,
  parseByteSize,
  renderTable,
  type TableStyle,
} from "../lib/format.js";
import { isRecord, pickArr, pickNum, pickStr } from "../lib/normalize.js";
import { DaemonRpcError } from "../server/types.js";
import { renderDatasetResultRows } from "./data-runtime.js";

async function callIcebergRpc(
  ctx: CliContext,
  primaryMethod: string,
  fallbackMethod: string | undefined,
  params: Record<string, unknown>,
): Promise<Record<string, unknown>> {
  try {
    return await ctx.transport.call<Record<string, unknown>>(primaryMethod, params, ctx.rpcOptions());
  } catch (err) {
    if (fallbackMethod && err instanceof DaemonRpcError && err.code === -32601) {
      return await ctx.transport.call<Record<string, unknown>>(fallbackMethod, params, ctx.rpcOptions());
    }
    throw err;
  }
}

export async function runIcebergQuery(
  ctx: CliContext,
  uri: string,
  opts: {
    where?: string;
    select?: string[];
    limit?: number;
    branch?: string;
    snapshot?: string;
    asOfNs?: string;
    style?: TableStyle;
    json?: boolean;
  },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "iceberg.query",
    {
      uri,
      where: opts.where,
      select: opts.select,
      limit: opts.limit,
      branch: opts.branch,
      snapshotId: opts.snapshot,
      snapshot_id: opts.snapshot,
      asOfNs: opts.asOfNs,
      as_of_ns: opts.asOfNs,
    },
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  renderDatasetResultRows(ctx, result, opts.style ?? "box");
}

export async function runIcebergInspectSubcommand(
  ctx: CliContext,
  sub: "schema" | "stats" | "properties" | "partition-spec" | "branches" | "snapshots" | "explain",
  uri: string,
  opts: { where?: string; branch?: string; json?: boolean },
): Promise<void> {
  const methodMap: Record<typeof sub, [string, string | undefined]> = {
    schema: ["iceberg.schema", undefined],
    stats: ["iceberg.stats", undefined],
    properties: ["iceberg.properties", undefined],
    "partition-spec": ["iceberg.partition_spec", "iceberg.partitionSpec"],
    branches: ["iceberg.branches", undefined],
    snapshots: ["iceberg.snapshots", undefined],
    explain: ["iceberg.explain", undefined],
  };

  const [primary, fallback] = methodMap[sub];
  const result = await callIcebergRpc(ctx, primary, fallback, {
    uri,
    where: opts.where,
    branch: opts.branch,
  });

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const { out } = ctx;
  out.section(`Apache Iceberg v3 (${sub}): ${uri}`);

  if (sub === "schema") {
    const fields = Array.isArray(result)
      ? (result as Record<string, unknown>[])
      : pickArr<Record<string, unknown>>(result, "fields", "columns", "schema");
    const rows = fields.map((f, idx) => ({
      id: String(pickNum(f, "fieldId", "field_id", "id") ?? idx + 1),
      name: pickStr(f, "name") ?? "col",
      type: pickStr(f, "type", "icebergType", "iceberg_type", "dataType") ?? "string",
      required: f["required"] === true || f["nullable"] === false ? "REQUIRED" : "OPTIONAL",
    }));
    out.println(
      renderTable(
        [
          { key: "id", header: "ID", align: "right" },
          { key: "name", header: "FIELD" },
          { key: "type", header: "ICEBERG v3 TYPE" },
          { key: "required", header: "MODE" },
        ],
        rows,
        { style: "box", color: out.c, indent: "  " },
      ),
    );
    return;
  }

  if (sub === "branches") {
    const refs = Array.isArray(result)
      ? (result as unknown[])
      : pickArr<unknown>(result, "branches", "refs", "items");
    const tags = Array.isArray(result) ? [] : pickArr<unknown>(result, "tags");
    const rows: Array<{ name: string; type: string; snapshot: string }> = [];
    for (const r of refs) {
      if (Array.isArray(r)) {
        rows.push({
          name: String(r[0] ?? "main"),
          type: "branch",
          snapshot: String(r[1] ?? "—"),
        });
      } else {
        rows.push({
          name: pickStr(r, "name", "ref") ?? "main",
          type: pickStr(r, "type", "kind") ?? "branch",
          snapshot: pickStr(r, "snapshotId", "snapshot_id", "snapshot") ?? "—",
        });
      }
    }
    for (const t of tags) {
      if (Array.isArray(t)) {
        rows.push({
          name: String(t[0] ?? "tag"),
          type: "tag",
          snapshot: String(t[1] ?? "—"),
        });
      } else {
        rows.push({
          name: pickStr(t, "name", "ref") ?? "tag",
          type: pickStr(t, "type", "kind") ?? "tag",
          snapshot: pickStr(t, "snapshotId", "snapshot_id", "snapshot") ?? "—",
        });
      }
    }
    out.println(
      renderTable(
        [
          { key: "name", header: "REF" },
          { key: "type", header: "KIND" },
          { key: "snapshot", header: "SNAPSHOT ID" },
        ],
        rows,
        { style: "box", color: out.c, indent: "  " },
      ),
    );
    return;
  }

  if (sub === "snapshots") {
    const snaps = Array.isArray(result)
      ? (result as Record<string, unknown>[])
      : pickArr<Record<string, unknown>>(result, "snapshots", "items");
    const rows = snaps.map((s) => ({
      id: String(pickNum(s, "snapshotId", "snapshot_id", "id") ?? pickStr(s, "snapshotId", "snapshot_id", "id") ?? "—"),
      operation:
        pickStr(s, "operation", "op") ??
        (isRecord(s["summary"]) ? pickStr(s["summary"], "operation") : undefined) ??
        "append",
      timestamp: formatTimestampNs(
        (s["timestampNs"] ??
          s["timestamp_ns"] ??
          (typeof s["timestamp-ms"] === "number" ? s["timestamp-ms"] * 1_000_000 : undefined)) as
          | number
          | string
          | undefined,
      ),
      records: String(
        pickNum(s, "totalRecords", "total_records", "records") ??
          (isRecord(s["summary"]) ? pickStr(s["summary"], "total-records", "added-records") : undefined) ??
          "—",
      ),
    }));
    out.println(
      renderTable(
        [
          { key: "id", header: "SNAPSHOT ID" },
          { key: "operation", header: "OP" },
          { key: "timestamp", header: "UTC TIMESTAMP (NS)" },
          { key: "records", header: "RECORDS", align: "right" },
        ],
        rows,
        { style: "box", color: out.c, indent: "  " },
      ),
    );
    return;
  }

  if (sub === "properties") {
    const props = isRecord(result["properties"])
      ? result["properties"]
      : isRecord(result["raw_properties"])
        ? result["raw_properties"]
        : result;
    for (const [k, v] of Object.entries(props)) {
      if (typeof v === "string" || typeof v === "number" || typeof v === "boolean") {
        out.kv(k, String(v), 36);
      }
    }
    return;
  }

  if (sub === "explain") {
    const planObj = isRecord(result["plan"]) ? result["plan"] : undefined;
    const planText = pickStr(result, "plan", "explanation", "canonical_sql") ?? "";
    const totalFiles =
      pickNum(result, "totalDataFiles", "total_data_files", "totalFiles") ??
      (planObj ? pickNum(planObj, "files_total", "filesTotal") : undefined);
    const scannedFiles =
      pickNum(result, "scannedDataFiles", "scanned_data_files", "scannedFiles") ??
      (planObj ? pickNum(planObj, "files_to_scan", "filesToScan") : undefined);
    const prunedFiles =
      pickNum(result, "prunedDataFiles", "pruned_data_files", "prunedFiles") ??
      (planObj
        ? (pickNum(planObj, "files_pruned_by_partition") ?? 0) +
          (pickNum(planObj, "files_pruned_by_zone_map") ?? 0)
        : undefined);
    if (totalFiles !== undefined) {
      out.kv(
        "Zone-map pruning",
        `scanned ${scannedFiles ?? totalFiles} / ${totalFiles} files (${prunedFiles ?? 0} pruned)`,
      );
    }
    if (planText) {
      out.println(`  ${planText}`);
    }
    return;
  }

  // stats or partition-spec generic structured display
  out.kv("Format version", String(pickNum(result, "formatVersion", "format_version") ?? 3));
  const totalRows = pickNum(result, "totalRecords", "total_records", "rowCount", "row_count");
  if (totalRows !== undefined) out.kv("Total records", String(totalRows));
  const activeFiles = pickNum(result, "active_data_files", "activeDataFiles");
  if (activeFiles !== undefined) out.kv("Active data files", String(activeFiles));
  const snapCount = pickNum(result, "snapshot_count", "snapshotCount");
  if (snapCount !== undefined) out.kv("Snapshots", String(snapCount));
  const totalBytes = pickNum(result, "totalBytes", "total_bytes", "sizeBytes");
  if (totalBytes !== undefined) out.kv("Total size", formatBytes(totalBytes));
  const activeSpecObj = isRecord(result["active_spec"])
    ? result["active_spec"]
    : isRecord(result["partition_spec"])
      ? result["partition_spec"]
      : undefined;
  const specs = activeSpecObj
    ? pickArr<Record<string, unknown>>(activeSpecObj, "fields")
    : pickArr<Record<string, unknown>>(result, "fields", "transforms", "spec");
  if (specs.length > 0) {
    const rows = specs.map((sp) => ({
      name: pickStr(sp, "name", "field") ?? "part",
      transform: pickStr(sp, "transform") ?? "identity",
      sourceId: String(pickNum(sp, "sourceId", "source_id", "source-id") ?? "—"),
    }));
    out.println(
      renderTable(
        [
          { key: "name", header: "PARTITION FIELD" },
          { key: "transform", header: "TRANSFORM" },
          { key: "sourceId", header: "SOURCE ID", align: "right" },
        ],
        rows,
        { style: "box", color: out.c, indent: "  " },
      ),
    );
  }
}

export async function runIcebergCompact(
  ctx: CliContext,
  uri: string,
  opts: { branch?: string; targetSize?: string; json?: boolean },
): Promise<void> {
  const targetSizeBytes = opts.targetSize ? parseByteSize(opts.targetSize) : undefined;
  const result = await ctx.transport.call<Record<string, unknown>>(
    "iceberg.compact",
    {
      uri,
      branch: opts.branch,
      targetSizeBytes: targetSizeBytes === "auto" ? undefined : targetSizeBytes,
      target_size_bytes: targetSizeBytes === "auto" ? undefined : targetSizeBytes,
    },
    ctx.rpcOptions(),
  );
  if (opts.json) {
    ctx.out.json(result);
    return;
  }
  const comp = isRecord(result["compaction"]) ? result["compaction"] : result;
  const rewritten =
    pickNum(comp, "rewrittenFiles", "rewritten_files", "filesCompacted", "files_compacted", "merged_files") ?? 0;
  ctx.out.println(
    `${ctx.out.c.boldGreen("✓")} Compacted Iceberg v3 table ${ctx.out.c.cyan(uri)} (${rewritten} data files merged).`,
  );
}

export async function runIcebergExpire(
  ctx: CliContext,
  uri: string,
  opts: { olderThanNs?: string; retainLast?: number; json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "iceberg.expire",
    {
      uri,
      olderThanNs: opts.olderThanNs,
      older_than_ns: opts.olderThanNs,
      retainLast: opts.retainLast,
      retain_last: opts.retainLast,
    },
    ctx.rpcOptions(),
  );
  if (opts.json) {
    ctx.out.json(result);
    return;
  }
  const expired = pickNum(result, "expiredSnapshots", "expired_snapshots", "expired") ?? 0;
  ctx.out.println(
    `${ctx.out.c.boldGreen("✓")} Expired ${expired} historical snapshot(s) on ${ctx.out.c.cyan(uri)}.`,
  );
}

export async function runIcebergDeleteWhere(
  ctx: CliContext,
  uri: string,
  opts: { where: string; branch?: string; json?: boolean },
): Promise<void> {
  const result = await callIcebergRpc(ctx, "iceberg.delete_where", "iceberg.deleteWhere", {
    uri,
    where: opts.where,
    branch: opts.branch,
  });
  if (opts.json) {
    ctx.out.json(result);
    return;
  }
  const deleted = pickNum(result, "deletedRows", "deleted_rows", "deleted") ?? 0;
  ctx.out.println(
    `${ctx.out.c.boldGreen("✓")} Applied Iceberg v3 DeletionVector on ${ctx.out.c.cyan(uri)} (${deleted} row(s) marked deleted).`,
  );
}

export async function runIcebergRef(
  ctx: CliContext,
  op: "create-branch" | "create-tag",
  uri: string,
  name: string,
  opts: { snapshot?: string; json?: boolean },
): Promise<void> {
  const [primary, fallback] =
    op === "create-branch"
      ? ["iceberg.create_branch", "iceberg.createBranch"]
      : ["iceberg.create_tag", "iceberg.createTag"];
  const result = await callIcebergRpc(ctx, primary, fallback, {
    uri,
    name,
    snapshotId: opts.snapshot,
    snapshot_id: opts.snapshot,
  });
  if (opts.json) {
    ctx.out.json(result);
    return;
  }
  ctx.out.println(
    `${ctx.out.c.boldGreen("✓")} Created Iceberg v3 ${op === "create-branch" ? "branch" : "tag"} ${ctx.out.c.bold(name)} on ${ctx.out.c.cyan(uri)}.`,
  );
}

export async function runIcebergSetProperty(
  ctx: CliContext,
  uri: string,
  key: string,
  value: string,
  opts: { json?: boolean },
): Promise<void> {
  const result = await callIcebergRpc(ctx, "iceberg.set_property", "iceberg.setProperty", {
    uri,
    key,
    value,
  });
  if (opts.json) {
    ctx.out.json(result);
    return;
  }
  ctx.out.println(`${ctx.out.c.boldGreen("✓")} Set Iceberg table property ${ctx.out.c.bold(key)}=${value}.`);
}

export async function runIcebergUpdatePartitionSpec(
  ctx: CliContext,
  uri: string,
  spec: string[],
  opts: { json?: boolean },
): Promise<void> {
  const result = await callIcebergRpc(
    ctx,
    "iceberg.update_partition_spec",
    "iceberg.updatePartitionSpec",
    { uri, spec },
  );
  if (opts.json) {
    ctx.out.json(result);
    return;
  }
  ctx.out.println(
    `${ctx.out.c.boldGreen("✓")} Updated Iceberg v3 partition spec on ${ctx.out.c.cyan(uri)} -> [${spec.join(", ")}].`,
  );
}
