import { existsSync, readFileSync } from "node:fs";
import { mkdtemp, rm } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { afterAll, beforeAll, describe, expect, it } from "vitest";
import { createTestHarness } from "./test-helpers.js";

describe("yggdryl docs CLI (Built-in Topics + GitHub Pages Build & Serve)", () => {
  let tmpDocsOut = "";

  beforeAll(async () => {
    tmpDocsOut = await mkdtemp(path.join(os.tmpdir(), "yggdryl-cli-docs-"));
  });

  afterAll(async () => {
    if (tmpDocsOut) {
      await rm(tmpDocsOut, { recursive: true, force: true });
    }
  });

  it("lists built-in documentation topics and renders individual topic guides", async () => {
    const h = createTestHarness();
    const listCode = await h.exec("docs");
    expect(listCode).toBe(0);
    expect(h.stdout).toContain("Yggdryl Built-In Documentation Topics");
    expect(h.stdout).toContain("iceberg");

    h.clearOutput();
    const topicCode = await h.exec("docs", "iceberg");
    expect(topicCode).toBe(0);
    expect(h.stdout).toContain("Apache Iceberg v3");
  });

  it("builds the full GitHub Pages portal with all 29 introspected CLI commands and smoke-tests docs serve", async () => {
    const h = createTestHarness();
    const buildCode = await h.exec(
      "docs",
      "build",
      "--out",
      tmpDocsOut,
      "--base-url",
      "https://platob.github.io/yggdryl",
      "--json",
    );
    expect(buildCode).toBe(0);
    const buildReport = JSON.parse(h.stdout) as {
      htmlPages: string[];
      cliCommandCount: number;
      liveWasmVerified: boolean;
    };
    expect(buildReport.liveWasmVerified).toBe(true);
    expect(buildReport.cliCommandCount).toBeGreaterThanOrEqual(29);
    expect(buildReport.htmlPages).toContain("index.html");
    expect(buildReport.htmlPages).toContain("playground.html");
    expect(buildReport.htmlPages).toContain("cli-reference.html");

    const cliHtml = readFileSync(path.join(tmpDocsOut, "cli-reference.html"), "utf8");
    expect(cliHtml).toContain("yggdryl models");
    expect(cliHtml).toContain("yggdryl data");
    expect(cliHtml).toContain("yggdryl iceberg");
    expect(cliHtml).toContain("yggdryl agents");
    expect(cliHtml).toContain("yggdryl site");
    expect(existsSync(path.join(tmpDocsOut, "assets", "wasm-browser.js"))).toBe(true);

    h.clearOutput();
    const serveCode = await h.exec(
      "docs",
      "serve",
      "--out",
      tmpDocsOut,
      "--port",
      "0",
      "--smoke-exit",
      "--json",
    );
    expect(serveCode).toBe(0);
    const serveReport = JSON.parse(h.stdout) as { ok: boolean; wasmServed: boolean };
    expect(serveReport.ok).toBe(true);
    expect(serveReport.wasmServed).toBe(true);
  });
});
