import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { afterEach, describe, expect, it } from "vitest";
import { SUPPORTED_HARNESSES } from "../src/commands/connections.js";
import { resolveHarnessConfigPath } from "../src/commands/connections-runtime.js";
import { createTestHarness } from "./test-helpers.js";

const tempHomes: string[] = [];

afterEach(async () => {
  while (tempHomes.length > 0) {
    const dir = tempHomes.pop()!;
    await rm(dir, { recursive: true, force: true });
  }
});

describe("Yggdryl coding agent harness connections (isolated YGGDRYL_HARNESS_HOME)", () => {
  it("lists all 7 supported harnesses as disconnected in a clean home directory", async () => {
    const home = await mkdtemp(path.join(os.tmpdir(), "yggdryl-harness-home-"));
    tempHomes.push(home);

    const h = createTestHarness({
      env: { YGGDRYL_HARNESS_HOME: home, NO_COLOR: "1" },
    });

    const code = await h.exec("connections", "list", "--json");
    expect(code).toBe(0);
    const parsed = JSON.parse(h.stdout) as {
      homeDir: string;
      connections: Array<{ harness: string; connected: boolean }>;
    };
    expect(parsed.homeDir).toBe(home);
    expect(parsed.connections).toHaveLength(SUPPORTED_HARNESSES.length);
    expect(parsed.connections.every((c) => c.connected === false)).toBe(true);
  });

  it("connects, syncs, and non-destructively removes across claude-code, cursor, opencode, codex, cline, continue, and mcp-json", async () => {
    const home = await mkdtemp(path.join(os.tmpdir(), "yggdryl-harness-all-"));
    tempHomes.push(home);

    // Seed an existing third-party MCP server in claude-code to ensure non-destructive merging
    const claudePath = resolveHarnessConfigPath("claude-code", home);
    await mkdir(path.dirname(claudePath), { recursive: true });
    await writeFile(
      claudePath,
      JSON.stringify({ mcpServers: { github: { url: "https://mcp.github.example" } } }, null, 2),
      "utf8",
    );

    const h = createTestHarness({
      env: { YGGDRYL_HARNESS_HOME: home, NO_COLOR: "1" },
    });

    for (const harness of SUPPORTED_HARNESSES) {
      h.clearOutput();
      const code = await h.exec(
        "connections",
        "connect",
        harness,
        "--set-model",
        "qwen3-coder-30b",
        "--endpoint",
        "http://127.0.0.1:41117",
      );
      expect(code).toBe(0);
      expect(h.stdout).toContain(harness);
    }

    // Verify third-party entry in .claude.json was preserved
    const claudeDoc = JSON.parse(await readFile(claudePath, "utf8")) as {
      mcpServers: Record<string, unknown>;
    };
    expect(claudeDoc.mcpServers["github"]).toBeDefined();
    expect(claudeDoc.mcpServers["yggdryl"]).toBeDefined();

    // Update active model on daemon and run `connections sync`
    h.transport.healthStatus = {
      status: "ok",
      ok: true,
      pid: 99,
      endpoint: "http://127.0.0.1:45555",
      activeModel: "deepseek-r1-32b",
    };

    h.clearOutput();
    expect(await h.exec("connections", "sync", "--json")).toBe(0);
    const syncRes = JSON.parse(h.stdout) as {
      syncedCount: number;
      synced: Array<{ harness: string; model: string; openaiEndpoint: string }>;
    };
    expect(syncRes.syncedCount).toBe(SUPPORTED_HARNESSES.length);
    for (const item of syncRes.synced) {
      expect(item.model).toBe("deepseek-r1-32b");
      expect(item.openaiEndpoint).toBe("http://127.0.0.1:45555/v1");
    }

    // Remove each harness connection and verify third-party config survives
    for (const harness of SUPPORTED_HARNESSES) {
      h.clearOutput();
      expect(await h.exec("connections", "remove", harness)).toBe(0);
    }

    const claudeAfterRemove = JSON.parse(await readFile(claudePath, "utf8")) as {
      mcpServers: Record<string, unknown>;
    };
    expect(claudeAfterRemove.mcpServers["github"]).toBeDefined();
    expect(claudeAfterRemove.mcpServers["yggdryl"]).toBeUndefined();

    h.clearOutput();
    expect(await h.exec("connections", "list", "--json")).toBe(0);
    const finalList = JSON.parse(h.stdout) as {
      connections: Array<{ connected: boolean }>;
    };
    expect(finalList.connections.every((c) => c.connected === false)).toBe(true);
  });

  it("writes authentic OpenCode provider & MCP schema under .config/opencode/opencode.json", async () => {
    const home = await mkdtemp(path.join(os.tmpdir(), "yggdryl-opencode-"));
    tempHomes.push(home);
    const h = createTestHarness({ env: { YGGDRYL_HARNESS_HOME: home, NO_COLOR: "1" } });

    expect(
      await h.exec("connections", "connect", "opencode", "--set-model", "qwen3-32b", "--endpoint", "http://127.0.0.1:41117"),
    ).toBe(0);
    const doc = JSON.parse(await readFile(resolveHarnessConfigPath("opencode", home), "utf8")) as Record<string, any>;
    expect(doc["provider"]["yggdryl"]["options"]["baseURL"]).toBe("http://127.0.0.1:41117/v1");
    expect(doc["mcp"]["yggdryl"]["url"]).toBe("http://127.0.0.1:41117/mcp");
  });

  it("writes authentic Codex model_providers & mcp_servers schema under .codex/config.json", async () => {
    const home = await mkdtemp(path.join(os.tmpdir(), "yggdryl-codex-"));
    tempHomes.push(home);
    const h = createTestHarness({ env: { YGGDRYL_HARNESS_HOME: home, NO_COLOR: "1" } });

    expect(
      await h.exec("connections", "connect", "codex", "--set-model", "qwen3-coder", "--endpoint", "http://127.0.0.1:41117"),
    ).toBe(0);
    const doc = JSON.parse(await readFile(resolveHarnessConfigPath("codex", home), "utf8")) as Record<string, any>;
    expect(doc["model_providers"]["yggdryl"]["base_url"]).toBe("http://127.0.0.1:41117/v1");
    expect(doc["mcp_servers"]["yggdryl"]["url"]).toBe("http://127.0.0.1:41117/mcp");
  });

  it("writes Cursor, Cline, Continue, and portable mcp-json configurations accurately", async () => {
    const home = await mkdtemp(path.join(os.tmpdir(), "yggdryl-multi-client-"));
    tempHomes.push(home);
    const h = createTestHarness({ env: { YGGDRYL_HARNESS_HOME: home, NO_COLOR: "1" } });

    for (const target of ["cursor", "cline", "continue", "mcp-json"] as const) {
      expect(await h.exec("connections", "connect", target, "--set-model", "qwen3-14b")).toBe(0);
    }

    const continueDoc = JSON.parse(await readFile(resolveHarnessConfigPath("continue", home), "utf8")) as Record<string, any>;
    expect(continueDoc["models"]).toHaveLength(1);
    expect(continueDoc["models"][0]["yggdrylManaged"]).toBe(true);
    expect(continueDoc["mcpServers"]["yggdryl"]["url"]).toBe("http://127.0.0.1:41117/mcp");

    const mcpJsonDoc = JSON.parse(await readFile(resolveHarnessConfigPath("mcp-json", home), "utf8")) as Record<string, any>;
    expect(mcpJsonDoc["mcpServers"]["yggdryl"]["stdioFallback"]["command"]).toBe("yggdryl");
  });
});
