import { describe, expect, it } from "vitest";
import {
  formatBandwidth,
  formatBytes,
  formatContextTokens,
  formatContextUsage,
  formatParamsMillions,
  formatTimestampNs,
  formatTokPerSec,
  parseByteSize,
  parseContextTokens,
  renderLedgerBar,
  renderMeterBar,
  renderPlacementBar,
  renderTable,
} from "../src/lib/format.js";
import { createColorizer, stripAnsi, visibleWidth } from "../src/lib/output.js";

describe("Yggdryl human parsers, formatters, bars & multi-style table renderers", () => {
  it("parses human byte sizes (16G, 24GiB, 512M, 512MiB, decimals, auto)", () => {
    expect(parseByteSize("16G")).toBe(16 * 1024 ** 3);
    expect(parseByteSize("24GiB")).toBe(24 * 1024 ** 3);
    expect(parseByteSize("512M")).toBe(512 * 1024 ** 2);
    expect(parseByteSize("512MiB")).toBe(512 * 1024 ** 2);
    expect(parseByteSize("1.5GiB")).toBe(Math.round(1.5 * 1024 ** 3));
    expect(parseByteSize("1024K")).toBe(1024 * 1024);
    expect(parseByteSize("4096")).toBe(4096);
    expect(parseByteSize("auto")).toBe("auto");
    expect(parseByteSize("RESET")).toBe("auto");
    expect(() => parseByteSize("")).toThrow();
    expect(() => parseByteSize("-8G")).toThrow();
    expect(() => parseByteSize("12PB")).toThrow();
  });

  it("formats byte counts cleanly across B, KiB, MiB, GiB, TiB", () => {
    expect(formatBytes(0)).toBe("0 B");
    expect(formatBytes(512)).toBe("512 B");
    expect(formatBytes(2048)).toBe("2.0 KiB");
    expect(formatBytes(512 * 1024 ** 2)).toBe("512.0 MiB");
    expect(formatBytes(24 * 1024 ** 3)).toBe("24.00 GiB");
    expect(formatBytes(2 * 1024 ** 4)).toBe("2.00 TiB");
    expect(formatBytes(undefined)).toBe("—");
  });

  it("parses and formats context token windows ('64k', '256K', '1m', '64K of 256K')", () => {
    expect(parseContextTokens("32k")).toBe(32 * 1024);
    expect(parseContextTokens("64K")).toBe(64 * 1024);
    expect(parseContextTokens("256k")).toBe(256 * 1024);
    expect(parseContextTokens("1m")).toBe(1024 * 1024);
    expect(parseContextTokens("131072")).toBe(131072);
    expect(parseContextTokens("auto")).toBe("auto");
    expect(() => parseContextTokens("0")).toThrow();

    expect(formatContextTokens(65536)).toBe("64K");
    expect(formatContextTokens(262144)).toBe("256K");
    expect(formatContextTokens(1048576)).toBe("1M");
    expect(formatContextUsage(65536, 262144)).toBe("64K of 256K");
  });

  it("formats throughput, bandwidth, parameter counts, and 64-bit nanosecond timestamps", () => {
    expect(formatTokPerSec(42.34)).toBe("42.3 tok/s");
    expect(formatTokPerSec(128.7)).toBe("129 tok/s");
    expect(formatBandwidth(412_500_000_000)).toBe("412.5 GB/s");
    expect(formatParamsMillions(8000)).toBe("8B");
    expect(formatParamsMillions(70500)).toBe("70.5B");
    expect(formatParamsMillions(135)).toBe("135M");
    expect(formatTimestampNs("1767225600000000000")).toBe("2026-01-01T00:00:00.000Z");
  });

  it("renders 3-tier placement bars and MemoryLedger Committed vs Cache bars", () => {
    const placement = renderPlacementBar(
      12 * 1024 ** 3,
      6 * 1024 ** 3,
      2 * 1024 ** 3,
      20,
    );
    expect(placement).toContain("VRAM 12.00 GiB (60%)");
    expect(placement).toContain("DRAM 6.00 GiB (30%)");
    expect(placement).toContain("SSD 2.00 GiB (10%)");

    const ledger = renderLedgerBar(
      8 * 1024 ** 3,
      4 * 1024 ** 3,
      16 * 1024 ** 3,
      16,
    );
    expect(ledger).toContain("8.00 GiB committed + 4.00 GiB cache / 16.00 GiB");
    expect(ledger).toContain("█");
    expect(ledger).toContain("▒");
    expect(ledger).toContain("░");

    const meter = renderMeterBar(5, 10, 10);
    expect(meter).toBe("[█████░░░░░] 50.0%");
  });

  it("computes ANSI-stripped visibleWidth accurately", () => {
    const c = createColorizer(true);
    const colored = c.boldCyan("Yggdryl");
    expect(colored).toContain("\x1b[");
    expect(stripAnsi(colored)).toBe("Yggdryl");
    expect(visibleWidth(colored)).toBe(7);
  });

  it("renders tables across plain, box, markdown, csv, tsv, json, jsonl, and vertical styles", () => {
    const cols = [
      { key: "id", header: "ID", align: "right" as const },
      { key: "name", header: "MODEL" },
    ];
    const rows = [
      { id: 1, name: "qwen3-8b" },
      { id: 2, name: "llama3,pro" },
    ];

    const box = renderTable(cols, rows, { style: "box" });
    expect(box).toContain("╭─");
    expect(box).toContain("│ ID │ MODEL");
    expect(box).toContain("╰─");

    const md = renderTable(cols, rows, { style: "markdown" });
    expect(md).toContain("| ID | MODEL");
    expect(md).toContain("| --: |");

    const csv = renderTable(cols, rows, { style: "csv" });
    expect(csv).toBe('ID,MODEL\n1,qwen3-8b\n2,"llama3,pro"');

    const tsv = renderTable(cols, rows, { style: "tsv" });
    expect(tsv).toBe("ID\tMODEL\n1\tqwen3-8b\n2\tllama3,pro");

    const json = JSON.parse(renderTable(cols, rows, { style: "json" })) as unknown[];
    expect(json).toHaveLength(2);

    const jsonl = renderTable(cols, rows, { style: "jsonl" }).split("\n");
    expect(jsonl).toHaveLength(2);
    expect(JSON.parse(jsonl[0]!)).toEqual({ id: 1, name: "qwen3-8b" });

    const vertical = renderTable(cols, rows, { style: "vertical" });
    expect(vertical).toContain("-[ RECORD 1 ]");
    expect(vertical).toContain("MODEL | qwen3-8b");

    const plain = renderTable(cols, rows, { style: "plain" });
    expect(plain).toContain("ID  MODEL");
  });
});
