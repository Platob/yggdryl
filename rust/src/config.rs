//! Top-level Yggdryl configuration aggregating cache, scheduler, HuggingFace (`hf`), and AWS (`aws`).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::aws::AwsConfig;
use crate::cache::EvictionPolicy;
use crate::hf::HfConfig;

/// Live optimization objective guiding how `Engine` dynamically scores and swaps
/// across all available local and cloud backends on every request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum OptimizationGoal {
    /// Dynamically balance latency, cost, and local hardware headroom (default).
    #[default]
    Balanced,
    /// Favor the fastest live backend based on rolling latency and token throughput.
    LowLatency,
    /// Maximize free local compute while still spilling over seamlessly under memory pressure.
    LowCost,
    /// Favor highest-capacity backends (e.g. cloud or workstation GPUs), swapping freely on outage.
    MaxQuality,
}

impl std::fmt::Display for OptimizationGoal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Balanced => write!(f, "balanced"),
            Self::LowLatency => write!(f, "low_latency"),
            Self::LowCost => write!(f, "low_cost"),
            Self::MaxQuality => write!(f, "max_quality"),
        }
    }
}

impl std::str::FromStr for OptimizationGoal {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let normalized = s
            .trim()
            .to_ascii_lowercase()
            .replace(['-', ' '], "_");
        match normalized.as_str() {
            "" | "balanced" | "auto" | "default" => Ok(Self::Balanced),
            "latency" | "fast" | "speed" | "low_latency" => Ok(Self::LowLatency),
            "cost" | "cheap" | "local" | "low_cost" => Ok(Self::LowCost),
            "quality" | "best" | "cloud" | "max_quality" => Ok(Self::MaxQuality),
            other => Err(format!("unknown optimization goal: '{other}'")),
        }
    }
}

/// Configuration for local disk artifact cache and prompt/response cache.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheConfig {
    /// Root directory storing downloaded model artifacts and cache manifest.
    pub root_dir: PathBuf,
    /// Maximum disk budget in bytes before eviction runs (default: 16 GiB).
    pub max_disk_bytes: u64,
    /// Eviction strategy when disk usage exceeds `max_disk_bytes`.
    pub eviction_policy: EvictionPolicy,
    /// Maximum number of cached LLM responses kept in memory.
    pub response_cache_entries: usize,
    /// Response cache TTL in seconds.
    pub response_cache_ttl_secs: u64,
}

impl Default for CacheConfig {
    fn default() -> Self {
        let base = dirs::cache_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("yggdryl");
        Self {
            root_dir: base,
            max_disk_bytes: 16 * 1024 * 1024 * 1024,
            eviction_policy: EvictionPolicy::Lru,
            response_cache_entries: 512,
            response_cache_ttl_secs: 3600,
        }
    }
}

/// Live adaptive hardware scheduling and memory headroom configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SchedulerConfig {
    /// Soft optimization goal guiding dynamic backend scoring.
    pub goal: OptimizationGoal,
    /// Fraction of available RAM reserved as safety headroom (`0.05..0.80`).
    pub ram_safety_headroom: f32,
    /// Fraction of logical CPU threads dedicated to local inference (`0.10..1.0`).
    pub cpu_thread_ratio: f32,
    /// Maximum context window tokens before automatic compaction.
    pub max_context_tokens: usize,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            goal: OptimizationGoal::Balanced,
            ram_safety_headroom: 0.20,
            cpu_thread_ratio: 0.75,
            max_context_tokens: 4096,
        }
    }
}

/// Top-level Yggdryl configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// Default model ID loaded on startup.
    pub default_model: String,
    /// Default system prompt for the agent.
    pub system_prompt: String,
    /// Local artifact & response cache settings.
    pub cache: CacheConfig,
    /// Live adaptive scheduler settings.
    pub scheduler: SchedulerConfig,
    /// HuggingFace Hub source settings.
    pub hf: HfConfig,
    /// AWS cloud storage & inference settings.
    pub aws: AwsConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            default_model: "smollm2-135m-q4".to_string(),
            system_prompt: concat!(
                "You are Yggdryl, an autonomous, resource-aware AI engineering assistant. ",
                "Be concise, accurate, and practical."
            )
            .to_string(),
            cache: CacheConfig::default(),
            scheduler: SchedulerConfig::default(),
            hf: HfConfig::default(),
            aws: AwsConfig::default(),
        }
    }
}
