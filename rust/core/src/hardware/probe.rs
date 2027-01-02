//! Live host hardware profiler (`SystemProbe`), injectable host hardware override
//! (`set_injected_host_hardware`), and deterministic `StaticProbe`.

use std::sync::{LazyLock, RwLock};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::OnceLock;
#[cfg(not(target_arch = "wasm32"))]
use sysinfo::System;

use crate::hardware::{AcceleratorKind, BaseHardwareProbe, HardwareProfile};

/// Primary volume tuple `(disk_name, disk_mount, total_bytes, available_bytes, bandwidth_bytes_per_sec)`.
pub type InjectedDiskInfo = (String, String, u64, u64, u64);

type InjectedHostHardware = (HardwareProfile, Option<InjectedDiskInfo>);

static INJECTED_HOST_HARDWARE: LazyLock<RwLock<Option<InjectedHostHardware>>> =
    LazyLock::new(|| RwLock::new(None));

/// Injects an explicit host `HardwareProfile` and optional primary disk geometry override
/// (used by Node.js/WebAssembly host bridges and hermetic hardware topology tests across all targets).
pub fn set_injected_host_hardware(
    profile: HardwareProfile,
    disk: Option<(String, String, u64, u64, u64)>,
) {
    if let Ok(mut guard) = INJECTED_HOST_HARDWARE.write() {
        *guard = Some((profile, disk));
    }
}

/// Clears any injected host hardware override, restoring live OS probing (or WASM fallback defaults).
pub fn clear_injected_host_hardware() {
    if let Ok(mut guard) = INJECTED_HOST_HARDWARE.write() {
        *guard = None;
    }
}

pub(crate) fn injected_host_profile() -> Option<HardwareProfile> {
    INJECTED_HOST_HARDWARE
        .read()
        .ok()
        .and_then(|g| g.as_ref().map(|(p, _)| p.clone()))
}

pub(crate) fn injected_host_disk() -> Option<InjectedDiskInfo> {
    INJECTED_HOST_HARDWARE
        .read()
        .ok()
        .and_then(|g| g.as_ref().and_then(|(_, d)| d.clone()))
}

#[cfg(not(target_arch = "wasm32"))]
static CACHED_CPU_TOPOLOGY: OnceLock<(String, usize, usize)> = OnceLock::new();
#[cfg(not(target_arch = "wasm32"))]
static CACHED_NVIDIA_VRAM_BYTES: OnceLock<Option<u64>> = OnceLock::new();

#[cfg(target_arch = "wasm32")]
fn wasm_default_hardware_profile() -> HardwareProfile {
    const GIB: u64 = 1024 * 1024 * 1024;
    let total_memory_bytes = 16 * GIB;
    let available_memory_bytes = 12 * GIB;
    let physical_cores = 8usize;
    let logical_cores = 8usize;
    let accelerator = AcceleratorKind::CpuOnly;
    let tier = HardwareProfile::classify_tier(
        total_memory_bytes,
        physical_cores,
        accelerator,
        None,
    );
    HardwareProfile {
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        cpu_brand: "WebAssembly Host CPU".to_string(),
        physical_cores,
        logical_cores,
        total_memory_bytes,
        available_memory_bytes,
        accelerator,
        gpu_vram_bytes: None,
        tier,
    }
}

/// Live host hardware profiler inspecting CPU, RAM, OS, arch, and accelerator cues.
#[derive(Debug, Default, Clone)]
pub struct SystemProbe;

impl SystemProbe {
    /// Creates a new `SystemProbe`.
    pub fn new() -> Self {
        Self
    }

