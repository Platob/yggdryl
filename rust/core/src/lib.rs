//! # Yggdryl Core
//!
//! Pure-Rust core library built on a clean 3-layer AI architecture:
//! - **`Model`** (`model`): pure binary source models (raw HuggingFace/S3/Bedrock or rewritten/shrunk local GGUF).
//! - **`Agent`** (`agent`): URI-addressed unified middleware (sessions ARE agents; every model gets a default
//!   agent; agents can be copied/forked/templated with prebuilt Arrow IPC memory and contain recursive
//!   nested inner `Agent`s with full CRUD, routing, `@A2A` messaging, `SelfCritic`, and self-improvement).
//! - **`Engine`** (`engine`): live auto-adaptive inference runtime across local CPU/GPU/cache and AWS cloud.

pub mod agent;
pub mod aws;
pub mod cache;
pub mod compression;
pub mod config;
#[cfg(not(target_arch = "wasm32"))]
pub mod duckdb_ext;
pub mod engine;
pub mod error;
pub mod expr;
pub mod hardware;
pub mod hf;
pub mod http;
pub mod iceberg;
pub mod llm;
pub mod mcp;
pub mod media;
pub mod memory;
pub mod model;
pub mod source;
pub mod table;
pub mod uri;
pub mod uuid_ext;
pub mod xxhash;

#[cfg(not(target_arch = "wasm32"))]
use std::sync::{Arc, RwLock};

#[cfg(not(target_arch = "wasm32"))]
use crate::agent::{
    Agent, AgentManager, BaseTool, CacheStatsTool, CalculatorTool, DEFAULT_AUTOSAVE_INTERVAL_MS,
    DataQueryTool, ListDirTool, MoeRouter, PROJECT_MODEL_ID, ReadFileTool, ReflectionHub,
    SelfImprover, SystemInfoTool,
};
#[cfg(not(target_arch = "wasm32"))]
use crate::aws::{
    AwsContext, AwsEngine, AwsSource, configure_global_aws, global_aws_context,
};
#[cfg(not(target_arch = "wasm32"))]
use crate::cache::{BaseCache, DiskCache, ResponseCache};
#[cfg(not(target_arch = "wasm32"))]
use crate::config::Config;
#[cfg(not(target_arch = "wasm32"))]
use crate::engine::{BaseEngine, Engine, EngineSupervisor, LocalEngine};
#[cfg(not(target_arch = "wasm32"))]
use crate::error::Result;
#[cfg(not(target_arch = "wasm32"))]
use crate::hardware::{BaseHardwareProbe, Scheduler, SystemProbe};
#[cfg(not(target_arch = "wasm32"))]
use crate::hf::HfSource;
#[cfg(not(target_arch = "wasm32"))]
use crate::iceberg::StorageIcebergCatalog;
#[cfg(not(target_arch = "wasm32"))]
use crate::llm::Llm;
#[cfg(not(target_arch = "wasm32"))]
use crate::memory::{ArrowMemoryStore, DramPool};
#[cfg(not(target_arch = "wasm32"))]
use crate::model::ModelRegistry;
#[cfg(not(target_arch = "wasm32"))]
use crate::source::{BaseSource, ProgressCallback, SourceRouter};

