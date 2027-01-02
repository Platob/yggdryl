//! Full unified Yggdryl core configuration aggregating cache, scheduler, generation,
//! model refinement/shrinking, tiered DRAM, Arrow AI memory, HuggingFace (`hf`), and AWS (`aws`),
//! with persistent `URL` load/save and dot-key runtime editing.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::agent::{QuantBits, RefinementConfig, RefinementPreset, YggdrylProjectProfile};
use crate::aws::AwsConfig;
use crate::cache::EvictionPolicy;
use crate::error::{Error, Result};
use crate::hf::HfConfig;
use crate::llm::GenerationConfig;
use crate::memory::{ArrowMemoryConfig, DramConfig, yggdryl_home_cache_root};
use crate::uri::{BaseURI, Lrl, URL};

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

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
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
#[serde(default)]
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
        let base = crate::error::platform_cache_dir()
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
#[serde(default)]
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

fn default_true() -> bool {
    true
}

/// Top-level unified Yggdryl configuration governing all core subsystems.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Default model ID loaded on startup (`"auto"` prefers `yggdryl-local-q4` if built, else `smollm2-135m-q4`).
    pub default_model: String,
    /// When `true` and a pre-integrated `yggdryl-local-q4` model exists locally, automatically prefer it on startup.
    #[serde(default = "default_true")]
    pub auto_activate_project_model: bool,
    /// Default system prompt for the agent (pre-integrated with Yggdryl project awareness).
    pub system_prompt: String,
    /// Default sampling & generation parameters (`temperature`, `max_tokens`, `top_p`, `repeat_penalty`).
    pub generation: GenerationConfig,
    /// Model self-improvement, GGUF rewrite/shrinking, and project fine-tuning configuration.
    pub refinement: RefinementConfig,
    /// Local artifact & response cache settings.
    pub cache: CacheConfig,
    /// Live adaptive scheduler settings.
    pub scheduler: SchedulerConfig,
    /// Tiered auto-spilling GPU/RAM/Disk DRAM pool settings.
    pub dram: DramConfig,
    /// Apache Arrow IPC categorized AI memory settings.
    pub memory: ArrowMemoryConfig,
    /// HuggingFace Hub source settings.
    pub hf: HfConfig,
    /// AWS cloud storage & inference settings.
    pub aws: AwsConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            default_model: "auto".to_string(),
            auto_activate_project_model: true,
            system_prompt: YggdrylProjectProfile::system_prompt().to_string(),
            generation: GenerationConfig::default(),
            refinement: RefinementConfig::default(),
            cache: CacheConfig::default(),
            scheduler: SchedulerConfig::default(),
            dram: DramConfig::default(),
            memory: ArrowMemoryConfig::default(),
            hf: HfConfig::default(),
            aws: AwsConfig::default(),
        }
    }
}

/// Complete list of dot-keys supported by `Config::set_field` (used by CLI Tab completion & `/config`).
pub const CONFIG_KEYS: &[&str] = &[
    "default_model",
    "auto_activate_project_model",
    "scheduler.goal",
    "scheduler.ram_safety_headroom",
    "scheduler.cpu_thread_ratio",
    "scheduler.max_context_tokens",
    "generation.temperature",
    "generation.max_tokens",
    "generation.top_p",
    "generation.repeat_penalty",
    "refinement.preset",
    "refinement.quant_bits",
    "refinement.prune_threshold",
    "refinement.outlier_sigma_clip",
    "refinement.residual_gain",
    "refinement.domain_calibration_gain",
    "refinement.preserve_sensitive_layers",
    "refinement.embed_project_knowledge",
    "refinement.write_runnable_gguf",
    "cache.max_disk_bytes",
    "dram.disk_cap_bytes",
    "dram.ram_soft_ratio",
    "memory.max_records",
    "memory.chunk_size_rows",
    "memory.hourly_partitioned",
];