    /// Parses `nvidia-smi --query-gpu=memory.total --format=csv,noheader,nounits` MiB output into bytes.
    pub fn parse_nvidia_smi_vram_bytes(stdout: &str) -> Option<u64> {
        let max_mib = stdout
            .lines()
            .filter_map(|line| {
                let first_field = line.split(',').next().unwrap_or(line).trim();
                first_field.parse::<u64>().ok()
            })
            .filter(|&mib| mib > 0)
            .max()?;
        Some(max_mib.saturating_mul(1024 * 1024))
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn probe_nvidia_smi_vram_bytes() -> Option<u64> {
        if cfg!(target_os = "macos") {
            return None;
        }
        *CACHED_NVIDIA_VRAM_BYTES.get_or_init(|| {
            let output = std::process::Command::new("nvidia-smi")
                .args([
                    "--query-gpu=memory.total",
                    "--format=csv,noheader,nounits",
                ])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .output()
                .ok()?;
            if !output.status.success() {
                return None;
            }
            let text = String::from_utf8_lossy(&output.stdout);
            Self::parse_nvidia_smi_vram_bytes(&text)
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn detect_accelerator(total_memory_bytes: u64) -> (AcceleratorKind, Option<u64>) {
        let env_vram_bytes = std::env::var("YGGDRYL_GPU_VRAM_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|&mb| mb > 0)
            .map(|mb| mb.saturating_mul(1024 * 1024));

        if cfg!(target_os = "macos") && cfg!(target_arch = "aarch64") {
            let wired_grant =
                env_vram_bytes.unwrap_or(((total_memory_bytes as f64) * 0.75) as u64);
            return (AcceleratorKind::Metal, Some(wired_grant));
        }

        let cuda_env = std::env::var("CUDA_VISIBLE_DEVICES").ok();
        let cuda_explicitly_disabled = matches!(cuda_env.as_deref(), Some("-1"));

        if let Some(val) = cuda_env.as_deref() {
            if !val.trim().is_empty() && val.trim() != "-1" {
                let vram = env_vram_bytes.or_else(Self::probe_nvidia_smi_vram_bytes);
                return (AcceleratorKind::Cuda, vram);
            }
        }

        if !cuda_explicitly_disabled {
            if let Some(nvidia_vram) = Self::probe_nvidia_smi_vram_bytes() {
                return (
                    AcceleratorKind::Cuda,
                    Some(env_vram_bytes.unwrap_or(nvidia_vram)),
                );
            }
        }

        if std::env::var("ROCR_VISIBLE_DEVICES")
            .ok()
            .filter(|v| !v.trim().is_empty() && v.trim() != "-1")
            .is_some()
        {
            return (AcceleratorKind::Rocm, env_vram_bytes);
        }

        if let Some(vram) = env_vram_bytes {
            return (AcceleratorKind::GenericGpu, Some(vram));
        }

        (AcceleratorKind::CpuOnly, None)
    }

    /// Ultra-fast (< 10 µs) live memory + CPU core probe that avoids expensive OS WMI/PDH CPU counter refreshes.
    pub fn probe_fast() -> HardwareProfile {
        if let Some(injected) = injected_host_profile() {
            return injected;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let mut sys = System::new();
            sys.refresh_memory();

            let logical_cores = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
                .max(1);
            let physical_cores = CACHED_CPU_TOPOLOGY
                .get()
                .map(|(_, phys, _)| *phys)
                .unwrap_or_else(|| (logical_cores / 2).max(1));
            let cpu_brand = CACHED_CPU_TOPOLOGY
                .get()
                .map(|(b, _, _)| b.clone())
                .unwrap_or_else(|| "Host CPU".to_string());

            let total_memory_bytes = sys.total_memory();
            let available_memory_bytes = sys.available_memory().max(sys.free_memory());
            let (accelerator, gpu_vram_bytes) = Self::detect_accelerator(total_memory_bytes);
            let tier = HardwareProfile::classify_tier(
                total_memory_bytes,
                physical_cores,
                accelerator,
                gpu_vram_bytes,
            );

            HardwareProfile {
                os: std::env::consts::OS.to_string(),
                arch: std::env::consts::ARCH.to_string(),
                cpu_brand,
                physical_cores,
                logical_cores,
                total_memory_bytes,
                available_memory_bytes,
                accelerator,
                gpu_vram_bytes,
                tier,
            }
        }
        #[cfg(target_arch = "wasm32")]
        {
            wasm_default_hardware_profile()
        }
    }
}

impl BaseHardwareProbe for SystemProbe {
    fn probe(&self) -> HardwareProfile {
        if let Some(injected) = injected_host_profile() {
            return injected;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let (cpu_brand, physical_cores, logical_cores) = CACHED_CPU_TOPOLOGY
                .get_or_init(|| {
                    let mut sys = System::new();
                    sys.refresh_cpu_all();
                    let logical = sys
                        .cpus()
                        .len()
                        .max(std::thread::available_parallelism().map_or(1, |n| n.get()));
                    let physical = sys
                        .physical_core_count()
                        .unwrap_or((logical / 2).max(1));
                    let brand = sys
                        .cpus()
                        .first()
                        .map(|c| c.brand().trim().to_string())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "Unknown CPU".to_string());
                    (brand, physical, logical)
                })
                .clone();

            let mut sys = System::new();
            sys.refresh_memory();
            let total_memory_bytes = sys.total_memory();
            let available_memory_bytes = sys.available_memory().max(sys.free_memory());
            let (accelerator, gpu_vram_bytes) = Self::detect_accelerator(total_memory_bytes);
            let tier = HardwareProfile::classify_tier(
                total_memory_bytes,
                physical_cores,
                accelerator,
                gpu_vram_bytes,
            );

            HardwareProfile {
                os: std::env::consts::OS.to_string(),
                arch: std::env::consts::ARCH.to_string(),
                cpu_brand,
                physical_cores,
                logical_cores,
                total_memory_bytes,
                available_memory_bytes,
                accelerator,
                gpu_vram_bytes,
                tier,
            }
        }
        #[cfg(target_arch = "wasm32")]
        {
            wasm_default_hardware_profile()
        }
    }
}

/// Deterministic `BaseHardwareProbe` returning a fixed `HardwareProfile`.
#[derive(Debug, Clone)]
pub struct StaticProbe {
    profile: HardwareProfile,
}

impl StaticProbe {
    /// Creates a `StaticProbe` returning `profile`.
    pub fn new(profile: HardwareProfile) -> Self {
        Self { profile }
    }
}

impl BaseHardwareProbe for StaticProbe {
    fn probe(&self) -> HardwareProfile {
        self.profile.clone()
    }
}
