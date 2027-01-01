//! Live host hardware profiler (`SystemProbe`) and deterministic `StaticProbe`.

use sysinfo::System;

use crate::hardware::{AcceleratorKind, BaseHardwareProbe, HardwareProfile};

/// Live host hardware profiler inspecting CPU, RAM, OS, arch, and accelerator cues.
#[derive(Debug, Default, Clone)]
pub struct SystemProbe;

impl SystemProbe {
    /// Creates a new `SystemProbe`.
    pub fn new() -> Self {
        Self
    }

    fn detect_accelerator() -> (AcceleratorKind, Option<u64>) {
        if cfg!(target_os = "macos") && cfg!(target_arch = "aarch64") {
            return (AcceleratorKind::Metal, None);
        }
        if std::env::var("CUDA_VISIBLE_DEVICES")
            .ok()
            .filter(|v| !v.is_empty() && v != "-1")
            .is_some()
        {
            return (AcceleratorKind::Cuda, None);
        }
        if std::env::var("ROCR_VISIBLE_DEVICES")
            .ok()
            .filter(|v| !v.is_empty())
            .is_some()
        {
            return (AcceleratorKind::Rocm, None);
        }
        (AcceleratorKind::CpuOnly, None)
    }
}

impl BaseHardwareProbe for SystemProbe {
    fn probe(&self) -> HardwareProfile {
        let mut sys = System::new();
        sys.refresh_memory();
        sys.refresh_cpu_all();

        let logical_cores = sys.cpus().len().max(1);
        let physical_cores = sys
            .physical_core_count()
            .unwrap_or((logical_cores / 2).max(1));
        let cpu_brand = sys
            .cpus()
            .first()
            .map(|c| c.brand().trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Unknown CPU".to_string());

        let total_memory_bytes = sys.total_memory();
        let available_memory_bytes = sys.available_memory().max(sys.free_memory());
        let (accelerator, gpu_vram_bytes) = Self::detect_accelerator();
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
