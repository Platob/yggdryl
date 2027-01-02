import { type Colorizer, createColorizer, stripAnsi, visibleWidth } from "./output.js";

const KIB = 1024;
const MIB = 1024 ** 2;
const GIB = 1024 ** 3;
const TIB = 1024 ** 4;

/**
 * Parses human byte sizes such as "16G", "24GiB", "512MiB", "512M", "1024K", "0", or "auto".
 */
export function parseByteSize(input: string): number | "auto" {
  const trimmed = input.trim();
  if (!trimmed) {
    throw new Error("Byte size cannot be empty.");
  }
  const lower = trimmed.toLowerCase();
  if (lower === "auto" || lower === "default" || lower === "reset" || lower === "none") {
    return "auto";
  }

  const match = /^([0-9]+(?:\.[0-9]+)?)\s*(b|bytes?|k|kb|kib|m|mb|mib|g|gb|gib|t|tb|tib)?$/i.exec(trimmed);
  if (!match) {
    throw new Error(
      `Invalid byte size "${input}". Expected values like "16G", "24GiB", "512MiB", "512M", or "auto".`,
    );
  }

  const num = Number(match[1]);
  if (!Number.isFinite(num) || num < 0) {
    throw new Error(`Invalid numeric byte size "${input}".`);
  }

  const unit = (match[2] ?? "b").toLowerCase();
  let multiplier = 1;
  switch (unit) {
    case "b":
    case "byte":
    case "bytes":
      multiplier = 1;
      break;
    case "k":
    case "kb":
    case "kib":
      multiplier = KIB;
      break;
    case "m":
    case "mb":
    case "mib":
      multiplier = MIB;
      break;
    case "g":
    case "gb":
    case "gib":
      multiplier = GIB;
      break;
    case "t":
    case "tb":
    case "tib":
      multiplier = TIB;
      break;
    default:
      throw new Error(`Unsupported byte unit "${unit}" in "${input}".`);
  }

  return Math.round(num * multiplier);
}

/**
 * Formats byte count into readable IEC string ("512.0 MiB", "24.00 GiB").
 */
export function formatBytes(bytes: number | null | undefined): string {
  if (bytes === null || bytes === undefined || !Number.isFinite(bytes)) {
    return "—";
  }
  const abs = Math.abs(bytes);
  const sign = bytes < 0 ? "-" : "";
  if (abs === 0) return "0 B";
  if (abs < KIB) return `${sign}${Math.round(abs)} B`;
  if (abs < MIB) return `${sign}${(abs / KIB).toFixed(1)} KiB`;
  if (abs < GIB) return `${sign}${(abs / MIB).toFixed(1)} MiB`;
  if (abs < TIB) return `${sign}${(abs / GIB).toFixed(2)} GiB`;
  return `${sign}${(abs / TIB).toFixed(2)} TiB`;
}

/**
 * Parses context window specs like "32k", "64K", "256k", "1m", "auto", or exact integer token counts.
 */
export function parseContextTokens(input: string): number | "auto" {
  const trimmed = input.trim();
  if (!trimmed) {
    throw new Error("Context token count cannot be empty.");
  }
  const lower = trimmed.toLowerCase();
  if (lower === "auto" || lower === "default" || lower === "max") {
    return "auto";
  }

  const match = /^([0-9]+(?:\.[0-9]+)?)\s*(k|m)?$/i.exec(trimmed);
  if (!match) {
    throw new Error(
      `Invalid context size "${input}". Expected values like "32k", "64K", "256k", "1m", "65536", or "auto".`,
    );
  }

  const num = Number(match[1]);
  if (!Number.isFinite(num) || num <= 0) {
    throw new Error(`Context size must be positive: "${input}".`);
  }

  const suffix = (match[2] ?? "").toLowerCase();
  let tokens = num;
  if (suffix === "k") {
    tokens = num * 1024;
  } else if (suffix === "m") {
    tokens = num * 1024 * 1024;
  }

  return Math.round(tokens);
}

/**
 * Formats a token window value like 65536 -> "64K", 262144 -> "256K", 1048576 -> "1M".
 */