/// Pre-wired `Runtime` assembling the unified Engine / Agents / Models core from `Config`.
#[cfg(not(target_arch = "wasm32"))]
pub struct Runtime {
    /// Live mutable configuration shared across runtime & daemon.
    pub config: Arc<RwLock<Config>>,
    /// Centralized, TTL-cached AWS configuration & credential manager shared across all AWS services.
    pub aws: Arc<AwsContext>,
    /// Host hardware probe.
    pub probe: Arc<dyn BaseHardwareProbe>,
    /// Native 3-tier hardware topology, configurable `MemoryLimits`, single-authority `MemoryLedger`, and placement supervisor.
    pub supervisor: Arc<EngineSupervisor>,
    /// Disk artifact cache.
    pub cache: Arc<dyn BaseCache>,
    /// Scalable auto-spilling GPU/RAM/Disk DRAM pool (`.cache/yggdryl/dram`).
    pub dram: Arc<DramPool>,
    /// Local/storage Apache Iceberg Format Version 3 (`format-version: 3`) warehouse catalog.
    pub iceberg: Arc<StorageIcebergCatalog>,
    /// Global/shared Apache Arrow IPC + Iceberg v3 AI memory store (`.cache/yggdryl/ai`).
    pub memory: Arc<ArrowMemoryStore>,
    /// Mixture-of-Experts semantic telemetry router.
    pub moe: Arc<MoeRouter>,
    /// Centralized shared streaming reflection & statistics hub.
    pub hub: Arc<ReflectionHub>,
    /// Self-improvement, runnable GGUF rewrite/shrinking & benchmarking engine.
    pub improver: Arc<SelfImprover>,
    /// Binary `Model` registry (`hf`, `aws`, and discovered rewritten local models).
    pub registry: Arc<ModelRegistry>,
    /// Composite source router (`hf` primary, `aws` secondary).
    pub source: Arc<SourceRouter>,
    /// Primary generic `Engine` routing across `LocalEngine` and `AwsEngine`.
    pub engine: Arc<Engine>,
    /// Generic conversational `Llm`.
    pub llm: Arc<Llm>,
    /// Unified centralized `AgentManager` (default model agents, custom/session agents,
    /// templates, fork/copy, nested inner-agent CRUD, `@A2A` delegation, consolidation & GC).
    pub agents: Arc<AgentManager>,
    /// Currently active `Agent` handle (`agents.active()`).
    pub agent: Arc<Agent>,
}

#[cfg(not(target_arch = "wasm32"))]
impl Runtime {
    /// Builds a complete core `Runtime` from `config` with optional download progress reporting.
    pub fn build(config: Config, progress: Option<ProgressCallback>) -> Result<Self> {
        let probe = SystemProbe::new();
        let supervisor = Arc::new(EngineSupervisor::from_probe(&probe));
        let registry = Arc::new(ModelRegistry::with_presets());
        Self::build_with_shared(config, supervisor, registry, progress)
    }

