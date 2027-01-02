import { statfsSync } from "node:fs";
import os from "node:os";

export interface WasmHostHardwareConfig {
  os: string;
  arch: string;
  cpu_brand: string;
  physical_cores: number;
  logical_cores: number;
  total_memory_bytes: number;
  available_memory_bytes: number;
  accelerator?: string;
  gpu_vram_bytes?: number | null;
  disk_name?: string;
  disk_mount?: string;
  disk_total_bytes?: number;
  disk_available_bytes?: number;
  disk_bandwidth_bytes_per_sec?: number;
}

function mapPlatformToRustOs(platform: NodeJS.Platform): string {
  switch (platform) {
    case "win32":
      return "windows";
    case "darwin":
      return "macos";
    case "linux":
      return "linux";
    default:
      return platform;
  }
}

function mapNodeArchToRustArch(arch: string): string {
  switch (arch) {
    case "x64":
      return "x86_64";
    case "arm64":
      return "aarch64";
    default:
      return arch;
  }
}

export function collectNodeHostHardware(
  env: NodeJS.ProcessEnv = process.env,
  cwd: string = process.cwd(),
): WasmHostHardwareConfig {
  const cpus = os.cpus();
  const logicalCores = Math.max(1, cpus.length || 4);
  const physicalCores = Math.max(1, Math.floor(logicalCores / 2));
  const cpuBrand = cpus[0]?.model?.trim() || "Host CPU";
  const totalMem = os.totalmem();
  const freeMem = os.freemem();

  const rustOs = mapPlatformToRustOs(os.platform());
  const rustArch = mapNodeArchToRustArch(os.arch());

  let accelerator = "cpu_only";
  let gpuVramBytes: number | null = null;

  const envVramMb = env["YGGDRYL_GPU_VRAM_MB"] ? Number(env["YGGDRYL_GPU_VRAM_MB"]) : NaN;
  const explicitVramBytes =
    Number.isFinite(envVramMb) && envVramMb > 0 ? Math.round(envVramMb * 1024 * 1024) : null;

  if (rustOs === "macos" && rustArch === "aarch64") {
    accelerator = "metal";
    gpuVramBytes = explicitVramBytes ?? Math.round(totalMem * 0.75);
  } else if (env["CUDA_VISIBLE_DEVICES"] && env["CUDA_VISIBLE_DEVICES"] !== "-1") {
    accelerator = "cuda";
    gpuVramBytes = explicitVramBytes;
  } else if (env["ROCR_VISIBLE_DEVICES"] && env["ROCR_VISIBLE_DEVICES"] !== "-1") {
    accelerator = "rocm";
    gpuVramBytes = explicitVramBytes;
  } else if (explicitVramBytes !== null) {
    accelerator = "generic_gpu";
    gpuVramBytes = explicitVramBytes;
  }

  let diskTotal = 512 * 1024 * 1024 * 1024;
  let diskAvail = 256 * 1024 * 1024 * 1024;
  const diskMount = rustOs === "windows" ? cwd.slice(0, 3) || "C:\\" : "/";

  try {
    const st = statfsSync(cwd);
    const bsize = Number(st.bsize || 4096);
    const total = Number(st.blocks) * bsize;
    const avail = Number(st.bavail) * bsize;
    if (Number.isFinite(total) && total > 0) {
      diskTotal = total;
      diskAvail = Number.isFinite(avail) && avail >= 0 ? avail : total;
    }
  } catch {
    // Keep sensible NVMe defaults if statfsSync is unavailable on virtual fs
  }

  return {
    os: rustOs,
    arch: rustArch,
    cpu_brand: cpuBrand,
    physical_cores: physicalCores,
    logical_cores: logicalCores,
    total_memory_bytes: totalMem,
    available_memory_bytes: freeMem,
    accelerator,
    gpu_vram_bytes: gpuVramBytes,
    disk_name: "Primary NVMe SSD",
    disk_mount: diskMount,
    disk_total_bytes: diskTotal,
    disk_available_bytes: diskAvail,
    disk_bandwidth_bytes_per_sec: 3_500_000_000,
  };
}