export function formatContextTokens(tokens: number | null | undefined): string {
  if (tokens === null || tokens === undefined || !Number.isFinite(tokens) || tokens <= 0) {
    return "—";
  }
  if (tokens >= 1024 * 1024 && tokens % (1024 * 1024) === 0) {
    return `${tokens / (1024 * 1024)}M`;
  }
  if (tokens >= 1_000_000 && tokens % 1_000_000 === 0) {
    return `${tokens / 1_000_000}M`;
  }
  if (tokens >= 1024 && tokens % 1024 === 0) {
    return `${tokens / 1024}K`;
  }
  if (tokens >= 1000 && tokens % 1000 === 0) {
    return `${tokens / 1000}K`;
  }
  if (tokens >= 1024 * 1024) {
    return `${(tokens / (1024 * 1024)).toFixed(1)}M`;
  }
  if (tokens >= 1024) {
    return `${Math.round(tokens / 1024)}K`;
  }
  return String(Math.round(tokens));
}

/**
 * Formats active vs max context tokens as "64K of 256K".
 */
export function formatContextUsage(
  activeTokens: number | null | undefined,
  maxTokens?: number | null | undefined,
): string {
  const activeStr = formatContextTokens(activeTokens);
  if (maxTokens && Number.isFinite(maxTokens) && maxTokens > 0) {
    const maxStr = formatContextTokens(maxTokens);
    if (activeStr === "—") return maxStr;
    return `${activeStr} of ${maxStr}`;
  }
  return activeStr;
}

export function formatTokPerSec(tps: number | null | undefined): string {
  if (tps === null || tps === undefined || !Number.isFinite(tps) || tps <= 0) {
    return "—";
  }
  return `${tps >= 100 ? tps.toFixed(0) : tps.toFixed(1)} tok/s`;
}

export function formatBandwidth(bytesPerSec: number | null | undefined): string {
  if (bytesPerSec === null || bytesPerSec === undefined || !Number.isFinite(bytesPerSec) || bytesPerSec <= 0) {
    return "—";
  }
  if (bytesPerSec >= 1e9) {
    return `${(bytesPerSec / 1e9).toFixed(1)} GB/s`;
  }
  if (bytesPerSec >= 1e6) {
    return `${(bytesPerSec / 1e6).toFixed(1)} MB/s`;
  }
  return `${formatBytes(bytesPerSec)}/s`;
}

export function formatParamsMillions(paramsMillions: number | null | undefined): string {
  if (paramsMillions === null || paramsMillions === undefined || !Number.isFinite(paramsMillions) || paramsMillions <= 0) {
    return "—";
  }
  if (paramsMillions >= 1000) {
    const b = paramsMillions / 1000;
    return `${Number.isInteger(b) ? b.toFixed(0) : b.toFixed(1)}B`;
  }
  return `${Math.round(paramsMillions)}M`;
}

export function formatTimestampNs(ns: number | string | bigint | null | undefined): string {
  if (ns === null || ns === undefined || ns === "") return "—";
  try {
    const big = typeof ns === "bigint" ? ns : BigInt(String(ns));
    if (big <= 0n) return "—";
    const ms = Number(big / 1_000_000n);
    const d = new Date(ms);
    if (Number.isNaN(d.getTime())) return String(ns);
    return d.toISOString();
  } catch {
    return String(ns);
  }
}

export function renderMeterBar(
  used: number,
  total: number,
  width = 20,
  color?: Colorizer,
): string {
  const c = color ?? createColorizer(false);
  const safeTotal = total > 0 ? total : 1;
  const ratio = Math.max(0, Math.min(1, used / safeTotal));
  const filled = Math.round(ratio * width);
  const empty = Math.max(0, width - filled);
  const pct = `${(ratio * 100).toFixed(1)}%`;
  const fillStr = ratio > 0.88 ? c.red("█".repeat(filled)) : ratio > 0.7 ? c.yellow("█".repeat(filled)) : c.green("█".repeat(filled));
  const emptyStr = c.gray("░".repeat(empty));
  return `[${fillStr}${emptyStr}] ${pct}`;
}

/**
 * Renders MemoryLedger Committed vs Reclaimable Cache vs Free capacity bar.
 */
