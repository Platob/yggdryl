#!/usr/bin/env node
import { mkdirSync, writeFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const distDir = path.resolve(__dirname, "..", "dist");
const publicDir = path.join(distDir, "public");

const { SITE_FAVICON_SVG, SITE_INDEX_HTML, SITE_STYLES_CSS, SITE_APP_JS } = await import(
  pathToModuleUrl(path.join(distDir, "assets.js"))
);

function pathToModuleUrl(p) {
  const normalized = p.replace(/\\/g, "/");
  return normalized.startsWith("/") ? `file://${normalized}` : `file:///${normalized}`;
}

mkdirSync(publicDir, { recursive: true });
writeFileSync(path.join(publicDir, "index.html"), SITE_INDEX_HTML, "utf8");
writeFileSync(path.join(publicDir, "styles.css"), SITE_STYLES_CSS, "utf8");
writeFileSync(path.join(publicDir, "app.js"), SITE_APP_JS, "utf8");
writeFileSync(path.join(publicDir, "favicon.svg"), SITE_FAVICON_SVG, "utf8");
