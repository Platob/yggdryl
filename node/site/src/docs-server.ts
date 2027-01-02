import { createReadStream, existsSync, readFileSync, statSync } from "node:fs";
import http from "node:http";
import type { AddressInfo } from "node:net";
import path from "node:path";
import { gzipSync } from "node:zlib";
import { resolveWasmBinaryPath } from "@yggdryl/wasm";
import { resolveRepoRootForDocs } from "./docs-builder.js";

export interface DocsPreviewServerOptions {
  docsDir?: string;
  host?: string;
  port?: number;
}

export interface DocsPreviewServerHandle {
  url: string;
  host: string;
  port: number;
  docsDir: string;
  close(): Promise<void>;
}

const MIME_BY_EXT: Record<string, string> = {
  ".html": "text/html; charset=utf-8",
  ".css": "text/css; charset=utf-8",
  ".js": "text/javascript; charset=utf-8",
  ".mjs": "text/javascript; charset=utf-8",
  ".json": "application/json; charset=utf-8",
  ".svg": "image/svg+xml",
  ".xml": "application/xml; charset=utf-8",
  ".md": "text/markdown; charset=utf-8",
  ".txt": "text/plain; charset=utf-8",
  ".sh": "text/plain; charset=utf-8",
  ".ps1": "text/plain; charset=utf-8",
  ".wasm": "application/wasm",
  ".gz": "application/gzip",
};

export async function startDocsPreviewServer(
  options: DocsPreviewServerOptions = {},
): Promise<DocsPreviewServerHandle> {
  const repoRoot = resolveRepoRootForDocs();
  const docsDir = path.resolve(options.docsDir ?? path.join(repoRoot, "docs"));
  const host = options.host ?? "127.0.0.1";
  const requestedPort = options.port ?? 41119;
  let cachedGzipWasm: Buffer | null = null;

  const server = http.createServer((req, res) => {
    const method = (req.method ?? "GET").toUpperCase();
    const rawUrl = req.url ?? "/";
    const pathname = decodeURIComponent(rawUrl.split("?")[0] || "/");

    res.setHeader("Access-Control-Allow-Origin", "*");
    if (method === "OPTIONS") {
      res.writeHead(204);
      res.end();
      return;
    }

    if (method !== "GET" && method !== "HEAD") {
      res.writeHead(405, { "Content-Type": "application/json; charset=utf-8" });
      res.end(JSON.stringify({ error: "Method Not Allowed" }));
      return;
    }

    if (pathname === "/api/docs-health") {
      const wasmPath = resolveWasmBinaryPath();
      const payload = JSON.stringify({
        status: "ok",
        docsDir,
        indexPresent: existsSync(path.join(docsDir, "index.html")),
        playgroundPresent: existsSync(path.join(docsDir, "playground.html")),
        wasmGzipPresent: existsSync(path.join(docsDir, "assets", "yggdryl_wasm.wasm.gz")),
        wasmAvailable: existsSync(wasmPath),
      });
      res.writeHead(200, { "Content-Type": "application/json; charset=utf-8" });
      if (method === "HEAD") res.end();
      else res.end(payload);
      return;
    }

    // Dynamic fallback stream for /assets/yggdryl_wasm.wasm.gz or /assets/yggdryl_wasm.wasm
    if (pathname === "/assets/yggdryl_wasm.wasm.gz") {
      const stagedGz = path.join(docsDir, "assets", "yggdryl_wasm.wasm.gz");
      if (existsSync(stagedGz)) {
        const st = statSync(stagedGz);
        res.writeHead(200, {
          "Content-Type": "application/gzip",
          "Content-Length": st.size,
          "Cache-Control": "no-cache",
        });
        if (method === "HEAD") {
          res.end();
          return;
        }
        createReadStream(stagedGz).pipe(res);
        return;
      }
      const targetWasm = resolveWasmBinaryPath();
      if (existsSync(targetWasm)) {
        if (!cachedGzipWasm) {
          cachedGzipWasm = gzipSync(readFileSync(targetWasm), { level: 6 });
        }
        res.writeHead(200, {
          "Content-Type": "application/gzip",
          "Content-Length": cachedGzipWasm.byteLength,
          "Cache-Control": "no-cache",
        });
        if (method === "HEAD") res.end();
        else res.end(cachedGzipWasm);
        return;
      }
    }

    if (pathname === "/assets/yggdryl_wasm.wasm") {
      const stagedInDocs = path.join(docsDir, "assets", "yggdryl_wasm.wasm");
      const targetWasm = existsSync(stagedInDocs) ? stagedInDocs : resolveWasmBinaryPath();
      if (existsSync(targetWasm)) {
        const st = statSync(targetWasm);
        res.writeHead(200, {
          "Content-Type": "application/wasm",
          "Content-Length": st.size,
          "Cache-Control": "no-cache",
        });
        if (method === "HEAD") {
          res.end();
          return;
        }
        createReadStream(targetWasm).pipe(res);
        return;
      }
    }

    const relPath = pathname === "/" ? "index.html" : pathname.replace(/^\/+/, "");
    let candidate = path.resolve(docsDir, relPath);

    // Block path traversal outside docsDir
    const relCheck = path.relative(docsDir, candidate);
    if (relCheck.startsWith("..") || path.isAbsolute(relCheck)) {
      res.writeHead(403, { "Content-Type": "text/plain; charset=utf-8" });
      res.end("Forbidden");
      return;
    }

    if (existsSync(candidate) && statSync(candidate).isDirectory()) {
      candidate = path.join(candidate, "index.html");
    } else if (!existsSync(candidate) && !path.extname(candidate) && existsSync(`${candidate}.html`)) {
      candidate = `${candidate}.html`;
    }

    if (!existsSync(candidate) || !statSync(candidate).isFile()) {
      const notFoundPage = path.join(docsDir, "404.html");
      res.writeHead(404, { "Content-Type": "text/html; charset=utf-8" });
      if (method === "HEAD") {
        res.end();
        return;
      }
      if (existsSync(notFoundPage)) {
        createReadStream(notFoundPage).pipe(res);
      } else {
        res.end("<h1>404 Not Found</h1>");
      }
      return;
    }

    const ext = path.extname(candidate).toLowerCase();
    const contentType = MIME_BY_EXT[ext] ?? "application/octet-stream";
    const st = statSync(candidate);
    res.writeHead(200, {
      "Content-Type": contentType,
      "Content-Length": st.size,
      "Cache-Control": "no-cache",
    });
    if (method === "HEAD") {
      res.end();
      return;
    }
    createReadStream(candidate).pipe(res);
  });

  await new Promise<void>((resolve, reject) => {
    server.once("error", reject);
    server.listen(requestedPort, host, () => resolve());
  });

  const addr = server.address() as AddressInfo;
  const boundHost = host === "0.0.0.0" ? "127.0.0.1" : host;
  const url = `http://${boundHost}:${addr.port}`;

  return {
    url,
    host: boundHost,
    port: addr.port,
    docsDir,
    close: () =>
      new Promise<void>((resolve, reject) => {
        server.close((err) => (err ? reject(err) : resolve()));
      }),
  };
}
