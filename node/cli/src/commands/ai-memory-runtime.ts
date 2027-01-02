import type { CliContext } from "../lib/context.js";
import {
  formatBytes,
  formatTimestampNs,
  renderMeterBar,
  renderTable,
} from "../lib/format.js";
import { asRecord, pickArr, pickNum, pickStr } from "../lib/normalize.js";
import { DaemonRpcError } from "../server/types.js";

async function callAiMemRpc(
  ctx: CliContext,
  sub: string,
  params: Record<string, unknown>,
): Promise<Record<string, unknown>> {
  try {
    return await ctx.transport.call<Record<string, unknown>>(`ai_memory.${sub}`, params, ctx.rpcOptions());
  } catch (err) {
    if (err instanceof DaemonRpcError && err.code === -32601) {
      return await ctx.transport.call<Record<string, unknown>>(`aiMemory.${sub}`, params, ctx.rpcOptions());
    }
    throw err;
  }
}

export async function runAiMemoryStats(
  ctx: CliContext,
  opts: { json?: boolean },
): Promise<void> {
  const result = await callAiMemRpc(ctx, "stats", {});
  if (opts.json) {
    ctx.out.json(result);
    return;
  }
  const { out } = ctx;
  out.section("Yggdryl ArrowMemoryStore (34-Column Nanosecond Schema + Iceberg v3)");
  out.kv("Total records", String(pickNum(result, "totalRecords", "total_records", "count") ?? 0));
  out.kv("Arrow columns", String(pickNum(result, "schemaColumns", "schema_columns", "columns") ?? 34));
  out.kv(
    "Storage footprint",
    formatBytes(pickNum(result, "sizeBytes", "size_bytes", "arrow_bytes", "total_bytes", "bytes") ?? 0),
  );
  const uri = pickStr(result, "uri", "tableUri", "table_uri");
  if (uri) out.kv("Backing URI", out.c.dim(uri));
}

export async function runAiMemoryRemember(
  ctx: CliContext,
  text: string,
  opts: { category?: string; importance?: number; tags?: string[]; json?: boolean },
): Promise<void> {
  const result = await callAiMemRpc(ctx, "remember", {
    text,
    content: text,
    category: opts.category,
    importance: opts.importance,
    tags: opts.tags,
  });
  if (opts.json) {
    ctx.out.json(result);
    return;
  }
  const rec = asRecord(result["record"] ?? result);
  const id = pickStr(result, "id", "memoryId", "memory_id") ?? pickStr(rec, "id");
  ctx.out.println(
    `${ctx.out.c.boldGreen("✓")} Stored AI memory record${id ? ` ${ctx.out.c.dim(`[${id}]`)}` : ""} (${opts.category ?? pickStr(rec, "category") ?? "semantic"}).`,
  );
}

export async function runAiMemoryRecall(
  ctx: CliContext,
  query: string | undefined,
  opts: { category?: string; limit?: number; json?: boolean },
): Promise<void> {
  const result = await callAiMemRpc(ctx, "recall", {
    query,
    category: opts.category,
    limit: opts.limit,
  });
  if (opts.json) {
    ctx.out.json(result);
    return;
  }
  const items = Array.isArray(result)
    ? (result as Record<string, unknown>[])
    : pickArr<Record<string, unknown>>(result, "records", "memories", "items");
  ctx.out.section(`Recalled AI Memories (${items.length})`);
  if (items.length === 0) {
    ctx.out.println("  (no matching memory records)");
    return;
  }
  const rows = items.map((m) => ({
    id: (pickStr(m, "id", "memoryId", "memory_id") ?? "—").slice(0, 13),
    category: pickStr(m, "category") ?? "semantic",
    importance:
      pickNum(m, "importance", "quality_score", "score") !== undefined
        ? pickNum(m, "importance", "quality_score", "score")!.toFixed(2)
        : "—",
    created: formatTimestampNs((m["createdAtNs"] ?? m["created_at_ns"]) as number | string | undefined),
    content: pickStr(m, "content", "summary", "text") ?? "",
  }));
  ctx.out.println(
    renderTable(
      [
        { key: "id", header: "ID" },
        { key: "category", header: "CATEGORY" },
        { key: "importance", header: "SCORE", align: "right" },
        { key: "created", header: "TIMESTAMP (UTC)" },
        { key: "content", header: "CONTENT" },
      ],
      rows,
      { color: ctx.out.c, indent: "  " },
    ),
  );
}