impl Config {
    /// Default persistent configuration file `URL` (`$HOME/.cache/yggdryl/config.json`).
    pub fn default_url() -> URL {
        let path = yggdryl_home_cache_root().join("config.json");
        URL::Lrl(Lrl::from_path(&path))
    }

    /// Loads `Config` synchronously from any local disk file path (`default_url()`), applying
    /// environment overrides (`YGGDRYL_MODEL`, `YGGDRYL_GOAL`, `YGGDRYL_CACHE_DIR`) and sanitizing.
    pub fn load_or_default() -> Self {
        let mut cfg = Self::default_url()
            .as_lrl()
            .and_then(|lrl| lrl.to_path().ok())
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|raw| serde_json::from_str::<Self>(&raw).ok())
            .unwrap_or_default();

        if let Ok(model) = std::env::var("YGGDRYL_MODEL") {
            let trimmed = model.trim();
            if !trimmed.is_empty() {
                cfg.default_model = trimmed.to_string();
            }
        }
        if let Ok(goal) = std::env::var("YGGDRYL_GOAL") {
            if let Ok(parsed) = goal.parse::<OptimizationGoal>() {
                cfg.scheduler.goal = parsed;
            }
        }
        if let Ok(dir) = std::env::var("YGGDRYL_CACHE_DIR") {
            let trimmed = dir.trim();
            if !trimmed.is_empty() {
                cfg.cache.root_dir = PathBuf::from(trimmed);
            }
        }
        cfg.sanitized()
    }

    /// Loads `Config` asynchronously from any generic `URL` (`file://`, `mem://`, `s3://`, `http://`).
    pub async fn load_from_url(url: &URL) -> Result<Self> {
        let bytes = url.read_bytes().await?;
        let parsed: Self = serde_json::from_slice(&bytes)
            .map_err(|e| Error::Config(format!("failed to parse config JSON from '{url}': {e}")))?;
        Ok(parsed.sanitized())
    }

    /// Saves `Config` asynchronously to any generic `URL` via `BaseURI::write_bytes()`.
    pub async fn save_to_url(&self, url: &URL) -> Result<()> {
        let json = serde_json::to_vec_pretty(self)
            .map_err(|e| Error::Config(format!("failed to serialize config: {e}")))?;
        url.write_bytes(&json).await
    }

    /// Persists `Config` to `$HOME/.cache/yggdryl/config.json` and returns its `URL`.
    pub async fn save_default(&self) -> Result<URL> {
        let url = Self::default_url();
        self.save_to_url(&url).await?;
        Ok(url)
    }

    /// Clamps and normalizes all nested config settings into safe operating ranges.
    pub fn sanitized(mut self) -> Self {
        if self.default_model.trim().is_empty() {
            self.default_model = "auto".to_string();
        }
        self.generation = self.generation.sanitized();
        self.refinement = self.refinement.sanitized();
        self.scheduler.ram_safety_headroom = self.scheduler.ram_safety_headroom.clamp(0.05, 0.80);
        self.scheduler.cpu_thread_ratio = self.scheduler.cpu_thread_ratio.clamp(0.10, 1.0);
        self.scheduler.max_context_tokens = self.scheduler.max_context_tokens.clamp(256, 200_000);
        self.dram.ram_soft_ratio = self.dram.ram_soft_ratio.clamp(0.10, 0.90);
        self.memory.max_records = self.memory.max_records.clamp(16, 100_000);
        self.memory.chunk_size_rows = self.memory.chunk_size_rows.clamp(8, 16_384);
        self
    }

    /// Updates a single dot-notation configuration field dynamically and returns a human summary.
    pub fn set_field(&mut self, key: &str, value: &str) -> Result<String> {
        let k = key.trim().to_ascii_lowercase();
        let v = value.trim();
        let parse_bool = |s: &str| -> Result<bool> {
            match s.to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" | "on" => Ok(true),
                "false" | "0" | "no" | "off" => Ok(false),
                other => Err(Error::Config(format!(
                    "invalid boolean '{other}' (expected true/false)"
                ))),
            }
        };

        let summary = match k.as_str() {
            "default_model" | "model" => {
                if v.is_empty() {
                    return Err(Error::Config("default_model cannot be empty".to_string()));
                }
                self.default_model = v.to_string();
                format!("default_model = {}", self.default_model)
            }
            "auto_activate_project_model" => {
                self.auto_activate_project_model = parse_bool(v)?;
                format!("auto_activate_project_model = {}", self.auto_activate_project_model)
            }
            "scheduler.goal" | "goal" => {
                self.scheduler.goal = v.parse::<OptimizationGoal>().map_err(Error::Config)?;
                format!("scheduler.goal = {}", self.scheduler.goal)
            }
            "scheduler.ram_safety_headroom" => {
                let n: f32 = v.parse().map_err(|_| Error::Config(format!("invalid float '{v}'")))?;
                self.scheduler.ram_safety_headroom = n.clamp(0.05, 0.80);
                format!("scheduler.ram_safety_headroom = {:.2}", self.scheduler.ram_safety_headroom)
            }
            "scheduler.cpu_thread_ratio" => {
                let n: f32 = v.parse().map_err(|_| Error::Config(format!("invalid float '{v}'")))?;
                self.scheduler.cpu_thread_ratio = n.clamp(0.10, 1.0);
                format!("scheduler.cpu_thread_ratio = {:.2}", self.scheduler.cpu_thread_ratio)
            }
            "scheduler.max_context_tokens" => {
                let n: usize = v.parse().map_err(|_| Error::Config(format!("invalid usize '{v}'")))?;
                self.scheduler.max_context_tokens = n.clamp(256, 200_000);
                format!("scheduler.max_context_tokens = {}", self.scheduler.max_context_tokens)
            }
            "generation.temperature" | "temperature" | "temp" => {
                let n: f64 = v.parse().map_err(|_| Error::Config(format!("invalid float '{v}'")))?;
                self.generation.temperature = n;
                self.generation = self.generation.clone().sanitized();
                format!("generation.temperature = {:.2}", self.generation.temperature)
            }
            "generation.max_tokens" | "max_tokens" | "tokens" => {
                let n: usize = v.parse().map_err(|_| Error::Config(format!("invalid usize '{v}'")))?;
                self.generation.max_tokens = n;
                self.generation = self.generation.clone().sanitized();
                format!("generation.max_tokens = {}", self.generation.max_tokens)
            }
            "generation.top_p" | "top_p" => {
                let n: f64 = v.parse().map_err(|_| Error::Config(format!("invalid float '{v}'")))?;
                self.generation.top_p = n;
                self.generation = self.generation.clone().sanitized();
                format!("generation.top_p = {:.2}", self.generation.top_p)
            }
            "generation.repeat_penalty" => {
                let n: f32 = v.parse().map_err(|_| Error::Config(format!("invalid float '{v}'")))?;
                self.generation.repeat_penalty = n;
                self.generation = self.generation.clone().sanitized();
                format!("generation.repeat_penalty = {:.2}", self.generation.repeat_penalty)
            }
            "refinement.preset" | "preset" => {
                let preset = v.parse::<RefinementPreset>().map_err(Error::Config)?;
                self.refinement = preset.to_config();
                format!(
                    "refinement.preset = {} (quant={}, prune={:.3}, sigma={:.1}, gguf={})",
                    self.refinement.preset,
                    self.refinement.quant_bits,
                    self.refinement.prune_threshold,
                    self.refinement.outlier_sigma_clip,
                    self.refinement.write_runnable_gguf
                )
            }
            "refinement.quant_bits" | "quant_bits" => {
                self.refinement.quant_bits = v.parse::<QuantBits>().map_err(Error::Config)?;
                format!("refinement.quant_bits = {}", self.refinement.quant_bits)
            }
            "refinement.prune_threshold" => {
                let n: f32 = v.parse().map_err(|_| Error::Config(format!("invalid float '{v}'")))?;
                self.refinement.prune_threshold = n;
                self.refinement = self.refinement.clone().sanitized();
                format!("refinement.prune_threshold = {:.3}", self.refinement.prune_threshold)
            }
            "refinement.outlier_sigma_clip" => {
                let n: f32 = v.parse().map_err(|_| Error::Config(format!("invalid float '{v}'")))?;
                self.refinement.outlier_sigma_clip = n;
                self.refinement = self.refinement.clone().sanitized();
                format!("refinement.outlier_sigma_clip = {:.2}", self.refinement.outlier_sigma_clip)
            }
            "refinement.residual_gain" => {
                let n: f32 = v.parse().map_err(|_| Error::Config(format!("invalid float '{v}'")))?;
                self.refinement.residual_gain = n;
                self.refinement = self.refinement.clone().sanitized();
                format!("refinement.residual_gain = {:.3}", self.refinement.residual_gain)
            }
            "refinement.domain_calibration_gain" => {
                let n: f32 = v.parse().map_err(|_| Error::Config(format!("invalid float '{v}'")))?;
                self.refinement.domain_calibration_gain = n;
                self.refinement = self.refinement.clone().sanitized();
                format!(
                    "refinement.domain_calibration_gain = {:.3}",
                    self.refinement.domain_calibration_gain
                )
            }
            "refinement.preserve_sensitive_layers" => {
                self.refinement.preserve_sensitive_layers = parse_bool(v)?;
                format!(
                    "refinement.preserve_sensitive_layers = {}",
                    self.refinement.preserve_sensitive_layers
                )
            }
            "refinement.embed_project_knowledge" => {
                self.refinement.embed_project_knowledge = parse_bool(v)?;
                format!(
                    "refinement.embed_project_knowledge = {}",
                    self.refinement.embed_project_knowledge
                )
            }
            "refinement.write_runnable_gguf" => {
                self.refinement.write_runnable_gguf = parse_bool(v)?;
                format!(
                    "refinement.write_runnable_gguf = {}",
                    self.refinement.write_runnable_gguf
                )
            }
            "cache.max_disk_bytes" => {
                let n: u64 = v.parse().map_err(|_| Error::Config(format!("invalid u64 '{v}'")))?;
                self.cache.max_disk_bytes = n.max(64 * 1024 * 1024);
                format!("cache.max_disk_bytes = {}", self.cache.max_disk_bytes)
            }
            "dram.disk_cap_bytes" => {
                let n: u64 = v.parse().map_err(|_| Error::Config(format!("invalid u64 '{v}'")))?;
                self.dram.disk_cap_bytes = n.max(64 * 1024 * 1024);
                format!("dram.disk_cap_bytes = {}", self.dram.disk_cap_bytes)
            }
            "dram.ram_soft_ratio" => {
                let n: f32 = v.parse().map_err(|_| Error::Config(format!("invalid float '{v}'")))?;
                self.dram.ram_soft_ratio = n.clamp(0.10, 0.90);
                format!("dram.ram_soft_ratio = {:.2}", self.dram.ram_soft_ratio)
            }
            "memory.max_records" => {
                let n: usize = v.parse().map_err(|_| Error::Config(format!("invalid usize '{v}'")))?;
                self.memory.max_records = n.clamp(16, 100_000);
                format!("memory.max_records = {}", self.memory.max_records)
            }
            "memory.chunk_size_rows" => {
                let n: usize = v.parse().map_err(|_| Error::Config(format!("invalid usize '{v}'")))?;
                self.memory.chunk_size_rows = n.clamp(8, 16_384);
                format!("memory.chunk_size_rows = {}", self.memory.chunk_size_rows)
            }
            "memory.hourly_partitioned" => {
                self.memory.hourly_partitioned = parse_bool(v)?;
                format!("memory.hourly_partitioned = {}", self.memory.hourly_partitioned)
            }
            other => {
                return Err(Error::Config(format!(
                    "unknown config key '{other}'. Valid keys: {}",
                    CONFIG_KEYS.join(", ")
                )));
            }
        };
        Ok(summary)
    }
}
