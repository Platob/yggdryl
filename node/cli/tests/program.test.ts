import { describe, expect, it } from "vitest";
import { createProgram } from "../src/program.js";
import { YGGDRYL_VERSION } from "../src/lib/version.js";
import { createTestHarness } from "./test-helpers.js";

describe("Yggdryl CLI program structure & root flags", () => {
  it("registers all required top-level command groups with zero side magnitude branding", () => {
    const h = createTestHarness();
    const program = createProgram(h.ctx);
    const names = program.commands.map((c) => c.name());

    const expected = [
      "status",
      "serve",
      "site",
      "hardware",
      "devices",
      "memory",
      "doctor",
      "models",
      "pull",
      "engine",
      "finetune",
      "benchmark",
      "ask",
      "chat",
      "tui",
      "agents",
      "fs",
      "table",
      "data",
      "sql",
      "iceberg",
      "uri",
      "ai-memory",
      "dram",
      "connections",
      "hf",
      "aws",
      "mcp",
      "config",
      "docs",
      "completion",
    ];

    for (const cmd of expected) {
      expect(names).toContain(cmd);
    }
    expect(names).not.toContain("magnitude");
  });

  it("prints CLI version with -v and --version", async () => {
    const h = createTestHarness();
    const code = await h.exec("--version");
    expect(code).toBe(0);
    expect(h.stdout.trim()).toBe(YGGDRYL_VERSION);

    h.clearOutput();
    const shortCode = await h.exec("-v");
    expect(shortCode).toBe(0);
    expect(h.stdout.trim()).toBe(YGGDRYL_VERSION);
  });

  it("renders grouped 5-section root --help with zero magnitude branding", async () => {
    const h = createTestHarness();
    const code = await h.exec("--help");
    expect(code).toBe(0);
    expect(h.stdout).toContain("Service, Web Site, Status, Hardware & Memory Ledger:");
    expect(h.stdout).toContain("Managed Models & 3-Tier Engine:");
    expect(h.stdout).toContain("Managed UUIDv7 Agents, @A2A Hierarchy & Streaming Chat:");
    expect(h.stdout).toContain("Universal Data I/O, DuckDB 2.0 SQL, Apache Iceberg v3 & URI:");
    expect(h.stdout).toContain("AI Memory, DRAM Pool, Connections, Cloud & Ecosystem:");
    expect(h.stdout.toLowerCase()).not.toContain("magnitude");
  });

  it("prints grouped help cleanly when invoked with no arguments in non-TTY mode", async () => {
    const h = createTestHarness({ isTTY: false });
    const code = await h.exec();
    expect(code).toBe(0);
    expect(h.stdout).toContain("Usage: yggdryl [options] [command]");
    expect(h.stdout).toContain("Managed Models & 3-Tier Engine:");
  });

  it("renders detailed subcommand --help for models, fs, table, data, aws, iceberg, and agents", async () => {
    for (const [group, expectedSub] of [
      ["models", "recommend"],
      ["fs", "hash"],
      ["table", "compact"],
      ["data", "convert"],
      ["aws", "bedrock"],
      ["iceberg", "delete-where"],
      ["agents", "delegate"],
    ] as const) {
      const h = createTestHarness();
      const code = await h.exec(group, "--help");
      expect(code).toBe(0);
      expect(h.stdout).toContain(expectedSub);
    }
  });

  it("supports positional global options (--no-color before subcommand)", async () => {
    const h = createTestHarness({ noColor: false, env: {} });
    const code = await h.exec("--no-color", "status");
    expect(code).toBe(0);
    expect(h.ctx.noColor).toBe(true);
    // Ensure no ANSI escape codes were emitted
    expect(h.stdout).not.toContain("\x1b[");
  });

  it("returns non-zero exit code on unknown command", async () => {
    const h = createTestHarness();
    const code = await h.exec("nonexistent-subcommand");
    expect(code).not.toBe(0);
    expect(h.stderr).toContain("unknown command");
  });
});