export async function runAiMemoryListSub(
  ctx: CliContext,
  sub: "audit" | "training",
  opts: { limit?: number; json?: boolean },
): Promise<void> {
  const result = await callAiMemRpc(ctx, sub, { limit: opts.limit });
  if (opts.json) {
    ctx.out.json(result);
    return;
  }
  const items = Array.isArray(result)
    ? (result as Record<string, unknown>[])
    : pickArr<Record<string, unknown>>(result, "records", "items", sub);
  ctx.out.section(`AI Memory ${sub === "audit" ? "Audit Trail" : "Training Dataset"} (${items.length})`);
  if (items.length === 0) {
    ctx.out.println("  (0 records)");
    return;
  }
  ctx.out.println(renderTable([], items, { style: "box", color: ctx.out.c, indent: "  " }));
}

export async function runAiMemoryBranches(
  ctx: CliContext,
  opts: { json?: boolean },
): Promise<void> {
  const result = await callAiMemRpc(ctx, "branches", {});
  if (opts.json) {
    ctx.out.json(result);
    return;
  }
  const branches = Array.isArray(result)
    ? (result as unknown[])
    : pickArr<unknown>(result, "branches", "items");
  ctx.out.section(`AI Memory Iceberg v3 Branches (${branches.length})`);
  for (const b of branches) {
    if (typeof b === "string") {
      ctx.out.println(`  • ${ctx.out.c.bold(b)}`);
    } else {
      ctx.out.println(
        `  • ${ctx.out.c.bold(pickStr(b, "name") ?? "main")} ${ctx.out.c.dim(`(snapshot ${pickStr(b, "snapshotId", "snapshot_id") ?? "head"})`)}`,
      );
    }
  }
}

export async function runAiMemoryCompact(
  ctx: CliContext,
  opts: { json?: boolean },
): Promise<void> {
  const result = await callAiMemRpc(ctx, "compact", {});
  if (opts.json) {
    ctx.out.json(result);
    return;
  }
  ctx.out.println(`${ctx.out.c.boldGreen("✓")} Compacted ArrowMemoryStore Iceberg v3 segments.`);
}

export async function runDramStatus(
  ctx: CliContext,
  opts: { json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "dram.status",
    {},
    ctx.rpcOptions(),
  );
  if (opts.json) {
    ctx.out.json(result);
    return;
  }
  const { out } = ctx;
  const stats = Object.keys(asRecord(result["stats"])).length > 0 ? asRecord(result["stats"]) : result;
  const ramUsed = pickNum(stats, "ramUsedBytes", "ram_used_bytes", "usedBytes") ?? 0;
  const ramCap = pickNum(stats, "ramCapacityBytes", "ram_capacity_bytes", "ram_cap_bytes", "capacityBytes") ?? 0;
  const spillBytes = pickNum(stats, "diskSpillBytes", "disk_spill_bytes", "disk_used_bytes", "spilledBytes") ?? 0;
  const tables =
    pickNum(stats, "tableCount", "table_count", "allocations") ??
    (pickNum(stats, "ram_entries") ?? 0) + (pickNum(stats, "disk_entries") ?? 0);

  out.section("Yggdryl DramPool (RAM + OS Mmap DiskDram Auto-Spill)");
  out.kv("RAM usage", `${renderMeterBar(ramUsed, ramCap || Math.max(1, ramUsed), 20, out.c)} (${formatBytes(ramUsed)} / ${formatBytes(ramCap)})`);
  out.kv("DiskDram mmap spill", formatBytes(spillBytes));
  out.kv("Active DRAM entries", String(tables));
}

export async function runDramGc(
  ctx: CliContext,
  opts: { json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "dram.gc",
    {},
    ctx.rpcOptions(),
  );
  if (opts.json) {
    ctx.out.json(result);
    return;
  }
  const freed = pickNum(result, "freedBytes", "freed_bytes", "reclaimedBytes") ?? 0;
  ctx.out.println(
    `${ctx.out.c.boldGreen("✓")} DramPool garbage collection complete: reclaimed ${ctx.out.c.cyan(formatBytes(freed))}.`,
  );
}
