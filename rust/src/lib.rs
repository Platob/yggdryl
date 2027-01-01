//! # Yggdryl Core
//!
//! Pure-Rust core library providing generic identifiers (`Uri`, `Url`, `Urn`, `Arn`),
//! hardware auto-adaptation (`hardware`), optimized caching (`cache`), HuggingFace (`hf`)
//! and AWS (`aws`) providers, local/cloud `engine`, `model`, `llm`, and autonomous `agent`.

pub mod agent;
pub mod aws;
pub mod cache;
pub mod config;
pub mod engine;
pub mod error;
pub mod hardware;
pub mod hf;
pub mod llm;
pub mod memory;
pub mod model;
pub mod source;
pub mod uri;

use std::sync::Arc;

use crate::agent::{
    Agent, CacheStatsTool, CalculatorTool, ListDirTool, MoeRouter, ReadFileTool, SelfImprover,
    SystemInfoTool,
};
use crate::aws::{AwsEngine, AwsSource};
use crate::cache::{BaseCache, DiskCache, ResponseCache};
use crate::config::Config;
use crate::engine::{BaseEngine, Engine, LocalEngine};
use crate::error::Result;
use crate::hardware::{BaseHardwareProbe, Scheduler, SystemProbe};
use crate::hf::HfSource;
use crate::llm::{BaseLlm, Llm};
use crate::memory::{ArrowMemoryStore, DramConfig, DramPool};
use crate::model::ModelRegistry;
use crate::source::{BaseSource, ProgressCallback, SourceRouter};

/// Pre-wired `Runtime` assembling all core Yggdryl subsystems from a `Config`.
pub struct Runtime {
    /// Active configuration.
    pub config: Config,
    /// Host hardware probe.
    pub probe: Arc<dyn BaseHardwareProbe>,
    /// Disk artifact cache.
    pub cache: Arc<dyn BaseCache>,
    /// Scalable auto-spilling GPU/RAM/Disk DRAM pool (`.cache/yggdryl/dram`).
    pub dram: Arc<DramPool>,
    /// Apache Arrow IPC categorized context & AI memory store (`.cache/yggdryl/ai`).
    pub memory: Arc<ArrowMemoryStore>,
    /// Mixture-of-Experts semantic router.
    pub moe: Arc<MoeRouter>,
    /// Self-improvement & model vector refinement/shrinking engine.
    pub improver: Arc<SelfImprover>,
    /// Model registry containing `hf`, `aws`, and self-refined presets.
    pub registry: Arc<ModelRegistry>,
    /// Composite source router (`hf` primary, `aws` secondary).
    pub source: Arc<SourceRouter>,
    /// Primary generic `Engine` routing across `LocalEngine` and `AwsEngine`.
    pub engine: Arc<Engine>,
    /// Generic conversational `Llm`.
    pub llm: Arc<Llm>,
    /// Generic autonomous `Agent` with built-in tools, Arrow IPC memory, and MoE router.
    pub agent: Arc<Agent>,
}

