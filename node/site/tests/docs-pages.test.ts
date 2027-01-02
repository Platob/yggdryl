import { execFileSync } from "node:child_process";
import { existsSync, readdirSync, readFileSync } from "node:fs";
import { mkdtemp, rm } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { afterAll, beforeAll, describe, expect, it } from "vitest";
import {
  DOC_CHAPTERS,
  buildGithubPagesDocs,
  compileMarkdownToHtml,
  startDocsPreviewServer,
} from "../src/index.js";

describe("GitHub Pages Documentation Compiler & Local Preview Server (@yggdryl/site)", () => {
  let tmpOutDir = "";

  beforeAll(async () => {
    tmpOutDir = await mkdtemp(path.join(os.tmpdir(), "yggdryl-gh-pages-"));
  });

  afterAll(async () => {
    if (tmpOutDir) {
      await rm(tmpOutDir, { recursive: true, force: true });
    }
  });

  it("compiles GFM Markdown alerts, pipe tables, Mermaid flow diagrams, duplicate headings, and .md links", () => {
    const sample = `# Sample Guide

> [!TIP]
> Fast zero-copy execution via \`@yggdryl/wasm\`.

## Section

See [Architecture](./02-architecture.md#traits) for details.

## Section

| Mode | Flag |
| :--- | :---: |
| MergeBy | \`--by a\\|b\` |

\`\`\`mermaid
flowchart LR
  CLI["yggdryl CLI"] -->|"Zero-Daemon"| WASM["@yggdryl/wasm"]
\`\`\`
`;

    const res = compileMarkdownToHtml(sample, {
      linkMapper: (href) => href.replace("./02-architecture.md", "./architecture.html"),
    });
    expect(res.title).toBe("Sample Guide");
    expect(res.toc).toHaveLength(2);
    expect(res.toc[0]?.id).toBe("section");
    expect(res.toc[1]?.id).toBe("section-1");
    expect(res.html).toContain("doc-alert-tip");
    expect(res.html).toContain("./architecture.html#traits");
    expect(res.html).toContain("diag-flow-row");
    expect(res.html).toContain("--by a|b");

    // Verify @yggdryl/site/universal modules have zero node:* imports
    for (const rel of [
      "../src/universal.ts",
      "../src/catalog-meta.ts",
      "../src/markdown.ts",
      "../src/app-workbench.ts",
      "../src/docs-assets.ts",
      "../src/assets.ts",
    ]) {
      const full = path.resolve(path.dirname(new URL(import.meta.url).pathname.replace(/^\/([A-Za-z]:)/, "$1")), rel);
      const src = readFileSync(full, "utf8");
      expect(src).not.toMatch(/from\s+["']node:/);
    }
  });

  it("builds complete GitHub Pages portal with live @yggdryl/wasm snapshots, syntax-verified JS modules, relative links, and preview HTTP routes", async () => {
    const built = await buildGithubPagesDocs({
      outDir: tmpOutDir,
      stageWasm: false,
      siteBaseUrl: "https://platob.github.io/yggdryl",
      version: "0.1.0",
      cliCommands: [
        {
          name: "status",
          aliases: [],
          summary: "Show unified Yggdryl status",
          usage: "[options]",
          options: [{ flags: "--json", description: "Emit JSON" }],
          subcommands: [],
        },
        {
          name: "data",
          aliases: [],
          summary: "Universal 9-format Data I/O",
          usage: "<subcommand>",
          options: [],
          subcommands: [
            {
              name: "write",
              aliases: [],
              summary: "Write rows with 6 generic WriteModes",
              usage: "<uri>",
              options: [],
              subcommands: [],
            },
          ],
        },
      ],
    });

    expect(built.liveWasmVerified).toBe(true);
    expect(built.wasmStaged).toBe(false);
    expect(existsSync(path.join(tmpOutDir, ".nojekyll"))).toBe(true);
    expect(existsSync(path.join(tmpOutDir, "sitemap.xml"))).toBe(true);
    expect(existsSync(path.join(tmpOutDir, "assets", "wasm-browser.js"))).toBe(true);
    expect(existsSync(path.join(tmpOutDir, "assets", "live-catalog.json"))).toBe(true);

    // Syntax-verify every emitted JS bundle in `assets/*.js` via `node --check`
    const emittedJsFiles = readdirSync(path.join(tmpOutDir, "assets")).filter((f) =>
      f.endsWith(".js"),
    );
    expect(emittedJsFiles.length).toBeGreaterThanOrEqual(4);
    for (const jsFile of emittedJsFiles) {
      const fullJsPath = path.join(tmpOutDir, "assets", jsFile);
      execFileSync(process.execPath, ["--check", fullJsPath], { stdio: "pipe" });
    }

    // Verify every HTML page exists and all local `./*.html` and `./assets/*` links resolve cleanly
    const expectedPages = [
      "index.html",
      "playground.html",
      "404.html",
      ...DOC_CHAPTERS.map((c) => c.htmlFile),
    ];
    for (const page of expectedPages) {
      const fullPath = path.join(tmpOutDir, page);
      expect(existsSync(fullPath)).toBe(true);
      const html = readFileSync(fullPath, "utf8");

      const hrefMatches = html.matchAll(/(?:href|src)="(\.\/[^"#?]+)"/g);
      for (const m of hrefMatches) {
        const relTarget = m[1]!.slice(2);
        expect(
          existsSync(path.join(tmpOutDir, relTarget)),
          `Broken relative link "${m[1]}" in ${page}`,
        ).toBe(true);
      }
    }

    // Verify live WASM traces & CLI reference were injected into chapters
    const hwHtml = readFileSync(path.join(tmpOutDir, "hardware-and-placement.html"), "utf8");
    expect(hwHtml).toContain("Live Verified 3-Tier Placement Matrix");
    const dataHtml = readFileSync(path.join(tmpOutDir, "universal-data-io.html"), "utf8");
    expect(dataHtml).toContain("Live Verified Multi-Mode Parquet Execution Trace");
    const cliHtml = readFileSync(path.join(tmpOutDir, "cli-reference.html"), "utf8");
    expect(cliHtml).toContain("cmd-yggdryl-data");

    // Start preview server and verify HTTP routes, dynamic WASM streaming, traversal block & 404
    const srv = await startDocsPreviewServer({
      docsDir: tmpOutDir,
      host: "127.0.0.1",
      port: 0,
    });
    try {
      const health = await fetch(`${srv.url}/api/docs-health`);
      expect(health.status).toBe(200);
      const healthJson = (await health.json()) as { status: string; wasmAvailable: boolean };
      expect(healthJson.status).toBe("ok");
      expect(healthJson.wasmAvailable).toBe(true);

      const homeResp = await fetch(`${srv.url}/`);
      expect(homeResp.status).toBe(200);
      const homeHtml = await homeResp.text();
      expect(homeHtml).toContain("Yggdryl Picks");
      expect(homeHtml).toContain("Popular on Hugging Face");
      expect(homeHtml).toContain("16-inch MacBook Pro");
      expect(homeHtml).toContain('class="pick-card"');
      expect(homeHtml).toContain('class="hf-row-card"');
      expect(homeHtml).toContain('id="quick-install-code"');
      expect(homeHtml).toContain("window.__YGGDRYL_INITIAL_CATALOG__");

      const docsHomeResp = await fetch(`${srv.url}/docs-home.html`);
      expect(docsHomeResp.status).toBe(200);
      expect(await docsHomeResp.text()).toContain("Yggdryl Documentation");

      // Extensionless chapter route
      const extlessResp = await fetch(`${srv.url}/getting-started`);
      expect(extlessResp.status).toBe(200);

      // Verify bundled 3.8 MiB yggdryl_wasm.wasm.gz streams over HTTP and unpacks + executes live via @yggdryl/wasm/browser!
      expect(existsSync(path.join(tmpOutDir, "assets", "yggdryl_wasm.wasm.gz"))).toBe(true);
      const { loadYggdrylBrowserWasm } = await import("@yggdryl/wasm/browser");
      const liveBrowserWasm = await loadYggdrylBrowserWasm(
        `${srv.url}/assets/yggdryl_wasm.wasm.gz`,
      );
      expect(liveBrowserWasm.abiVersion()).toBe(1);
      const liveArn = liveBrowserWasm.inspectUri("arn:aws:s3:::yggdryl-lake/events.parquet");
      expect(liveArn["is_arn"]).toBe(true);

      // Dynamic uncompressed WASM fallback stream also works
      const wasmHead = await fetch(`${srv.url}/assets/yggdryl_wasm.wasm`, { method: "HEAD" });
      expect(wasmHead.status).toBe(200);
      expect(wasmHead.headers.get("content-type")).toBe("application/wasm");
      expect(Number(wasmHead.headers.get("content-length") || 0)).toBeGreaterThan(1_000_000);

      // OPTIONS preflight & 405 on POST
      const optResp = await fetch(`${srv.url}/index.html`, { method: "OPTIONS" });
      expect(optResp.status).toBe(204);
      const postResp = await fetch(`${srv.url}/index.html`, { method: "POST" });
      expect(postResp.status).toBe(405);

      // Missing route returns 404 with custom 404.html body
      const missingResp = await fetch(`${srv.url}/does-not-exist-at-all.html`);
      expect(missingResp.status).toBe(404);
      expect(await missingResp.text()).toContain("404");
    } finally {
      await srv.close();
    }
  });
});
