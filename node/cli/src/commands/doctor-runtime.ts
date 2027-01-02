import type { CliContext } from "../lib/context.js";
import { pickArr, pickBool, pickStr } from "../lib/normalize.js";
import { getWasmRuntimeStatus } from "../server/wasm-interop.js";

export async function runDoctorCommand(
  ctx: CliContext,
  opts: { json?: boolean },
): Promise<void> {
  const wasmStatus = getWasmRuntimeStatus(ctx.env);
  const result = await ctx.transport.call<Record<string, unknown>>(
    "system.doctor",
    {},
    ctx.rpcOptions(),
  );

  const checksRaw = pickArr<Record<string, unknown>>(result, "checks", "items", "diagnostics");
  const hasWasmCheck = checksRaw.some((ch) => pickStr(ch, "name", "check", "id") === "rust_wasm_core");
  const checks = hasWasmCheck
    ? checksRaw
    : [
        {
          name: "rust_wasm_core",
          status: wasmStatus.loaded ? "pass" : "warn",
          detail: wasmStatus.loaded
            ? `@yggdryl/wasm ABI v${wasmStatus.abiVersion ?? 1} active in-process`
            : "@yggdryl/wasm binary not staged",
        },
        ...checksRaw,
      ];

  if (opts.json) {
    ctx.out.json({ ...result, wasmCore: wasmStatus, checks });
    return;
  }

  const { out } = ctx;
  const { c } = out;
  const healthy = pickBool(result, "ok", "healthy") ?? true;

  out.section("Yggdryl System Doctor");
  if (checks.length === 0) {
    out.println(
      healthy
        ? `  ${c.boldGreen("✓")} All Yggdryl runtime checks passed.`
        : `  ${c.red("✗")} Diagnostics reported issues.`,
    );
    return;
  }

  for (const check of checks) {
    const status = (pickStr(check, "status", "level") ?? (pickBool(check, "ok") === false ? "fail" : "pass")).toLowerCase();
    const name = pickStr(check, "name", "check", "id") ?? "check";
    const detail = pickStr(check, "message", "detail", "summary") ?? "";
    const icon =
      status === "pass" || status === "ok"
        ? c.boldGreen("✓ PASS")
        : status === "warn" || status === "warning"
          ? c.yellow("⚠ WARN")
          : c.red("✗ FAIL");
    out.println(`  ${icon}  ${c.bold(name.padEnd(24))} ${detail}`);
  }
}
