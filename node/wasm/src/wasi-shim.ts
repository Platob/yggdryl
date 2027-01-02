/**
 * Universal `wasi_snapshot_preview1` shim re-exporting `universal-core.ts`
 * with zero `node:*` imports, zero `Buffer`, and zero `process` references.
 */

import {
  PASSTHROUGH_ENV_PREFIXES,
  createUniversalWasiPreview1Imports,
  filterPassthroughEnv,
  type UniversalWasiContext,
} from "./universal-core.js";

export { PASSTHROUGH_ENV_PREFIXES, createUniversalWasiPreview1Imports, filterPassthroughEnv };
export type WasiPreview1Context = UniversalWasiContext;

/**
 * Pure-JS `wasi_snapshot_preview1` host table filtering safe `YGGDRYL_*` / `AWS_*` / `HF_*`
 * environment entries when an environment map is supplied.
 */
export function createWasiPreview1Imports(
  getMemory: () => WebAssembly.Memory,
  env: Record<string, string | undefined> = {},
): WasiPreview1Context {
  return createUniversalWasiPreview1Imports(getMemory, filterPassthroughEnv(env));
}
