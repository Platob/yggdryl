/**
 * Browser & Static-Page WebAssembly entrypoint for `@yggdryl/wasm/browser`.
 *
 * Re-exports `./universal-core.js` with zero `node:*` imports, zero `Buffer`,
 * and zero `process` references.
 */

export {
  BrowserWasmExecutionError,
  HARDWARE_SIMULATION_PRESETS,
  PASSTHROUGH_ENV_PREFIXES,
  UniversalWasmExecutionError,
  YggdrylUniversalWasmCore,
  YggdrylUniversalWasmCore as YggdrylBrowserWasm,
  createUniversalWasiPreview1Imports,
  createUniversalWasiPreview1Imports as createBrowserWasiPreview1Imports,
  filterPassthroughEnv,
  instantiateYggdrylUniversalWasmSync,
  loadYggdrylUniversalWasm,
  loadYggdrylUniversalWasm as loadYggdrylBrowserWasm,
  parseVirtualFileTarget,
  unwrapWasmOrGzipBytes,
  type BrowserHostHardwareConfig,
  type BrowserWasiContext,
  type HardwarePresetDescriptor,
  type RawYggdrylWasmExports,
  type UniversalHostHardwareConfig,
  type UniversalWasiContext,
  type VirtualFileMetadata,
} from "./universal-core.js";
