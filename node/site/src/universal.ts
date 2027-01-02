/**
 * Pure Universal JavaScript entrypoint for `@yggdryl/site/universal` and `@yggdryl/site/browser`.
 *
 * Contains ZERO `node:*` imports, ZERO `Buffer`, and ZERO `process` references so static
 * browser applications (`https://platob.github.io/yggdryl/`) and Node.js servers can import
 * Markdown compilation, App Workbench SSR/CSR templates, CSS/JS assets, and chapter/MCP metadata directly.
 */

export {
  APP_WORKBENCH_CSS,
  APP_WORKBENCH_JS,
  prerenderAppModelsHtml,
  renderYggdrylAppIndexHtml,
} from "./app-workbench.js";
export {
  SITE_APP_JS,
  SITE_FAVICON_SVG,
  SITE_INDEX_HTML,
  SITE_STYLES_CSS,
} from "./assets.js";
export {
  BUILTIN_MCP_TOOLS,
  DOC_CHAPTERS,
  type ChapterDescriptor,
  type CliCommandSpec,
  type CliOptionSpec,
  type MpcToolSpec,
} from "./catalog-meta.js";
export {
  DOCS_APP_JS,
  DOCS_PLAYGROUND_JS,
  DOCS_STYLES_CSS,
} from "./docs-assets.js";
export {
  compileMarkdownToHtml,
  escapeHtml,
  renderInlineMarkdown,
  slugifyHeading,
  type RenderedMarkdown,
  type TocEntry,
} from "./markdown.js";