export function renderLedgerBar(
  committedBytes: number,
  cacheBytes: number,
  capacityBytes: number,
  width = 24,
  color?: Colorizer,
): string {
  const c = color ?? createColorizer(false);
  const cap = capacityBytes > 0 ? capacityBytes : Math.max(1, committedBytes + cacheBytes);
  const committedRatio = Math.max(0, Math.min(1, committedBytes / cap));
  const cacheRatio = Math.max(0, Math.min(1 - committedRatio, cacheBytes / cap));

  let committedCells = Math.round(committedRatio * width);
  if (committedBytes > 0 && committedCells === 0) committedCells = 1;
  let cacheCells = Math.round(cacheRatio * width);
  if (cacheBytes > 0 && cacheCells === 0 && committedCells < width) cacheCells = 1;
  if (committedCells + cacheCells > width) {
    cacheCells = Math.max(0, width - committedCells);
  }
  const freeCells = Math.max(0, width - committedCells - cacheCells);

  const bar = `[${c.cyan("█".repeat(committedCells))}${c.yellow("▒".repeat(cacheCells))}${c.gray("░".repeat(freeCells))}]`;
  const detail = `${formatBytes(committedBytes)} committed + ${formatBytes(cacheBytes)} cache / ${formatBytes(capacityBytes)}`;
  return `${bar} ${detail}`;
}

/**
 * Renders 3-Tier (VRAM / Host DRAM / NVMe SSD) model residency bar.
 */
export function renderPlacementBar(
  vramBytes: number,
  dramBytes: number,
  nvmeBytes: number,
  width = 24,
  color?: Colorizer,
): string {
  const c = color ?? createColorizer(false);
  const total = Math.max(1, vramBytes + dramBytes + nvmeBytes);
  let vramCells = Math.round((vramBytes / total) * width);
  let dramCells = Math.round((dramBytes / total) * width);
  if (vramCells + dramCells > width) {
    dramCells = Math.max(0, width - vramCells);
  }
  const nvmeCells = Math.max(0, width - vramCells - dramCells);

  const bar = `[${c.green("█".repeat(vramCells))}${c.cyan("▓".repeat(dramCells))}${c.magenta("░".repeat(nvmeCells))}]`;
  const parts: string[] = [];
  if (vramBytes > 0 || (dramBytes === 0 && nvmeBytes === 0)) {
    parts.push(`VRAM ${formatBytes(vramBytes)} (${((vramBytes / total) * 100).toFixed(0)}%)`);
  }
  if (dramBytes > 0) {
    parts.push(`DRAM ${formatBytes(dramBytes)} (${((dramBytes / total) * 100).toFixed(0)}%)`);
  }
  if (nvmeBytes > 0) {
    parts.push(`SSD ${formatBytes(nvmeBytes)} (${((nvmeBytes / total) * 100).toFixed(0)}%)`);
  }
  return `${bar} ${parts.join(" · ")}`;
}

export type TableStyle = "plain" | "box" | "markdown" | "csv" | "tsv" | "json" | "jsonl" | "vertical";

export interface ColumnDef {
  key: string;
  header: string;
  align?: "left" | "right";
}

function padAligned(text: string, width: number, align: "left" | "right" = "left"): string {
  const vis = visibleWidth(text);
  const diff = Math.max(0, width - vis);
  return align === "right" ? `${" ".repeat(diff)}${text}` : `${text}${" ".repeat(diff)}`;
}

function formatCellValue(value: unknown): string {
  if (value === null || value === undefined) return "";
  if (typeof value === "string") return value;
  if (typeof value === "number" || typeof value === "boolean" || typeof value === "bigint") {
    return String(value);
  }
  return JSON.stringify(value);
}

function escapeCsvCell(text: string, delimiter: string): string {
  const plain = stripAnsi(text);
  if (plain.includes(delimiter) || plain.includes('"') || plain.includes("\n") || plain.includes("\r")) {
    return `"${plain.replace(/"/g, '""')}"`;
  }
  return plain;
}

/**
 * Renders tabular rows in plain, box, markdown, csv, tsv, json, jsonl, or vertical style.
 */