    /// Builds a core `Runtime` reusing pre-initialized `EngineSupervisor` and `ModelRegistry`
    /// handles (used by `yggdryl-daemon` for zero-split-brain lazy `Runtime` initialization).
    pub fn build_with_shared(
        config: Config,
        supervisor: Arc<EngineSupervisor>,
        registry: Arc<ModelRegistry>,
        progress: Option<ProgressCallback>,
    ) -> Result<Self> {
        let mut config = config.sanitized();
        configure_global_aws(config.aws.clone());
        let aws = global_aws_context();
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

        let dram = Arc::new(DramPool::open(config.dram.clone(), Arc::clone(&probe))?);
        let iceberg = Arc::new(StorageIcebergCatalog::open_default_local()?);
        let memory = Arc::new(ArrowMemoryStore::open_default_sync_with_config(
            config.memory.clone(),
            Some(Arc::clone(&dram)),
        )?);

        let moe = Arc::new(MoeRouter::with_defaults());
        let hub = Arc::new(ReflectionHub::default());

        let hf_source: Arc<dyn BaseSource> =
            Arc::new(HfSource::new(config.hf.clone(), Arc::clone(&cache))?);
        let aws_source: Arc<dyn BaseSource> =
            Arc::new(AwsSource::with_context(Arc::clone(&aws), Arc::clone(&cache)));
        let source = Arc::new(SourceRouter::new(vec![hf_source, aws_source]));

        let discovered = SelfImprover::discover_local_models(&registry, Some(&moe));
        if !discovered.is_empty() {
            tracing::debug!(models = ?discovered, "discovered local fine-tuned models");
        }

        // Auto-activate pre-integrated local project model when `default_model == "auto"`.
        let active_model_id = if config.auto_activate_project_model
            && config.default_model == "auto"
            && registry.get(PROJECT_MODEL_ID).is_ok()
        {
            PROJECT_MODEL_ID.to_string()
        } else if config.default_model == "auto" {
            "smollm2-135m-q4".to_string()
        } else {
            config.default_model.clone()
        }
        ;
        config.default_model = active_model_id.clone();

        let effective_system_prompt = SelfImprover::load_manifest(&active_model_id)
            .and_then(|m| m.project_system_prompt)
            .unwrap_or_else(|| config.system_prompt.clone());

        let improver = Arc::new(SelfImprover::new(Arc::clone(&memory), Arc::clone(&registry)));

        let mut backends: Vec<Arc<dyn BaseEngine>> = vec![Arc::new(LocalEngine::with_supervisor(
            budget.recommended_threads,
            Arc::clone(&supervisor),
        ))];
        if config.aws.is_ready() {
            backends.push(Arc::new(AwsEngine::with_context(Arc::clone(&aws))?));
        }

        let mut engine_val = Engine::new(
            backends,
            Arc::clone(&source) as Arc<dyn BaseSource>,
            Arc::clone(&registry),
            scheduler,
            response_cache,
        )
        .with_supervisor(Arc::clone(&supervisor));
        if let Some(cb) = progress {
            engine_val = engine_val.with_progress(cb);
        }
        let engine = Arc::new(engine_val);

        let llm = Arc::new(Llm::new(
            Arc::clone(&engine) as Arc<dyn BaseEngine>,
            Arc::clone(&registry),
            &active_model_id,
        )?);

        let default_tools: Vec<Arc<dyn BaseTool>> = vec![
            Arc::new(SystemInfoTool::new(Arc::clone(&probe))),
            Arc::new(CacheStatsTool::new(Arc::clone(&cache))),
            Arc::new(CalculatorTool),
            Arc::new(ListDirTool),
            Arc::new(ReadFileTool::default()),
            Arc::new(DataQueryTool),
        ];

        let agents = Arc::new(AgentManager::open(
            AgentManager::default_root_uri(),
            Arc::clone(&engine) as Arc<dyn BaseEngine>,
            Arc::clone(&registry),
            Arc::clone(&probe),
            Arc::clone(&dram),
            Arc::clone(&moe),
            Arc::clone(&improver),
            Arc::clone(&source),
            Arc::clone(&hub),
            config.memory.clone(),
            config.generation.clone(),
            effective_system_prompt,
            budget.recommended_context_tokens,
            default_tools,
            &active_model_id,
        )?);
        agents.start_background_autosave(DEFAULT_AUTOSAVE_INTERVAL_MS);
        let agent = agents.active();

        Ok(Self {
            config: Arc::new(RwLock::new(config)),
            aws,
            probe,
            supervisor,
            cache,
            dram,
            iceberg,
            memory,
            moe,
            hub,
            improver,
            registry,
            source,
            engine,
            llm,
            agents,
            agent,
        })
    }
}