impl Runtime {
    /// Builds a complete core `Runtime` from `config` with optional download progress reporting.
    pub fn build(config: Config, progress: Option<ProgressCallback>) -> Result<Self> {
        let probe: Arc<dyn BaseHardwareProbe> = Arc::new(SystemProbe::new());
        let profile = probe.probe();

        let scheduler = Scheduler::new(
            Arc::clone(&probe),
            config.scheduler.clone(),
            config.aws.clone(),
        );
        let budget = scheduler.compute_budget(&profile);

        let cache: Arc<dyn BaseCache> = Arc::new(DiskCache::open(&config.cache)?);
        let response_cache = Arc::new(ResponseCache::new(
            config.cache.response_cache_entries,
            config.cache.response_cache_ttl_secs,
        ));

        let dram = Arc::new(DramPool::open(DramConfig::default(), Arc::clone(&probe))?);
        let memory = Arc::new(ArrowMemoryStore::open_default_sync(Some(Arc::clone(&dram)))?);
        let moe = Arc::new(MoeRouter::with_defaults());

        let hf_source: Arc<dyn BaseSource> =
            Arc::new(HfSource::new(config.hf.clone(), Arc::clone(&cache))?);
        let aws_source: Arc<dyn BaseSource> =
            Arc::new(AwsSource::new(config.aws.clone(), Arc::clone(&cache))?);
        let source = Arc::new(SourceRouter::new(vec![hf_source, aws_source]));

        let registry = Arc::new(ModelRegistry::with_presets());
        let improver = Arc::new(SelfImprover::new(Arc::clone(&memory), Arc::clone(&registry)));

        let mut backends: Vec<Arc<dyn BaseEngine>> =
            vec![Arc::new(LocalEngine::new(budget.recommended_threads))];
        if config.aws.is_ready() {
            backends.push(Arc::new(AwsEngine::new(config.aws.clone())?));
        }

        let mut engine_val = Engine::new(
            backends,
            Arc::clone(&source) as Arc<dyn BaseSource>,
            Arc::clone(&registry),
            scheduler,
            response_cache,
        );
        if let Some(cb) = progress {
            engine_val = engine_val.with_progress(cb);
        }
        let engine = Arc::new(engine_val);

        let llm = Arc::new(Llm::new(
            Arc::clone(&engine) as Arc<dyn BaseEngine>,
            Arc::clone(&registry),
            &config.default_model,
        )?);

        let agent = Arc::new(
            Agent::new(
                "yggdryl",
                Arc::clone(&llm) as Arc<dyn BaseLlm>,
                config.system_prompt.clone(),
                budget.recommended_context_tokens,
            )
            .with_memory(Arc::clone(&memory))
            .with_dram(Arc::clone(&dram))
            .with_moe(Arc::clone(&moe))
            .with_tool(Arc::new(SystemInfoTool::new(Arc::clone(&probe))))
            .with_tool(Arc::new(CacheStatsTool::new(Arc::clone(&cache))))
            .with_tool(Arc::new(CalculatorTool))
            .with_tool(Arc::new(ListDirTool))
            .with_tool(Arc::new(ReadFileTool::default())),
        );

        Ok(Self {
            config,
            probe,
            cache,
            dram,
            memory,
            moe,
            improver,
            registry,
            source,
            engine,
            llm,
            agent,
        })
    }
}

/// Commonly used traits, identifiers, and core concrete types.
pub mod prelude {
    pub use crate::agent::{
        Agent, BaseAgent, BaseTool, ExpertDecision, ExpertProfile, MoeRouter, QuantBits,
        RefinementConfig, RefinementReport, SelfImprover,
    };
    pub use crate::aws::{Ari, Arl, Arn, AwsBackend, AwsConfig, AwsEngine, AwsSource};
    pub use crate::cache::{BaseCache, CacheKey, DiskCache, ResponseCache};
    pub use crate::config::{CacheConfig, Config, OptimizationGoal, SchedulerConfig};
    pub use crate::engine::{BaseEngine, Engine, LocalEngine};
    pub use crate::error::{Error, Result};
    pub use crate::hardware::{
        BackendSnapshot, BaseHardwareProbe, Placement, Scheduler, StaticProbe, SystemProbe,
    };
    pub use crate::hf::{HfConfig, HfSource};
    pub use crate::llm::{BaseLlm, Llm};
    pub use crate::memory::{
        ArrowMemoryConfig, ArrowMemoryStore, ContextCategory, DramConfig, DramPool, MemoryTier,
    };
    pub use crate::model::{BaseModel, Model, ModelPresets, ModelRegistry};
    pub use crate::source::{BaseSource, SourceRouter};
    pub use crate::uri::{
        Authority, BaseURI, BaseURL, BaseURN, ByteStream, HttpUri, Lri, Lrl, Lrn, MappedBytes,
        Mri, Mrl, Mrn, RamStore, RawUri, RfcUrn, Scheme, StreamBatchConfig, URI, URL, URN,
        merge_uris, normalize_slash_path, resolve_uri_reference, uri_hash_sha256, uri_hash_short,
        uri_hash_u64,
    };
    pub use crate::Runtime;
}
