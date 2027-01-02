import type { Command } from "@commander-js/extra-typings";
import type { CliContext } from "../lib/context.js";

export const DOC_TOPICS = [
  "overview",
  "models",
  "placement",
  "engine",
  "agents",
  "fs",
  "table",
  "data",
  "io-modes",
  "sql",
  "duckdb-ext",
  "iceberg",
  "aws",
  "connections",
  "mcp",
] as const;

export type DocTopic = (typeof DOC_TOPICS)[number];

export function registerDocsCommand(program: Command, getCtx: () => CliContext): void {
  program
    .command("docs")
    .summary(
      "Read built-in reference guides or build & preview the GitHub Pages documentation site (`build`, `serve`, `show <topic>`, or `<topic>`)",
    )
    .argument(
      "[topic]",
      `Topic (${DOC_TOPICS.join(", ")}) or action (show, build, serve)`,
    )
    .argument("[subtopic]", "Topic name when `yggdryl docs show <topic>` is used")
    .option("--build", "Compile the full GitHub Pages documentation & WASM playground into ./docs")
    .option("--serve", "Launch a local GitHub Pages preview server over ./docs")
    .option("--out <dir>", "Output/root directory for GitHub Pages documentation (default: ./docs)")
    .option("--content <dir>", "Source Markdown content directory (default: ./docs/content)")
    .option("--stage-wasm", "Also copy uncompressed yggdryl_wasm.wasm alongside yggdryl_wasm.wasm.gz")
    .option("--base-url <url>", "Canonical GitHub Pages base URL for sitemap.xml")
    .option("--host <host>", "Bind host for `docs serve`", "127.0.0.1")
    .option("-p, --port <port>", "Bind port for `docs serve` (0 for automatic ephemeral port)", "41119")
    .option("--open", "Open the local GitHub Pages preview URL in your default browser")
    .option("--smoke-exit", "Verify local GitHub Pages server routes and exit cleanly (for CI/testing)")
    .option("--json", "Output machine-readable JSON")
    .action(async (topic, subtopic, opts) => {
      const { runDocsCommand } = await import("./docs-runtime.js");
      const effectiveTopic =
        topic?.trim().toLowerCase() === "show" ? subtopic : topic;
      await runDocsCommand(getCtx(), effectiveTopic, {
        build: opts.build,
        serve: opts.serve,
        out: opts.out,
        content: opts.content,
        stageWasm: opts.stageWasm,
        baseUrl: opts.baseUrl,
        host: opts.host,
        port: Number(opts.port),
        open: opts.open,
        smokeExit: opts.smokeExit,
        json: opts.json,
      });
    });
}