export function renderTable(
  columns: ColumnDef[],
  rows: Record<string, unknown>[],
  options: { style?: TableStyle; color?: Colorizer; indent?: string } = {},
): string {
  const style = options.style ?? "plain";
  const c = options.color ?? createColorizer(false);
  const indent = options.indent ?? "";

  if (style === "json") {
    return JSON.stringify(rows, null, 2);
  }
  if (style === "jsonl") {
    return rows.map((r) => JSON.stringify(r)).join("\n");
  }

  const resolvedCols: ColumnDef[] =
    columns.length > 0
      ? columns
      : Array.from(
          rows.reduce((set, row) => {
            for (const k of Object.keys(row)) set.add(k);
            return set;
          }, new Set<string>()),
        ).map((k) => ({ key: k, header: k }));

  if (resolvedCols.length === 0) {
    return `${indent}(0 rows)`;
  }

  const stringRows = rows.map((row) =>
    resolvedCols.map((col) => formatCellValue(row[col.key])),
  );

  if (style === "csv" || style === "tsv") {
    const delim = style === "csv" ? "," : "\t";
    const headerLine = resolvedCols.map((col) => escapeCsvCell(col.header, delim)).join(delim);
    const bodyLines = stringRows.map((cells) =>
      cells.map((cell) => escapeCsvCell(cell, delim)).join(delim),
    );
    return [headerLine, ...bodyLines].join("\n");
  }

  if (style === "vertical") {
    if (rows.length === 0) return `${indent}(0 rows)`;
    const maxHeader = Math.max(...resolvedCols.map((col) => visibleWidth(col.header)));
    const blocks = stringRows.map((cells, idx) => {
      const title = `${indent}-[ RECORD ${idx + 1} ]${"-".repeat(24)}`;
      const lines = resolvedCols.map((col, colIdx) => {
        const label = padAligned(col.header, maxHeader, "left");
        return `${indent}${c.dim(label)} | ${cells[colIdx] ?? ""}`;
      });
      return [c.cyan(title), ...lines].join("\n");
    });
    return blocks.join("\n");
  }

  const widths = resolvedCols.map((col, idx) => {
    const headerW = visibleWidth(col.header);
    const maxCellW = stringRows.reduce(
      (max, cells) => Math.max(max, visibleWidth(cells[idx] ?? "")),
      0,
    );
    return Math.max(headerW, maxCellW);
  });

  if (style === "markdown") {
    const header = `| ${resolvedCols
      .map((col, i) => padAligned(stripAnsi(col.header), widths[i] ?? 0, col.align))
      .join(" | ")} |`;
    const sep = `| ${resolvedCols
      .map((col, i) => {
        const w = Math.max(3, widths[i] ?? 3);
        return col.align === "right" ? `${"-".repeat(w - 1)}:` : "-".repeat(w);
      })
      .join(" | ")} |`;
    const body = stringRows.map(
      (cells) =>
        `| ${resolvedCols
          .map((col, i) => padAligned(stripAnsi(cells[i] ?? ""), widths[i] ?? 0, col.align))
          .join(" | ")} |`,
    );
    return [header, sep, ...body].join("\n");
  }

  if (style === "box") {
    const top = `${indent}╭─${widths.map((w) => "─".repeat(w)).join("─┬─")}─╮`;
    const mid = `${indent}├─${widths.map((w) => "─".repeat(w)).join("─┼─")}─┤`;
    const bot = `${indent}╰─${widths.map((w) => "─".repeat(w)).join("─┴─")}─╯`;
    const head = `${indent}│ ${resolvedCols
      .map((col, i) => c.bold(padAligned(col.header, widths[i] ?? 0, col.align)))
      .join(" │ ")} │`;
    const body = stringRows.map(
      (cells) =>
        `${indent}│ ${resolvedCols
          .map((col, i) => padAligned(cells[i] ?? "", widths[i] ?? 0, col.align))
          .join(" │ ")} │`,
    );
    return [top, head, mid, ...body, bot].join("\n");
  }

  // Default "plain" Magnitude-inspired table
  const head = `${indent}${resolvedCols
    .map((col, i) => c.bold(padAligned(col.header, widths[i] ?? 0, col.align)))
    .join("  ")}`;
  const underline = `${indent}${widths.map((w) => c.dim("─".repeat(w))).join("  ")}`;
  const body = stringRows.map(
    (cells) =>
      `${indent}${resolvedCols
        .map((col, i) => padAligned(cells[i] ?? "", widths[i] ?? 0, col.align))
        .join("  ")}`,
  );
  return [head, underline, ...body].join("\n");
}
