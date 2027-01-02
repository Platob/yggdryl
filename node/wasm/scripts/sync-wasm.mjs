#!/usr/bin/env node
import { execFileSync } from "node:child_process";
import { existsSync, mkdirSync, copyFileSync, readFileSync, statSync, writeFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { gunzipSync } from "node:zlib";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const wasmPkgRoot = path.resolve(__dirname, "..");
const repoRoot = path.resolve(wasmPkgRoot, "..", "..");
const rustManifest = path.join(repoRoot, "rust", "Cargo.toml");
const docsGzipWasm = path.join(repoRoot, "docs", "assets", "yggdryl_wasm.wasm.gz");
const targetReleaseWasm = path.join(
  repoRoot,
  "rust",
  "target",
  "wasm32-wasip1",
  "release",
  "yggdryl_wasm.wasm",
);
const targetDebugWasm = path.join(
  repoRoot,
  "rust",
  "target",
  "wasm32-wasip1",
  "debug",
  "yggdryl_wasm.wasm",
);
const stagedWasmDir = path.join(wasmPkgRoot, "wasm");
const stagedWasmFile = path.join(stagedWasmDir, "yggdryl_wasm.wasm");

const forceBuild = process.argv.includes("--build");

mkdirSync(stagedWasmDir, { recursive: true });

if (forceBuild || (!existsSync(stagedWasmFile) && !existsSync(targetReleaseWasm) && !existsSync(targetDebugWasm))) {
  if (existsSync(rustManifest)) {
    try {
      console.log("[yggdryl-wasm] Building optimized Rust WebAssembly artifact (wasm32-wasip1 --release)...");
      execFileSync(
        "cargo",
        [
          "build",
          "--manifest-path",
          rustManifest,
          "-p",
          "yggdryl-wasm",
          "--target",
          "wasm32-wasip1",
          "--release",
        ],
        { stdio: "inherit" },
      );
    } catch (err) {
      if (!forceBuild && existsSync(docsGzipWasm)) {
        console.log("[yggdryl-wasm] Cargo unavailable; unpacking precompiled docs/assets/yggdryl_wasm.wasm.gz...");
        writeFileSync(stagedWasmFile, gunzipSync(readFileSync(docsGzipWasm)));
      } else {
        throw err;
      }
    }
  } else if (existsSync(docsGzipWasm)) {
    writeFileSync(stagedWasmFile, gunzipSync(readFileSync(docsGzipWasm)));
  }
}

const candidate = existsSync(targetReleaseWasm)
  ? targetReleaseWasm
  : existsSync(targetDebugWasm)
    ? targetDebugWasm
    : null;

if (candidate) {
  const needsCopy =
    !existsSync(stagedWasmFile) ||
    statSync(candidate).mtimeMs > statSync(stagedWasmFile).mtimeMs ||
    statSync(candidate).size !== statSync(stagedWasmFile).size;
  if (needsCopy || forceBuild) {
    copyFileSync(candidate, stagedWasmFile);
    const sizeKb = (statSync(stagedWasmFile).size / 1024).toFixed(1);
    console.log(`[yggdryl-wasm] Staged ${stagedWasmFile} (${sizeKb} KiB)`);
  }
} else if (!existsSync(stagedWasmFile)) {
  console.warn(
    `[yggdryl-wasm] Warning: ${stagedWasmFile} not yet built. Run "npm run build:wasm-bin" after compiling rust/wasm.`,
  );
}
