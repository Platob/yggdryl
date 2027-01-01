//! Host hardware abstraction (`BaseHardwareProbe`), telemetry types, live probe, and dynamic `Scheduler`.

pub mod probe;
pub mod scheduler;

use serde::{Deserialize, Serialize};

use crate::engine::{EngineKind, EngineStatus, ExecutionTarget};

pub use probe::{StaticProbe, SystemProbe};
pub use scheduler::Scheduler;

/// Detected hardware acceleration capability.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcceleratorKind {
    /// CPU-only execution.
    CpuOnly,
    /// NVIDIA CUDA GPU.
    Cuda,
    /// Apple Metal GPU.
    Metal,
    /// AMD ROCm / Radeon GPU.
    Rocm,
    /// Generic GPU accelerator.
    GenericGpu,
}

impl std::fmt::Display for AcceleratorKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CpuOnly => write!(f, "CPU"),
            Self::Cuda => write!(f, "CUDA"),
            Self::Metal => write!(f, "Metal"),
            Self::Rocm => write!(f, "ROCm"),
            Self::GenericGpu => write!(f, "GPU"),
        }
    }
}

/// High-level machine capability tier inferred from CPU, RAM, and GPU telemetry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComputeTier {
    /// Constrained device (< 6 GiB RAM or <= 2 physical cores).
    Edge,
    /// Standard laptop / desktop (6..20 GiB RAM).
    Laptop,
    /// High-RAM workstation or GPU-accelerated machine (20..64 GiB RAM or dedicated GPU).
    Workstation,
    /// Heavy multi-core / high-memory server (>= 64 GiB RAM).
    Server,
}

impl std::fmt::Display for ComputeTier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Edge => write!(f, "Edge"),
            Self::Laptop => write!(f, "Laptop"),
            Self::Workstation => write!(f, "Workstation"),
            Self::Server => write!(f, "Server"),
        }
    }
}

/// Snapshot of host machine hardware specifications.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HardwareProfile {
    /// Operating system name (e.g. `"windows"`, `"linux"`, `"macos"`).
    pub os: String,
    /// CPU architecture (e.g. `"x86_64"`, `"aarch64"`).
    pub arch: String,
    /// CPU brand string.
    pub cpu_brand: String,
    /// Physical CPU core count.
    pub physical_cores: usize,
    /// Logical CPU thread count.
    pub logical_cores: usize,
    /// Total system RAM in bytes.
    pub total_memory_bytes: u64,
    /// Currently available RAM in bytes.
    pub available_memory_bytes: u64,
    /// Best detected accelerator kind.
    pub accelerator: AcceleratorKind,
    /// Optional detected GPU VRAM in bytes.
    pub gpu_vram_bytes: Option<u64>,
    /// Classified compute tier.
    pub tier: ComputeTier,
}

impl HardwareProfile {
    /// Computes the `ComputeTier` from memory, cores, and accelerator availability.
    pub fn classify_tier(
        total_memory_bytes: u64,
        physical_cores: usize,
        accelerator: AcceleratorKind,
        gpu_vram_bytes: Option<u64>,
    ) -> ComputeTier {
        const GIB: u64 = 1024 * 1024 * 1024;
        if total_memory_bytes >= 64 * GIB || gpu_vram_bytes.unwrap_or(0) >= 24 * GIB {
            ComputeTier::Server
        } else if total_memory_bytes >= 20 * GIB
            || matches!(accelerator, AcceleratorKind::Cuda | AcceleratorKind::Metal)
                && gpu_vram_bytes.unwrap_or(0) >= 8 * GIB
        {
            ComputeTier::Workstation
        } else if total_memory_bytes >= 6 * GIB && physical_cores >= 4 {
            ComputeTier::Laptop
        } else {
            ComputeTier::Edge
        }
    }
}

/// Resource limits recommended for a specific local run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceBudget {
    /// Maximum RAM budget allocatable to model loading + KV cache.
    pub max_memory_bytes: u64,
    /// Optimal CPU thread count for local tensor operations.
    pub recommended_threads: usize,
    /// Recommended context window size for the host hardware.
    pub recommended_context_tokens: usize,
}

/// Live state snapshot of one registered backend fed into the dynamic `Scheduler`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackendSnapshot {
    /// Registered backend name (e.g. `"local"`, `"aws"`).
    pub name: String,
    /// Backend category.
    pub kind: EngineKind,
    /// Current operational status.
    pub status: EngineStatus,
    /// Model IDs currently loaded/warm on this backend.
    pub warm_models: Vec<String>,
    /// Exponential moving average latency in milliseconds (None until observed).
    pub ema_latency_ms: Option<f64>,
    /// Exponential moving average throughput in tokens/sec (None until observed).
    pub ema_tokens_per_sec: Option<f64>,
    /// Consecutive error streak.
    pub consecutive_failures: u32,
    /// Whether this backend is currently cooling down after recent failures.
    pub in_cooldown: bool,
    /// Total completed requests on this backend.
    pub total_requests: u64,
}

/// Ranked execution candidate produced dynamically on each request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Placement {
    /// Name of the chosen backend inside `Engine`.
    pub backend_name: String,
    /// Kind of backend (`Local`, `Aws`, `Mock`).
    pub backend_kind: EngineKind,
    /// Selected execution target (Local CPU/GPU or AWS Bedrock/SageMaker).
    pub target: ExecutionTarget,
    /// Effective model ID (may dynamically map to a cloud fallback when offloading).
    pub effective_model_id: String,
    /// Dynamic suitability score (higher is better).
    pub score: f64,
    /// Resource budget for local execution.
    pub budget: ResourceBudget,
    /// Human-readable explanation of the live scoring decision.
    pub rationale: String,
}

/// Core abstract `BaseHardwareProbe` trait for host inspection and testing.
pub trait BaseHardwareProbe: Send + Sync {
    /// Captures a fresh `HardwareProfile` snapshot.
    fn probe(&self) -> HardwareProfile;
}