/// Commonly used traits, identifiers, and core concrete types.
pub mod prelude {
    pub use crate::agent::{
        A2AMessage, A2AOp, AgentKind, AgentMode, BaseAgent, BaseTool, ExpertDecision,
        ExpertProfile, InputAssessment, MoeRouter, OptimizedPrompt, PROJECT_MODEL_ID,
        PromptOptimizer, QuantBits, RefinementConfig, RefinementPreset, ReflectionEvent,
        ReflectionHub, ReflectionKind, ResultCheck, SelfCritic, YggdrylProjectProfile,
    };
    #[cfg(not(target_arch = "wasm32"))]
    pub use crate::agent::{
        Agent, AgentChildSummary, AgentChildUpdate, AgentGcReport, AgentManager, AgentManifest,
        AgentProfile, AgentRoute, AgentSummary, BenchmarkCase, BenchmarkReport,
        ConsolidationReport, DEFAULT_AGENT_IDLE_TTL_SECS, DEFAULT_AUTOSAVE_INTERVAL_MS,
        DEFAULT_MAX_CUSTOM_AGENTS, DataQueryTool, DelegationResult, HierarchyOptimizationReport,
        ModelBenchmarkRow, RefinedModelManifest, RefinedTensor, RefinementReport, SelfImprover,
        SessionCheckpoint,
    };
    pub use crate::aws::{Ari, Arl, Arn, AwsBackend, AwsConfig, AwsService};
    #[cfg(not(target_arch = "wasm32"))]
    pub use crate::aws::{
        AwsCacheStats, AwsContext, AwsCredentialManager, AwsCredentialSource, AwsCredentials,
        AwsEngine, AwsSource, BaseAwsCredentialProvider, configure_global_aws, global_aws_context,
    };
    pub use crate::cache::{BaseCache, CacheKey, DiskCache, ResponseCache};
    pub use crate::compression::{
        BaseCompressor, CompressionCodec, CompressionLevel, CompressionOptions, CompressionReport,
        ZipUriSpec, compress_gzip, compress_gzip_parallel, compress_with_report, decompress_gzip,
        gzip_decode_stream, gzip_encode_stream, select_adaptive_codec,
    };
    pub use crate::config::{CONFIG_KEYS, CacheConfig, Config, OptimizationGoal, SchedulerConfig};
    #[cfg(not(target_arch = "wasm32"))]
    pub use crate::duckdb_ext::{
        BaseDuckDbExtension, DuckDbEngineConfig, YggdrylDuckDb, YggdrylDuckDbExtension,
        register_yggdryl_extension, rewrite_yggdryl_sql_uris,
    };
    pub use crate::engine::{
        BaseEngine, BaseSpeculativeDrafter, EngineSupervisor, PromptLookupDrafter,
        SpeculativeVerifyStats,
    };
    #[cfg(not(target_arch = "wasm32"))]
    pub use crate::engine::{
        Engine, ExpertPrefetcher, ExpertResidency, LocalEngine, TensorSliceDescriptor,
        TieredExpertBank, WeightRole,
    };
    pub use crate::error::{Error, Result};
    pub use crate::expr::{
        ARROW_EXPR_JSON_META_KEY, ARROW_EXPR_SQL_META_KEY, ARROW_FIELD_MAX_META_KEY,
        ARROW_FIELD_MIN_META_KEY, ARROW_FIELD_NON_NULL_COUNT_META_KEY,
        ARROW_FIELD_NULL_COUNT_META_KEY, ARROW_FIELD_SOURCE_EXPR_META_KEY,
        ARROW_STATS_BATCH_COUNT_META_KEY, ARROW_STATS_PRUNED_FILES_META_KEY,
        ARROW_STATS_PRUNED_ROWS_META_KEY, ARROW_STATS_ROW_COUNT_META_KEY,
        ARROW_STATS_SCANNED_FILES_META_KEY, BaseExpression, BinaryOp, Expression, FilterExpr,
        GroupExpr, IcebergPushdownPlan, LimitExpr, LiteralValue, ProjectExpr, PruningVerdict,
        SelectExpr, SortExpr, SortOrder, StreamStatsCollector, UnaryOp, ViewExpr,
    };
    pub use crate::hardware::{
        BackendSnapshot, BaseHardwareProbe, BasePlacementPlanner, DeviceTopology,
        ModelRecommendation, PhysicalStore, PhysicalStoreKind, Placement, PlacementMode,
        PlacementPlan, Scheduler, StaticProbe, StoreSample, SystemProbe, TieredPlacementPlanner,
        TransferLink, clear_injected_host_hardware, format_context_tokens,
        set_injected_host_hardware,
    };
    pub use crate::hf::HfConfig;
    #[cfg(not(target_arch = "wasm32"))]
    pub use crate::hf::HfSource;
    pub use crate::iceberg::{
        BaseIcebergCatalog, ChunkZoneStats, DeletionVector, ICEBERG_FORMAT_VERSION_V3,
        IcebergCompactionReport, IcebergConfig, IcebergDataFile, IcebergField, IcebergManifest,
        IcebergManifestList, IcebergPartitionSpec, IcebergQueryPlanStats, IcebergScanRequest,
        IcebergSchema, IcebergSnapshot, IcebergSnapshotRef, IcebergTable, IcebergTableMetadata,
        IcebergTableProperties, IcebergTableStats, IcebergType, IcebergUri, IsolationLevel,
        MAIN_BRANCH, NANOS_PER_HOUR, PartitionTransform, RestCatalogConfig, SnapshotCleanupReport,
        StorageIcebergCatalog, iceberg_bucket_index, iceberg_murmur3_32_hash, monotonic_now_ns,
    };
    #[cfg(not(target_arch = "wasm32"))]
    pub use crate::iceberg::RestIcebergCatalog;
    pub use crate::llm::{BaseLlm, GenerationConfig, Llm, ModelPricing, SessionStats};
    pub use crate::mcp::{
        JsonRpcError, JsonRpcId, JsonRpcRequest, JsonRpcResponse, MCP_DEFAULT_PROTOCOL_VERSION,
        MCP_STREAMABLE_PROTOCOL_VERSION, McpCallToolResult, McpCapabilities, McpContentBlock,
        McpGetPromptResult, McpInitializeResult, McpPromptArgument, McpPromptDefinition,
        McpPromptMessage, McpResourceContents, McpResourceDefinition, McpResourceTemplate,
        McpServerInfo, McpStdioFrameMode, McpToolDefinition,
    };
    #[cfg(not(target_arch = "wasm32"))]
    pub use crate::mcp::{BaseMcpServer, McpHttpServerHandle, McpServerConfig, YggdrylMcpServer};
    pub use crate::media::{BaseMediaType, MediaType, MimeType};
    pub use crate::memory::{
        AdmissionOutcome, AdmissionRequest, AdmittedReservation, ArrowMemoryConfig,
        ArrowMemoryStore, CacheCategory, CommittedCategory, ContextCategory, DramConfig, DramPool,
        LedgerEntry, LedgerEntryKind, MemoryLedger, MemoryLimits, MemoryQuery, MemoryRecord,
        MemoryRecordKind, MemoryTier, RecordBatchStream, TrainSplit, TrainingDatasetSummary,
        VariantValue,
    };
    pub use crate::model::{
        BaseModel, GgufHeaderSummary, KvCachePrecision, Model, ModelArchitectureGeometry,
        ModelPresets, ModelRegistry, SafetensorsHeaderSummary, SafetensorsTensorInfo,
        SpeculativeMethod, inspect_safetensors_header_bytes,
    };
    pub use crate::source::{BaseSource, SourceRouter};
    pub use crate::table::{
        AdaptiveArrowIpc, AdaptiveComputeBudget, ArrowBatchExt, ArrowBatchesExt, ArrowDisplay,
        ArrowIpcTable, ArrowIpcWireOptions, ArrowWireEnvelope, AvroTable, BaseArrowRecord,
        BaseTable, BatchTypedIter, ByKeepStrategy, BySelector, CsvTable, DisplayOptions,
        DisplayStyle, DramTable, ExternalArrowSorter, FormatReadOptions, FormatWriteOptions,
        GenericArrowReader, IcebergFormatTable, IpcWireCodec, JsonLinesTable, JsonTable,
        ParquetTable, Table, TableCompression, TableFormat, TableIterator, TableReadOptions,
        TableStats, TableStream, TableWriteOptions, TableWriteReport, TsvTable, WriteMode,
        create_missing_column_fill, deserialize_batch_as, deserialize_row_as,
        infer_arrow_schema_for_type, resolve_column_index, resolve_struct_field_index,
        to_snake_case,
    };
    pub use crate::uri::{
        Authority, BaseURI, BaseURL, BaseURN, ByteStream, GlobMatcher, HttpUri, Lri, Lrl, Lrn,
        MappedBytes, Mri, Mrl, Mrn, RamStore, RawUri, RfcUrn, Scheme, StreamBatchConfig, URI, URL,
        URN, UriParents, UriStream, glob_uri_pattern, glob_uri_stream, merge_uris,
        normalize_slash_path, resolve_uri_reference, uri_hash_sha256, uri_hash_short, uri_hash_u64,
    };
    pub use crate::uuid_ext::{
        ARROW_UUID_EXT_NAME, arrow_array_to_uuids, arrow_uuid_field, extract_uuid_v7_timestamp_ns,
        is_arrow_uuid_field, parse_uuid_flexible, uuid_from_bytes_flexible, uuid_v7_deterministic,
        uuid_v7_from_timestamp_ns, uuid_v7_now, uuids_to_arrow_array,
    };
    #[cfg(not(target_arch = "wasm32"))]
    pub use crate::Runtime;
}
