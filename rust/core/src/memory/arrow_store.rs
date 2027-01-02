//! Standardized Apache Arrow IPC v2 columnar AI memory, history audit table, and
//! pre-prepared training dataset store (`ArrowMemoryStore`), backed by a multi-branch,
//! hourly-partitioned, chunked Apache Iceberg v3 table (`IcebergTable`).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::Cursor;
use std::pin::Pin;
use std::sync::{Arc, RwLock};

use arrow_array::builder::{BinaryBuilder, BooleanBuilder, FixedSizeListBuilder, Float32Builder};
use arrow_array::{
    Array, BinaryArray, BooleanArray, FixedSizeListArray, Float32Array, Int32Array, Int64Array,
    RecordBatch, StringArray, TimestampMicrosecondArray, TimestampNanosecondArray, UInt8Array,
    UInt32Array, UInt64Array,
};
use arrow_ipc::reader::FileReader;
use arrow_schema::{DataType, Field, Schema, TimeUnit};
use futures_util::{Stream, StreamExt, stream};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::iceberg::{
    IcebergConfig, IcebergScanRequest, IcebergTable, IcebergUri, MAIN_BRANCH, NANOS_PER_HOUR,
    NANOS_PER_MILLI, SnapshotCleanupReport, epoch_hour_from_nanos, hour_bucket_from_nanos,
    monotonic_now_ns, normalize_branch_name, normalize_to_nanos, take_batch_rows,
};
use crate::memory::variant::{
    RecordBatchStream, VariantValue, chunk_record_batch, decode_mapped_arrow_batches,
    encode_batches_arrow_file, field_with_iceberg_id, variant_arrow_field,
};
use crate::memory::{
    ContextCategory, DEFAULT_EMBEDDING_DIM, DramPool, classify_context, cosine_similarity,
    embed_text, yggdryl_ai_dir,
};
use crate::uri::{BaseURI, Lrl, MappedBytes, StreamBatchConfig, URI, URL, stream_from_bytes};

// Canonical 0-based column indices in the 34-column v2 Apache Arrow schema:
pub const COL_ID: usize = 0;
pub const COL_ROW_ID: usize = 1;
pub const COL_SEQUENCE_NUMBER: usize = 2;
pub const COL_BRANCH: usize = 3;
pub const COL_RECORD_KIND: usize = 4;
pub const COL_CATEGORY: usize = 5;
pub const COL_PARTITION_HOUR: usize = 6;
pub const COL_CREATED_AT_NS: usize = 7;
pub const COL_UPDATED_AT_NS: usize = 8;
pub const COL_LAST_ACCESSED_AT_NS: usize = 9;
pub const COL_AGENT_URI: usize = 10;
pub const COL_MODEL_ID: usize = 11;
pub const COL_TURN_ID: usize = 12;
pub const COL_IMPORTANCE: usize = 13;
pub const COL_QUALITY_SCORE: usize = 14;
pub const COL_LATENCY_MS: usize = 15;
pub const COL_ACCESS_COUNT: usize = 16;
pub const COL_PROMPT_TOKENS: usize = 17;
pub const COL_COMPLETION_TOKENS: usize = 18;
pub const COL_TOKEN_COUNT: usize = 19;
pub const COL_SUMMARY: usize = 20;
pub const COL_CONTENT: usize = 21;
pub const COL_SOURCE_URI: usize = 22;
pub const COL_SIDE_MIME: usize = 23;
pub const COL_SIDE_DATA: usize = 24;
pub const COL_VARIANT_META: usize = 25;
pub const COL_IS_TRAINING_READY: usize = 26;
pub const COL_TRAIN_SPLIT: usize = 27;
pub const COL_TRAIN_WEIGHT: usize = 28;
pub const COL_REWARD: usize = 29;
pub const COL_INSTRUCTION_TEXT: usize = 30;
pub const COL_RESPONSE_TEXT: usize = 31;
pub const COL_CONTENT_HASH: usize = 32;
pub const COL_EMBEDDING: usize = 33;

/// Projected column subset for zero-post-processing streaming training batches.
pub const TRAINING_PROJECTION_COLS: &[usize] = &[
    COL_ID,
    COL_CATEGORY,
    COL_QUALITY_SCORE,
    COL_TRAIN_SPLIT,
    COL_TRAIN_WEIGHT,
    COL_REWARD,
    COL_INSTRUCTION_TEXT,
    COL_RESPONSE_TEXT,
    COL_CONTENT_HASH,
];

/// Type-erased async stream of `MemoryRecord` items.
pub type MemoryRecordStream = Pin<Box<dyn Stream<Item = Result<MemoryRecord>> + Send>>;

fn default_chunk_rows() -> usize {
    128
}

fn default_true() -> bool {
    true
}

/// Discriminator unifying semantic AI memories, append-only history audit events,
/// and pre-prepared SFT/RLHF training samples inside a single standardized Arrow table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MemoryRecordKind {
    /// General semantic AI context memory (`0`).
    #[default]
    Memory,
    /// History audit: end-user prompt turn (`1`).
    UserTurn,
    /// History audit + SFT pair: assistant completion turn (`2`).
    AssistantTurn,
    /// History audit: structured autonomous tool invocation (`3`).
    ToolCall,
    /// History audit: tool execution output (`4`).
    ToolResult,
    /// History audit: `SelfCritic` quality assessment (`5`).
    Critique,
    /// High-priority `CORRECTION:` lesson & corrective training target (`6`).
    Correction,
    /// Centralized `ReflectionHub` telemetry event (`7`).
    Reflection,
    /// Inter-agent `@A2A|2|` delegation / response wire frame (`8`).
    A2AWire,
    /// Model benchmark comparison measurement (`9`).
    Benchmark,
    /// Resumable session checkpoint marker (`10`).
    Checkpoint,
    /// Condensed digest produced by hourly/category compaction (`11`).
    CompactedDigest,
}

impl MemoryRecordKind {
    /// Compact `UInt8` Arrow column encoding (`0..=11`).
    pub const fn to_code(self) -> u8 {
        match self {
            Self::Memory => 0,
            Self::UserTurn => 1,
            Self::AssistantTurn => 2,
            Self::ToolCall => 3,
            Self::ToolResult => 4,
            Self::Critique => 5,
            Self::Correction => 6,
            Self::Reflection => 7,
            Self::A2AWire => 8,
            Self::Benchmark => 9,
            Self::Checkpoint => 10,
            Self::CompactedDigest => 11,
        }
    }

    /// Decodes a compact `UInt8` Arrow column code.
    pub const fn from_code(code: u8) -> Self {
        match code {
            1 => Self::UserTurn,
            2 => Self::AssistantTurn,
            3 => Self::ToolCall,
            4 => Self::ToolResult,
            5 => Self::Critique,
            6 => Self::Correction,
            7 => Self::Reflection,
            8 => Self::A2AWire,
            9 => Self::Benchmark,
            10 => Self::Checkpoint,
            11 => Self::CompactedDigest,
            _ => Self::Memory,
        }
    }

    /// Bitmask (`1 << code`) used in Iceberg `ChunkZoneStats::kinds_mask` pruning.
    pub const fn bitmask(self) -> u32 {
        1u32 << (self.to_code() as u32)
    }

    /// Returns `true` for records belonging to the chronological session/history audit trail.
    pub const fn is_audit_event(self) -> bool {
        !matches!(self, Self::CompactedDigest)
    }
}

impl fmt::Display for MemoryRecordKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::Memory => "memory",
            Self::UserTurn => "user_turn",
            Self::AssistantTurn => "assistant_turn",
            Self::ToolCall => "tool_call",
            Self::ToolResult => "tool_result",
            Self::Critique => "critique",
            Self::Correction => "correction",
            Self::Reflection => "reflection",
            Self::A2AWire => "a2a_wire",
            Self::Benchmark => "benchmark",
            Self::Checkpoint => "checkpoint",
            Self::CompactedDigest => "compacted_digest",
        };
        write!(f, "{s}")
    }
}

/// Deterministic pre-prepared dataset split assigned to every record for ML training & distillation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TrainSplit {
    /// Primary training split (~90% of training-ready records, `0`).
    #[default]
    Train,
    /// Validation split (~5%, `1`).
    Validation,
    /// Held-out test split (~5%, `2`).
    Test,
    /// Excluded from training (`is_training_ready == false`, `3`).
    Rejected,
}

impl TrainSplit {
    pub const fn to_code(self) -> u8 {
        match self {
            Self::Train => 0,
            Self::Validation => 1,
            Self::Test => 2,
            Self::Rejected => 3,
        }
    }

    pub const fn from_code(code: u8) -> Self {
        match code {
            0 => Self::Train,
            1 => Self::Validation,
            2 => Self::Test,
            _ => Self::Rejected,
        }
    }

    /// Deterministically assigns `Train` (90%), `Validation` (5%), or `Test` (5%) from `content_hash`.
    pub const fn from_hash(content_hash: u64, ready: bool) -> Self {
        if !ready {
            return Self::Rejected;
        }
        match content_hash % 20 {
            18 => Self::Validation,
            19 => Self::Test,
            _ => Self::Train,
        }
    }
}

impl fmt::Display for TrainSplit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Train => write!(f, "train"),
            Self::Validation => write!(f, "val"),
            Self::Test => write!(f, "test"),
            Self::Rejected => write!(f, "rejected"),
        }
    }
}

/// Configuration for `ArrowMemoryStore`, chunking, hourly partitioning, and Iceberg v3 storage.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArrowMemoryConfig {
    /// Embedding vector dimension stored in Arrow `FixedSizeList<Float32>`.
    pub embedding_dim: usize,
    /// Maximum total active memory records before auto-compaction triggers (default: `512`).
    pub max_records: usize,
    /// Maximum semantic memory records retained per `ContextCategory` after compaction (default: `64`).
    pub max_records_per_category: usize,
    /// Cosine similarity threshold above which two records in the same category deduplicate.
    pub dedup_cosine_threshold: f32,
    /// Target rows per Arrow IPC `RecordBatch` chunk & Iceberg data file (default: `128`).
    #[serde(default = "default_chunk_rows")]
    pub chunk_size_rows: usize,
    /// Enable default hourly partitioning (`hour=YYYY-MM-DD-HH`, default: `true`).
    #[serde(default = "default_true")]
    pub hourly_partitioned: bool,
    /// Streaming batch configuration used when writing/reading `.arrow` IPC files via `URI`.
    pub stream_batch: StreamBatchConfig,
}

impl Default for ArrowMemoryConfig {
    fn default() -> Self {
        Self {
            embedding_dim: DEFAULT_EMBEDDING_DIM,
            max_records: 512,
            max_records_per_category: 64,
            dedup_cosine_threshold: 0.96,
            chunk_size_rows: 128,
            hourly_partitioned: true,
            stream_batch: StreamBatchConfig::default(),
        }
    }
}

impl ArrowMemoryConfig {
    /// Converts this memory configuration into its backing `IcebergConfig`.
    pub fn to_iceberg_config(&self) -> IcebergConfig {
        let chunk = self.chunk_size_rows.max(16);
        IcebergConfig {
            chunk_size_rows: chunk,
            auto_commit_rows: chunk,
            hourly_partitioned: self.hourly_partitioned,
            timestamp_column: "created_at_ns".to_string(),
            enable_wal: true,
            min_snapshots_to_keep: 4,
            max_commit_retries: 5,
            stream_batch: self.stream_batch,
            ..IcebergConfig::default()
        }
    }
}

/// Rich typed row stored inside `ArrowMemoryStore` / `IcebergTable`, serving simultaneously as:
/// 1. Categorized semantic AI memory (`embedding` + `category` + `importance`),
/// 2. Chronological history audit record (`created_at_ns`, `updated_at_ns`, `last_accessed_at_ns`,
///    `row_id`, `sequence_number`, `agent_uri`, `model_id`, `turn_id`, `record_kind`),
/// 3. Flexible semi-structured + side-car carrier (`side_data` + binary `VariantValue`),
/// 4. Pre-prepared training sample (`is_training_ready`, `train_split`, `train_weight`, `reward`,
///    `instruction_text`, `response_text`, `content_hash`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryRecord {
    /// Unique record UUID.
    pub id: String,
    /// Iceberg v3 stable `_row_id` lineage (`0` until stamped on snapshot commit).
    pub row_id: u64,
    /// Iceberg v3 `_last_updated_sequence_number` (`0` until stamped on snapshot commit).
    pub sequence_number: u64,
    /// Iceberg branch name where this record lives (default: `"main"`).
    pub branch: String,
    /// Unified record / audit event kind.
    pub record_kind: MemoryRecordKind,
    /// Semantic context category (`Coding`, `Reasoning`, `Math`, ...).
    pub category: ContextCategory,
    /// Iceberg hourly partition key (`created_at_ns / 3_600_000_000_000`).
    pub partition_hour: i32,
    /// Immutable creation 64-bit UTC timestamp in nanoseconds.
    #[serde(default, alias = "created_at_us")]
    pub created_at_ns: i64,
    /// Last mutation 64-bit UTC timestamp in nanoseconds.
    #[serde(default, alias = "updated_at_us")]
    pub updated_at_ns: i64,
    /// Last retrieval / lookup 64-bit UTC timestamp in nanoseconds.
    #[serde(default, alias = "last_accessed_at_us")]
    pub last_accessed_at_ns: i64,
    /// Creation / last-update UNIX timestamp in milliseconds (`created_at_ns / 1_000_000`).
    pub timestamp_ms: i64,
    /// Provenance agent/session `URI` string.
    pub agent_uri: String,
    /// Provenance backing `Model` ID.
    pub model_id: String,
    /// Correlation turn/parent UUID linking `UserTurn -> ToolCall -> AssistantTurn -> Critique`.
    pub turn_id: String,
    /// Importance score (`0.0..=1.0`).
    pub importance: f32,
    /// Verified quality score (`0.0..=1.0`, from `SelfCritic` / benchmark).
    pub quality_score: f32,
    /// Turn or tool execution latency in milliseconds.
    pub latency_ms: u32,
    /// Retrieval access counter.
    pub access_count: u32,
    /// Input prompt token count (when applicable).
    pub prompt_tokens: u32,
    /// Output completion token count (when applicable).
    pub completion_tokens: u32,
    /// Approximate total token count.
    pub token_count: u32,
    /// Concise one-line summary for rapid prompt injection.
    pub summary: String,
    /// Primary UTF-8 text content.
    pub content: String,
    /// Optional provenance URI (file, memory slot, S3 object, HTTP URL, Iceberg URI).
    pub source_uri: String,
    /// MIME type or tag describing `side_data` (empty when `side_data` is empty).
    pub side_mime: String,
    /// Typed binary side-car payload (raw tool JSON/bytes, wire frames, compressed blobs).
    pub side_data: Vec<u8>,
    /// Semi-structured `VariantValue` metadata stored in Arrow `arrow.variant` / Iceberg v3 `variant`.
    pub variant_meta: VariantValue,
    /// Pre-filtered training eligibility flag (`BooleanArray`).
    pub is_training_ready: bool,
    /// Deterministic dataset split (`Train`, `Validation`, `Test`, `Rejected`).
    pub train_split: TrainSplit,
    /// Pre-computed curriculum sample weight (`0.0..=2.0`).
    pub train_weight: f32,
    /// Pre-computed RLHF / DPO scalar reward (`-1.0..=1.0`).
    pub reward: f32,
    /// Pre-extracted clean instruction / prompt text for SFT & distillation.
    pub instruction_text: String,
    /// Pre-extracted clean response / target completion text for SFT & distillation.
    pub response_text: String,
    /// 64-bit FNV-1a content hash for instant streaming deduplication.
    pub content_hash: u64,
    /// L2-normalized dense embedding vector.
    pub embedding: Vec<f32>,
}

impl MemoryRecord {
    /// Constructs a rich `MemoryRecord` with full 64-bit nanosecond timestamp traceability,
    /// hourly partition calculation, and automatic pre-prepared training metadata!
    pub fn new_memory(
        content: &str,
        category: Option<ContextCategory>,
        importance: f32,
        source_uri: Option<&URI>,
        branch: &str,
        embedding_dim: usize,
    ) -> Self {
        let clean = content.trim();
        let cat = category.unwrap_or_else(|| classify_context(clean));
        let now_ns = monotonic_now_ns();
        let imp = if importance.is_finite() {
            importance.clamp(0.0, 1.0)
        } else {
            0.5
        };
        let is_corr = clean.starts_with("CORRECTION:");
        let kind = if is_corr {
            MemoryRecordKind::Correction
        } else {
            MemoryRecordKind::Memory
        };
        let (instr, resp) = extract_instruction_and_response(clean);
        let chash = fnv1a_64(clean.as_bytes());
        let quality = if is_corr { 0.98 } else { 0.85 };
        let ready = !clean.is_empty() && (is_corr || !resp.is_empty() || clean.len() >= 16);
        let split = TrainSplit::from_hash(chash, ready);
        let weight = if !ready {
            0.0
        } else if is_corr {
            (imp * quality * 1.5).clamp(0.1, 2.0)
        } else {
            (imp * quality).clamp(0.05, 1.5)
        };
        let reward = if ready { quality } else { 0.0 };

        Self {
            id: Uuid::new_v4().to_string(),
            row_id: 0,
            sequence_number: 0,
            branch: normalize_branch_name(branch),
            record_kind: kind,
            category: cat,
            partition_hour: epoch_hour_from_nanos(now_ns),
            created_at_ns: now_ns,
            updated_at_ns: now_ns,
            last_accessed_at_ns: now_ns,
            timestamp_ms: now_ns / NANOS_PER_MILLI,
            agent_uri: String::new(),
            model_id: String::new(),
            turn_id: String::new(),
            importance: imp,
            quality_score: quality,
            latency_ms: 0,
            access_count: 1,
            prompt_tokens: 0,
            completion_tokens: 0,
            token_count: ((clean.len() / 4).max(1)) as u32,
            summary: summarize_snippet(clean, 140),
            content: clean.to_string(),
            source_uri: source_uri.map(ToString::to_string).unwrap_or_default(),
            side_mime: String::new(),
            side_data: Vec::new(),
            variant_meta: VariantValue::Null,
            is_training_ready: ready,
            train_split: split,
            train_weight: weight,
            reward,
            instruction_text: instr,
            response_text: resp,
            content_hash: chash,
            embedding: embed_text(clean, embedding_dim.max(8)),
        }
    }

    /// Fluent builder overriding `created_at_ns` (recomputing `partition_hour` and `timestamp_ms`).
    pub fn with_timestamp_ns(mut self, timestamp_ns: i64) -> Self {
        let ns = normalize_to_nanos(timestamp_ns);
        self.created_at_ns = ns;
        self.updated_at_ns = ns;
        self.last_accessed_at_ns = ns;
        self.timestamp_ms = ns / NANOS_PER_MILLI;
        self.partition_hour = epoch_hour_from_nanos(ns);
        self
    }

    /// Fluent builder setting `record_kind` (automatically clearing `is_training_ready` for non-trainable audit kinds).
    pub fn with_kind(mut self, kind: MemoryRecordKind) -> Self {
        self.record_kind = kind;
        if !matches!(
            kind,
            MemoryRecordKind::AssistantTurn
                | MemoryRecordKind::Correction
                | MemoryRecordKind::Memory
        ) {
            self.is_training_ready = false;
            self.train_split = TrainSplit::Rejected;
            self.train_weight = 0.0;
        }
        self
    }

    /// Fluent builder attaching agent/model/turn audit provenance.
    pub fn with_provenance(
        mut self,
        agent_uri: impl Into<String>,
        model_id: impl Into<String>,
        turn_id: impl Into<String>,
    ) -> Self {
        self.agent_uri = agent_uri.into();
        self.model_id = model_id.into();
        self.turn_id = turn_id.into();
        self
    }

    /// Fluent builder attaching execution metrics (`quality_score`, `latency_ms`, `prompt_tokens`, `completion_tokens`).
    pub fn with_metrics(
        mut self,
        quality_score: f32,
        latency_ms: u64,
        prompt_tokens: usize,
        completion_tokens: usize,
    ) -> Self {
        let q = quality_score.clamp(0.0, 1.0);
        self.quality_score = q;
        self.latency_ms = latency_ms.min(u32::MAX as u64) as u32;
        self.prompt_tokens = prompt_tokens.min(u32::MAX as usize) as u32;
        self.completion_tokens = completion_tokens.min(u32::MAX as usize) as u32;
        let tot = prompt_tokens.saturating_add(completion_tokens);
        if tot > 0 {
            self.token_count = tot.min(u32::MAX as usize) as u32;
        }
        // Refresh pre-prepared training readiness & reward from verified quality score!
        let eligible_kind = matches!(
            self.record_kind,
            MemoryRecordKind::AssistantTurn
                | MemoryRecordKind::Correction
                | MemoryRecordKind::Memory
        );
        self.is_training_ready = eligible_kind && q >= 0.60 && !self.content.is_empty();
        self.train_split = TrainSplit::from_hash(self.content_hash, self.is_training_ready);
        self.reward = if q >= 0.55 { q } else { -(1.0 - q) };
        self.train_weight = if self.is_training_ready {
            (self.importance * q).clamp(0.05, 2.0)
        } else {
            0.0
        };
        self
    }

    /// Fluent builder attaching typed binary `side_data` and its `side_mime` label.
    pub fn with_side_data(mut self, mime: impl Into<String>, data: impl Into<Vec<u8>>) -> Self {
        self.side_mime = mime.into();
        self.side_data = data.into();
        self
    }

    /// Fluent builder attaching flexible semi-structured `VariantValue` metadata.
    pub fn with_variant(mut self, meta: VariantValue) -> Self {
        self.variant_meta = meta;
        self
    }

    /// Fluent builder explicitly configuring pre-prepared SFT/DPO training fields.
    pub fn with_training_pair(
        mut self,
        instruction: impl Into<String>,
        response: impl Into<String>,
        quality_score: f32,
        reward: f32,
    ) -> Self {
        let instr = instruction.into();
        let resp = response.into();
        let ready = !instr.trim().is_empty() && !resp.trim().is_empty() && quality_score >= 0.55;
        self.instruction_text = instr;
        self.response_text = resp;
        self.quality_score = quality_score.clamp(0.0, 1.0);
        self.reward = reward.clamp(-1.0, 1.0);
        self.is_training_ready = ready;
        self.train_split = TrainSplit::from_hash(self.content_hash, ready);
        self.train_weight = if ready {
            (self.importance * self.quality_score).clamp(0.1, 2.0)
        } else {
            0.0
        };
        self
    }

    /// Human-readable hourly partition bucket (`YYYY-MM-DD-HH`).
    pub fn hour_bucket(&self) -> String {
        hour_bucket_from_nanos(self.created_at_ns)
    }
}

/// Structured query for hourly-partition-pruned, branch-scoped memory & history audit lookups.
#[derive(Debug, Clone, Default)]
pub struct MemoryQuery {
    /// Target branch (defaults to store's `active_branch()` when `None`).
    pub branch: Option<String>,
    /// Optional semantic similarity text query.
    pub text: Option<String>,
    /// Optional semantic `ContextCategory` filter.
    pub category: Option<ContextCategory>,
    /// Optional `MemoryRecordKind` filter set.
    pub kinds: Option<Vec<MemoryRecordKind>>,
    /// Inclusive lower timestamp bound in 64-bit UTC nanoseconds (prunes older hourly partitions!).
    pub min_timestamp_ns: Option<i64>,
    /// Inclusive upper timestamp bound in 64-bit UTC nanoseconds (prunes newer hourly partitions!).
    pub max_timestamp_ns: Option<i64>,
    /// Only return `is_training_ready == true` rows.
    pub training_only: bool,
    /// Optional specific `TrainSplit` filter.
    pub train_split: Option<TrainSplit>,
    /// Optional point-in-time Iceberg time-travel timestamp (`as_of_ns`).
    pub as_of_timestamp_ns: Option<i64>,
    /// Optional explicit Iceberg `snapshot_id` time-travel target.
    pub snapshot_id: Option<i64>,
    /// Maximum rows to return (`0` = unlimited).
    pub limit: usize,
}

impl MemoryQuery {
    /// Creates a query scoped to the most recent `hours` hourly partitions!
    pub fn last_hours(hours: u32) -> Self {
        let now_ns = monotonic_now_ns();
        let window_ns = (hours.max(1) as i64).saturating_mul(NANOS_PER_HOUR);
        Self {
            min_timestamp_ns: Some(now_ns.saturating_sub(window_ns)),
            max_timestamp_ns: Some(now_ns),
            ..Self::default()
        }
    }

    /// Scopes this query to a specific branch.
    pub fn on_branch(mut self, branch: impl Into<String>) -> Self {
        self.branch = Some(normalize_branch_name(&branch.into()));
        self
    }

    /// Filters by `ContextCategory`.
    pub fn with_category(mut self, category: ContextCategory) -> Self {
        self.category = Some(category);
        self
    }

    /// Filters by `MemoryRecordKind`s.
    pub fn with_kinds(mut self, kinds: Vec<MemoryRecordKind>) -> Self {
        self.kinds = Some(kinds);
        self
    }

    /// Sets semantic text query and top-`k` limit.
    pub fn with_similarity(mut self, query_text: impl Into<String>, top_k: usize) -> Self {
        self.text = Some(query_text.into());
        self.limit = top_k.max(1);
        self
    }
}

/// Summary of pre-prepared training samples stored in `ArrowMemoryStore`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TrainingDatasetSummary {
    pub branch: String,
    pub total_ready: usize,
    pub train_count: usize,
    pub val_count: usize,
    pub test_count: usize,
    pub rejected_count: usize,
    pub mean_reward: f32,
    pub mean_weight: f32,
}

/// Summary returned by `ArrowMemoryStore::compact_async()`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CompactionReport {
    /// Number of records before compaction.
    pub records_before: usize,
    /// Number of records after compaction.
    pub records_after: usize,
    /// Near-duplicate records merged/removed.
    pub deduplicated: usize,
    /// Older low-importance records condensed into category digests.
    pub condensed: usize,
    /// Whether an archive snapshot was spilled to `DramPool`.
    pub archived_to_dram: bool,
    /// Final Arrow IPC bytes written across compacted chunks.
    pub arrow_bytes_written: u64,
}

/// Live statistics for `ArrowMemoryStore` (including hourly partitions, branches & training readiness).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ArrowMemoryStats {
    /// Target `URI` where the Arrow IPC / Iceberg store is persisted.
    pub storage_uri: String,
    /// Canonical `iceberg://` table URI backing this store.
    pub iceberg_uri: String,
    /// Currently checked-out memory branch (default: `"main"`).
    pub active_branch: String,
    /// All active branches in the backing Iceberg v3 table.
    pub branches: Vec<String>,
    /// Number of hourly partitions currently populated on `active_branch`.
    pub hour_partitions: usize,
    /// Number of committed Iceberg v3 snapshots.
    pub iceberg_snapshots: usize,
    /// Total records on `active_branch`.
    pub total_records: usize,
    /// Total audit events on `active_branch`.
    pub audit_records: usize,
    /// Total pre-prepared `is_training_ready` samples on `active_branch`.
    pub training_ready_records: usize,
    /// Approximate total tokens across all records on `active_branch`.
    pub total_tokens: u64,
    /// Per-category record distribution.
    pub by_category: BTreeMap<String, usize>,
    /// Per-hour partition record distribution (`YYYY-MM-DD-HH -> count`).
    pub by_hour: BTreeMap<String, usize>,
    /// Cumulative compaction runs executed.
    pub compactions: u64,
    /// Last persisted Arrow IPC payload size in bytes.
    pub last_arrow_bytes: u64,
}

/// Builds the canonical 34-column v2 Apache Arrow `Schema` (64-bit nanosecond UTC timestamps)
/// for `ArrowMemoryStore` & `IcebergTable`.
pub fn memory_arrow_schema(embedding_dim: usize) -> Arc<Schema> {
    let dim = embedding_dim.max(8) as i32;
    let utc: Arc<str> = Arc::from("UTC");
    Arc::new(Schema::new(vec![
        field_with_iceberg_id(Field::new("id", DataType::Utf8, false), 1),
        field_with_iceberg_id(Field::new("row_id", DataType::UInt64, false), 2),
        field_with_iceberg_id(Field::new("sequence_number", DataType::UInt64, false), 3),
        field_with_iceberg_id(Field::new("branch", DataType::Utf8, false), 4),
        field_with_iceberg_id(Field::new("record_kind", DataType::UInt8, false), 5),
        field_with_iceberg_id(Field::new("category", DataType::UInt8, false), 6),
        field_with_iceberg_id(Field::new("partition_hour", DataType::Int32, false), 7),
        field_with_iceberg_id(
            Field::new(
                "created_at_ns",
                DataType::Timestamp(TimeUnit::Nanosecond, Some(Arc::clone(&utc))),
                false,
            ),
            8,
        ),
        field_with_iceberg_id(
            Field::new(
                "updated_at_ns",
                DataType::Timestamp(TimeUnit::Nanosecond, Some(Arc::clone(&utc))),
                false,
            ),
            9,
        ),
        field_with_iceberg_id(
            Field::new(
                "last_accessed_at_ns",
                DataType::Timestamp(TimeUnit::Nanosecond, Some(utc)),
                false,
            ),
            10,
        ),
        field_with_iceberg_id(Field::new("agent_uri", DataType::Utf8, false), 11),
        field_with_iceberg_id(Field::new("model_id", DataType::Utf8, false), 12),
        field_with_iceberg_id(Field::new("turn_id", DataType::Utf8, false), 13),
        field_with_iceberg_id(Field::new("importance", DataType::Float32, false), 14),
        field_with_iceberg_id(Field::new("quality_score", DataType::Float32, false), 15),
        field_with_iceberg_id(Field::new("latency_ms", DataType::UInt32, false), 16),
        field_with_iceberg_id(Field::new("access_count", DataType::UInt32, false), 17),
        field_with_iceberg_id(Field::new("prompt_tokens", DataType::UInt32, false), 18),
        field_with_iceberg_id(Field::new("completion_tokens", DataType::UInt32, false), 19),
        field_with_iceberg_id(Field::new("token_count", DataType::UInt32, false), 20),
        field_with_iceberg_id(Field::new("summary", DataType::Utf8, false), 21),
        field_with_iceberg_id(Field::new("content", DataType::Utf8, false), 22),
        field_with_iceberg_id(Field::new("source_uri", DataType::Utf8, false), 23),
        field_with_iceberg_id(Field::new("side_mime", DataType::Utf8, false), 24),
        field_with_iceberg_id(Field::new("side_data", DataType::Binary, false), 25),
        variant_arrow_field("variant_meta", 26, false),
        field_with_iceberg_id(Field::new("is_training_ready", DataType::Boolean, false), 27),
        field_with_iceberg_id(Field::new("train_split", DataType::UInt8, false), 28),
        field_with_iceberg_id(Field::new("train_weight", DataType::Float32, false), 29),
        field_with_iceberg_id(Field::new("reward", DataType::Float32, false), 30),
        field_with_iceberg_id(Field::new("instruction_text", DataType::Utf8, false), 31),
        field_with_iceberg_id(Field::new("response_text", DataType::Utf8, false), 32),
        field_with_iceberg_id(Field::new("content_hash", DataType::UInt64, false), 33),
        field_with_iceberg_id(
            Field::new(
                "embedding",
                DataType::FixedSizeList(Arc::new(Field::new("item", DataType::Float32, true)), dim),
                false,
            ),
            34,
        ),
    ]))
}

/// Hourly-partitioned in-memory index for a single Iceberg branch (`partition_hour -> records`).
#[derive(Debug, Default, Clone)]
struct BranchHourlyIndex {
    /// Sorted by `partition_hour` (`epoch_hour`) so time-window & newest-hour lookups run in $O(\log H)$.
    by_hour: BTreeMap<i32, Vec<MemoryRecord>>,
    total_records: usize,
}

impl BranchHourlyIndex {
    fn from_records(records: Vec<MemoryRecord>) -> Self {
        let mut idx = Self::default();
        for r in records {
            idx.push(r);
        }
        idx
    }

    fn push(&mut self, rec: MemoryRecord) {
        self.by_hour
            .entry(rec.partition_hour)
            .or_default()
            .push(rec);
        self.total_records += 1;
    }

    fn all_records_chronological(&self) -> Vec<MemoryRecord> {
        let mut out = Vec::with_capacity(self.total_records);
        for list in self.by_hour.values() {
            out.extend(list.iter().cloned());
        }
        out
    }
}

#[derive(Debug)]
struct StoreInner {
    active_branch: String,
    branches: BTreeMap<String, BranchHourlyIndex>,
    compactions: u64,
    last_arrow_bytes: u64,
}

impl Default for StoreInner {
    fn default() -> Self {
        let mut branches = BTreeMap::new();
        branches.insert(MAIN_BRANCH.to_string(), BranchHourlyIndex::default());
        Self {
            active_branch: MAIN_BRANCH.to_string(),
            branches,
            compactions: 0,
            last_arrow_bytes: 0,
        }
    }
}

/// Apache Arrow IPC v2 columnar memory, history audit, and pre-prepared training store
/// backed by an hourly-partitioned, multi-branch Apache Iceberg v3 `IcebergTable`.
pub struct ArrowMemoryStore {
    storage_uri: URI,
    iceberg_uri: IcebergUri,
    has_compat_arrow_file: bool,
    config: ArrowMemoryConfig,
    dram: Option<Arc<DramPool>>,
    table: Arc<IcebergTable>,
    inner: RwLock<StoreInner>,
}

impl ArrowMemoryStore {
    /// Opens the default AI context memory store at `$HOME/.cache/yggdryl/ai/context_memory.arrow`
    /// (backed by `$HOME/.cache/yggdryl/ai/context_memory.iceberg` v3 table).
    pub async fn open_default(dram: Option<Arc<DramPool>>) -> Result<Self> {
        let path = yggdryl_ai_dir().join("context_memory.arrow");
        Self::open(
            URI::from(Lrl::from_path(&path)),
            ArrowMemoryConfig::default(),
            dram,
        )
        .await
    }

    /// Synchronously opens the default local `.cache/yggdryl/ai` store.
    pub fn open_default_sync(dram: Option<Arc<DramPool>>) -> Result<Self> {
        Self::open_default_sync_with_config(ArrowMemoryConfig::default(), dram)
    }

    /// Synchronously opens the default local `.cache/yggdryl/ai` store with `config`.
    pub fn open_default_sync_with_config(
        config: ArrowMemoryConfig,
        dram: Option<Arc<DramPool>>,
    ) -> Result<Self> {
        let dir = yggdryl_ai_dir();
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("context_memory.arrow");
        Self::open_sync(URI::from(Lrl::from_path(&path)), config, dram)
    }

    /// Synchronously opens an `ArrowMemoryStore` at any `URI` (`Lrl`, `Mrl`, or `IcebergUri`),
    /// hydrating from its Iceberg v3 table (or migrating legacy `.arrow` file if present).
    pub fn open_sync(
        storage_uri: URI,
        config: ArrowMemoryConfig,
        dram: Option<Arc<DramPool>>,
    ) -> Result<Self> {
        let dim = config.embedding_dim.max(8);
        let schema = memory_arrow_schema(dim);
        let (table_url, iceberg_uri, initial_branch, has_compat_arrow) =
            resolve_table_urls(&storage_uri)?;

        let table = Arc::new(IcebergTable::open_or_create_sync(
            table_url.clone(),
            Arc::clone(&schema),
            config.to_iceberg_config(),
        )?);

        let mut branches_map: BTreeMap<String, BranchHourlyIndex> = BTreeMap::new();
        let mut last_bytes = 0u64;

        // Hydrate committed snapshots + recovered WAL from local/RAM IcebergTable synchronously
        let table_has_commits = !table.metadata().snapshots.is_empty()
            || table.stats().buffered_realtime_rows > 0;

        if table_has_commits {
            for (bname, snap_id) in table.list_branches() {
                let recs = hydrate_branch_records_sync(&table, &bname, snap_id, dim);
                branches_map.insert(bname, BranchHourlyIndex::from_records(recs));
            }
        } else if has_compat_arrow {
            // Optimistically attempt opening standalone `.arrow` file without preflight `exists()`!
            if let Some(lrl) = storage_uri.as_url().and_then(|u| u.as_lrl()) {
                if let Ok(path) = lrl.to_path() {
                    if let Ok(file) = std::fs::File::open(&path) {
                        if let Ok(meta) = file.metadata() {
                            last_bytes = meta.len();
                            if last_bytes > 0 {
                                #[cfg(not(target_arch = "wasm32"))]
                                let decoded_opt = unsafe { memmap2::Mmap::map(&file) }
                                    .ok()
                                    .and_then(|mmap| decode_arrow_ipc_bytes(&mmap, dim).ok());
                                #[cfg(target_arch = "wasm32")]
                                let decoded_opt = std::fs::read(&path)
                                    .ok()
                                    .and_then(|bytes| decode_arrow_ipc_bytes(&bytes, dim).ok());

                                if let Some(recs) = decoded_opt {
                                    if !recs.is_empty() {
                                        if let Ok(batch) = encode_records_to_batch(&recs, dim) {
                                            let _ = table
                                                .append_realtime_memory(&initial_branch, batch);
                                        }
                                    }
                                    branches_map.insert(
                                        initial_branch.clone(),
                                        BranchHourlyIndex::from_records(recs),
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }

        branches_map
            .entry(initial_branch.clone())
            .or_default();
        branches_map
            .entry(MAIN_BRANCH.to_string())
            .or_default();

        Ok(Self {
            storage_uri,
            iceberg_uri,
            has_compat_arrow_file: has_compat_arrow,
            config,
            dram,
            table,
            inner: RwLock::new(StoreInner {
                active_branch: initial_branch,
                branches: branches_map,
                compactions: 0,
                last_arrow_bytes: last_bytes,
            }),
        })
    }

    /// Asynchronously opens an `ArrowMemoryStore` at any `URI` (`Lrl`, `Mrl`, `Arl`, `IcebergUri`).
    pub async fn open(
        storage_uri: URI,
        config: ArrowMemoryConfig,
        dram: Option<Arc<DramPool>>,
    ) -> Result<Self> {
        let dim = config.embedding_dim.max(8);
        let schema = memory_arrow_schema(dim);
        let (table_url, iceberg_uri, initial_branch, has_compat_arrow) =
            resolve_table_urls(&storage_uri)?;

        let table = Arc::new(
            IcebergTable::open_or_create(
                table_url,
                Arc::clone(&schema),
                config.to_iceberg_config(),
            )
            .await?,
        );

        let mut branches_map: BTreeMap<String, BranchHourlyIndex> = BTreeMap::new();
        let mut last_bytes = 0u64;

        let table_has_data = !table.metadata().snapshots.is_empty()
            || table.stats().buffered_realtime_rows > 0;

        if table_has_data {
            for (bname, _) in table.list_branches() {
                let batches = table
                    .scan_batches(IcebergScanRequest {
                        branch: bname.clone(),
                        newest_hours_first: false,
                        ..IcebergScanRequest::default()
                    })
                    .await?;
                let mut recs = Vec::new();
                for b in &batches {
                    recs.extend(decode_record_batch(b, dim)?);
                }
                branches_map.insert(bname, BranchHourlyIndex::from_records(recs));
            }
        } else if has_compat_arrow {
            if let Ok(mapped) = storage_uri.read_mmap().await {
                last_bytes = mapped.len() as u64;
                if !mapped.is_empty() {
                    if let Ok(recs) = decode_arrow_ipc_bytes(mapped.as_slice(), dim) {
                        drop(mapped);
                        if !recs.is_empty() {
                            let batch = encode_records_to_batch(&recs, dim)?;
                            let _ = table.append_batch(&initial_branch, batch).await?;
                            let _ = table.flush_branch(&initial_branch).await?;
                        }
                        branches_map.insert(
                            initial_branch.clone(),
                            BranchHourlyIndex::from_records(recs),
                        );
                    }
                }
            }
        }

        branches_map.entry(initial_branch.clone()).or_default();
        branches_map.entry(MAIN_BRANCH.to_string()).or_default();

        Ok(Self {
            storage_uri,
            iceberg_uri,
            has_compat_arrow_file: has_compat_arrow,
            config,
            dram,
            table,
            inner: RwLock::new(StoreInner {
                active_branch: initial_branch,
                branches: branches_map,
                compactions: 0,
                last_arrow_bytes: last_bytes,
            }),
        })
    }

    /// Deep-copies all branches & prebuilt Arrow/Iceberg records into a brand-new `ArrowMemoryStore`
    /// at `dest_uri` (used when forking an `Agent` or instantiating from a template).
    pub async fn copy_to_uri(&self, dest_uri: URI) -> Result<Self> {
        let dest = Self::open(dest_uri, self.config.clone(), self.dram.clone()).await?;
        let snapshot_branches: Vec<(String, Vec<MemoryRecord>)> = {
            let guard = self
                .inner
                .read()
                .map_err(|_| Error::Cache("ArrowMemoryStore lock poisoned".to_string()))?;
            guard
                .branches
                .iter()
                .map(|(b, idx)| (b.clone(), idx.all_records_chronological()))
                .collect()
        };
        let active_b = self.active_branch();

        let dim = self.config.embedding_dim.max(8);
        for (bname, recs) in snapshot_branches {
            if recs.is_empty() && bname == MAIN_BRANCH {
                continue;
            }
            if bname != MAIN_BRANCH {
                let _ = dest.table.create_branch(&bname, None).await;
            }
            if !recs.is_empty() {
                let batch = encode_records_to_batch(&recs, dim)?;
                let _ = dest.table.append_batch(&bname, batch).await?;
                let _ = dest.table.flush_branch(&bname).await?;
                if let Ok(mut g) = dest.inner.write() {
                    g.branches
                        .insert(bname, BranchHourlyIndex::from_records(recs));
                }
            }
        }
        if let Ok(mut g) = dest.inner.write() {
            g.active_branch = active_b;
        }
        if !dest.is_empty() {
            let _ = dest.flush().await?;
        }
        Ok(dest)
    }

    /// Target storage `URI`.
    pub fn storage_uri(&self) -> &URI {
        &self.storage_uri
    }

    /// Canonical `IcebergUri` (`iceberg://...`) addressing the backing Iceberg v3 table.
    pub fn iceberg_uri(&self) -> &IcebergUri {
        &self.iceberg_uri
    }

    /// Direct handle to the backing Apache Iceberg v3 `IcebergTable`.
    pub fn iceberg_table(&self) -> &Arc<IcebergTable> {
        &self.table
    }

    /// Returns `true` when zero records exist on the currently active branch.
    pub fn is_empty(&self) -> bool {
        self.inner
            .read()
            .map(|g| {
                g.branches
                    .get(&g.active_branch)
                    .map(|b| b.total_records == 0)
                    .unwrap_or(true)
            })
            .unwrap_or(true)
    }

    // =========================================================================
    // Memory Branch Organization (Create, Checkout, List, Merge, Rollback, GC)
    // =========================================================================

    /// Returns the currently checked-out memory branch name (default: `"main"`).
    pub fn active_branch(&self) -> String {
        self.inner
            .read()
            .map(|g| g.active_branch.clone())
            .unwrap_or_else(|_| MAIN_BRANCH.to_string())
    }

    /// Lists all memory branches `(branch_name, tip_snapshot_id)`.
    pub fn list_branches(&self) -> Vec<(String, i64)> {
        let mut list = self.table.list_branches();
        if let Ok(guard) = self.inner.read() {
            for b in guard.branches.keys() {
                if !list.iter().any(|(name, _)| name == b) {
                    list.push((b.clone(), 0));
                }
            }
        }
        list
    }

    /// Creates a new memory branch cloned in O(1) from `from_branch` (or `active_branch()` when `None`).
    pub async fn create_branch(&self, branch_name: &str, from_branch: Option<&str>) -> Result<i64> {
        let target = normalize_branch_name(branch_name);
        let src = normalize_branch_name(from_branch.unwrap_or(&self.active_branch()));

        let snap_id = self.table.create_branch(&target, Some(&src)).await?;
        if let Ok(mut guard) = self.inner.write() {
            let mut cloned_idx = guard.branches.get(&src).cloned().unwrap_or_default();
            for list in cloned_idx.by_hour.values_mut() {
                for r in list {
                    r.branch = target.clone();
                }
            }
            guard.branches.insert(target, cloned_idx);
        }
        Ok(snap_id)
    }

    /// Switches the active memory branch (creating it from the current active branch if it does not exist yet!).
    pub async fn checkout_branch(&self, branch_name: &str) -> Result<String> {
        let target = normalize_branch_name(branch_name);
        let exists = self
            .inner
            .read()
            .map(|g| g.branches.contains_key(&target))
            .unwrap_or(false)
            || self.table.list_branches().iter().any(|(b, _)| b == &target);

        if !exists {
            let cur = self.active_branch();
            let _ = self.create_branch(&target, Some(&cur)).await?;
        }
        if let Ok(mut guard) = self.inner.write() {
            guard.branches.entry(target.clone()).or_default();
            guard.active_branch = target.clone();
        }
        Ok(target)
    }

    /// Merges `source_branch` into `target_branch` via Iceberg v3 branch merge and refreshes the hot index.
    pub async fn merge_branch(
        &self,
        source_branch: &str,
        target_branch: &str,
    ) -> Result<Option<i64>> {
        let src = normalize_branch_name(source_branch);
        let dst = normalize_branch_name(target_branch);
        let snap = self.table.merge_branch(&src, &dst).await?;

        // Refresh `dst` hourly index from merged Iceberg snapshot
        let batches = self
            .table
            .scan_batches(IcebergScanRequest {
                branch: dst.clone(),
                newest_hours_first: false,
                ..IcebergScanRequest::default()
            })
            .await?;
        let dim = self.config.embedding_dim.max(8);
        let mut recs = Vec::new();
        let mut seen_ids = BTreeSet::new();
        for b in &batches {
            for mut r in decode_record_batch(b, dim)? {
                if seen_ids.insert(r.id.clone()) {
                    r.branch = dst.clone();
                    recs.push(r);
                }
            }
        }
        if let Ok(mut guard) = self.inner.write() {
            guard
                .branches
                .insert(dst, BranchHourlyIndex::from_records(recs));
        }
        Ok(snap)
    }

    /// Rolls `branch` back to `snapshot_id` and rehydrates its hourly index.
    pub async fn rollback_branch(&self, branch: &str, snapshot_id: i64) -> Result<()> {
        let bname = normalize_branch_name(branch);
        self.table.rollback_branch(&bname, snapshot_id).await?;
        let batches = self
            .table
            .scan_batches(IcebergScanRequest {
                branch: bname.clone(),
                newest_hours_first: false,
                ..IcebergScanRequest::default()
            })
            .await?;
        let dim = self.config.embedding_dim.max(8);
        let mut recs = Vec::new();
        for b in &batches {
            recs.extend(decode_record_batch(b, dim)?);
        }
        if let Ok(mut guard) = self.inner.write() {
            guard
                .branches
                .insert(bname, BranchHourlyIndex::from_records(recs));
        }
        Ok(())
    }

    /// Expires old Iceberg v3 snapshots while protecting all active branches and tags.
    pub async fn expire_snapshots(
        &self,
        retain_per_branch: usize,
        max_age_ms: Option<i64>,
    ) -> Result<SnapshotCleanupReport> {
        self.table
            .expire_snapshots(retain_per_branch, max_age_ms)
            .await
    }

    // =========================================================================
    // Write Path (Realtime Non-Blocking + Async Flush + History Audit)
    // =========================================================================

    /// Ultra-fast non-blocking realtime append (<50 µs, ZERO synchronous disk `fsync`!):
    /// Inserts `record` into the active branch's hourly index + Iceberg `BranchMemTable`.
    /// Returns `(record, needs_compaction_or_flush)` so background auto-savers can persist asynchronously!
    pub fn remember_realtime_fast(&self, mut record: MemoryRecord) -> Result<(MemoryRecord, bool)> {
        let dim = self.config.embedding_dim.max(8);
        if record.embedding.len() != dim {
            record.embedding = embed_text(&record.content, dim);
        }
        let branch = self.active_branch();
        record.branch = branch.clone();
        record.partition_hour = epoch_hour_from_nanos(record.created_at_ns);

        let single_batch = encode_records_to_batch(std::slice::from_ref(&record), dim)?;
        let iceberg_wants_commit = self.table.append_realtime_memory(&branch, single_batch)?;

        let over_max = {
            let mut guard = self
                .inner
                .write()
                .map_err(|_| Error::Cache("ArrowMemoryStore lock poisoned".to_string()))?;
            let idx = guard.branches.entry(branch).or_default();
            idx.push(record.clone());
            idx.total_records > self.config.max_records
        };

        Ok((record, iceberg_wants_commit || over_max))
    }

    /// Appends a rich `MemoryRecord`, flushing to chunked Arrow IPC / Iceberg v3 storage
    /// (and auto-compacting when over `max_records`).
    pub async fn remember_record(&self, record: MemoryRecord) -> Result<MemoryRecord> {
        let dim = self.config.embedding_dim.max(8);
        let mut rec = record;
        if rec.embedding.len() != dim {
            rec.embedding = embed_text(&rec.content, dim);
        }
        let branch = self.active_branch();
        rec.branch = branch.clone();
        rec.partition_hour = epoch_hour_from_nanos(rec.created_at_ns);

        let over_max = {
            let mut guard = self
                .inner
                .write()
                .map_err(|_| Error::Cache("ArrowMemoryStore lock poisoned".to_string()))?;
            let idx = guard.branches.entry(branch.clone()).or_default();
            idx.push(rec.clone());
            idx.total_records > self.config.max_records
        };

        let batch = encode_records_to_batch(std::slice::from_ref(&rec), dim)?;
        let _ = self.table.append_batch(&branch, batch).await?;

        if over_max {
            let _ = self.compact_async().await?;
        } else {
            let _ = self.flush().await?;
        }
        Ok(rec)
    }

    /// Records a new semantic memory entry on the active branch, auto-categorizing when `category`
    /// is `None`, persisting to chunked Arrow IPC / Iceberg v3, and auto-compacting when over budget.
    pub async fn remember(
        &self,
        content: &str,
        category: Option<ContextCategory>,
        importance: f32,
        source_uri: Option<&URI>,
    ) -> Result<MemoryRecord> {
        let branch = self.active_branch();
        let rec = MemoryRecord::new_memory(
            content,
            category,
            importance,
            source_uri,
            &branch,
            self.config.embedding_dim,
        );
        self.remember_record(rec).await
    }

    /// Records a non-blocking realtime history audit event (e.g. `UserTurn`, `AssistantTurn`,
    /// `ToolCall`, `ToolResult`, `Critique`, `A2AWire`, `Checkpoint`) with optional `side_data`
    /// and `VariantValue` metadata in sub-millisecond RAM!
    #[allow(clippy::too_many_arguments)]
    pub fn record_audit_fast(
        &self,
        kind: MemoryRecordKind,
        content: &str,
        category: Option<ContextCategory>,
        agent_uri: &str,
        model_id: &str,
        turn_id: &str,
        quality_score: f32,
        latency_ms: u64,
        prompt_tokens: usize,
        completion_tokens: usize,
        instruction_text: Option<&str>,
        response_text: Option<&str>,
        side_data: Option<(&str, Vec<u8>)>,
        variant_meta: VariantValue,
    ) -> Result<(MemoryRecord, bool)> {
        let branch = self.active_branch();
        let imp = match kind {
            MemoryRecordKind::Correction => 0.95,
            MemoryRecordKind::AssistantTurn => 0.75,
            MemoryRecordKind::UserTurn => 0.60,
            _ => 0.50,
        };
        let mut rec = MemoryRecord::new_memory(
            content,
            category,
            imp,
            None,
            &branch,
            self.config.embedding_dim,
        )
        .with_kind(kind)
        .with_provenance(agent_uri, model_id, turn_id)
        .with_metrics(quality_score, latency_ms, prompt_tokens, completion_tokens)
        .with_variant(variant_meta);

        if let (Some(ins), Some(res)) = (instruction_text, response_text) {
            let reward = if quality_score >= 0.55 {
                quality_score
            } else {
                -(1.0 - quality_score)
            };
            rec = rec.with_training_pair(ins, res, quality_score, reward);
        }
        if let Some((mime, bytes)) = side_data {
            rec = rec.with_side_data(mime, bytes);
        }
        self.remember_realtime_fast(rec)
    }

    // =========================================================================
    // Hourly-Partition-Pruned Lookups, Audit History & Training Batch Streams
    // =========================================================================

    /// Retrieves top-`k` relevant records on the active branch ranked by cosine similarity +
    /// importance + quality + hourly recency, updating `access_count` & `last_accessed_at_ns`.
    pub fn recall(
        &self,
        query: &str,
        category: Option<ContextCategory>,
        top_k: usize,
    ) -> Vec<MemoryRecord> {
        let mut mq = MemoryQuery::default().with_similarity(query, top_k);
        mq.category = category;
        self.recall_query(&mq)
    }

    /// Executes an hourly-partition-pruned, branch-aware lookup (`MemoryQuery`), updating
    /// `access_count` and `last_accessed_at_ns` on accessed records for full 64-bit nanosecond traceability!
    pub fn recall_query(&self, query: &MemoryQuery) -> Vec<MemoryRecord> {
        let dim = self.config.embedding_dim.max(8);
        let q_emb = query
            .text
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|s| embed_text(s, dim));
        let now_ns = monotonic_now_ns();
        let min_ns = query.min_timestamp_ns.map(normalize_to_nanos);
        let max_ns = query.max_timestamp_ns.map(normalize_to_nanos);

        let min_hour = min_ns.map(epoch_hour_from_nanos).unwrap_or(i32::MIN);
        let max_hour = max_ns.map(epoch_hour_from_nanos).unwrap_or(i32::MAX);

        let kinds_mask: Option<u32> = query
            .kinds
            .as_ref()
            .map(|ks| ks.iter().fold(0u32, |acc, k| acc | k.bitmask()));

        let Ok(mut guard) = self.inner.write() else {
            return Vec::new();
        };
        let branch = query
            .branch
            .clone()
            .unwrap_or_else(|| guard.active_branch.clone());
        let Some(hourly_idx) = guard.branches.get_mut(&branch) else {
            return Vec::new();
        };

        // Prune hourly partitions in O(log H) via BTreeMap::range(min_hour..=max_hour).rev()!
        let mut scored: Vec<(i32, usize, f62_score::Score)> = Vec::new();
        mod f62_score {
            pub type Score = f64;
        }
        for (&hour_key, bucket) in hourly_idx.by_hour.range(min_hour..=max_hour).rev() {
            for (local_idx, r) in bucket.iter().enumerate() {
                if let Some(lo) = min_ns {
                    if r.created_at_ns < lo {
                        continue;
                    }
                }
                if let Some(hi) = max_ns {
                    if r.created_at_ns > hi {
                        continue;
                    }
                }
                if let Some(cat) = query.category {
                    if r.category != cat {
                        continue;
                    }
                }
                if let Some(mask) = kinds_mask {
                    if (mask & r.record_kind.bitmask()) == 0 {
                        continue;
                    }
                }
                if query.training_only && !r.is_training_ready {
                    continue;
                }
                if let Some(sp) = query.train_split {
                    if r.train_split != sp {
                        continue;
                    }
                }

                let score = if let Some(ref qe) = q_emb {
                    let sim = cosine_similarity(qe, &r.embedding) as f64;
                    let age_hours = ((now_ns.saturating_sub(r.created_at_ns)).max(0) as f64)
                        / (NANOS_PER_HOUR as f64);
                    let recency = 1.0 / (1.0 + age_hours * 0.05);
                    (sim * 0.60)
                        + ((r.importance as f64) * 0.20)
                        + ((r.quality_score as f64) * 0.10)
                        + (recency * 0.10)
                } else {
                    // Chronological newest-first when no similarity text is supplied (full 64-bit resolution!)
                    (r.created_at_ns as f64) * 1e-15
                };
                scored.push((hour_key, local_idx, score));
            }
        }

        scored.sort_by(|a, b| b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal));
        let cap = if query.limit == 0 {
            scored.len()
        } else {
            query.limit.min(scored.len())
        };

        let mut results = Vec::with_capacity(cap);
        for (hkey, lidx, _) in scored.into_iter().take(cap) {
            if let Some(bucket) = hourly_idx.by_hour.get_mut(&hkey) {
                if let Some(rec) = bucket.get_mut(lidx) {
                    rec.access_count = rec.access_count.saturating_add(1);
                    rec.last_accessed_at_ns = now_ns;
                    results.push(rec.clone());
                }
            }
        }
        results
    }

    /// Fully streamed record scan directly over the backing `IcebergTable` (supporting historical
    /// `snapshot_id` & `as_of_timestamp_ns` time-travel, hourly partition pruning, and zone-map skipping!).
    pub async fn scan_records_stream(&self, query: MemoryQuery) -> Result<MemoryRecordStream> {
        let branch = query.branch.unwrap_or_else(|| self.active_branch());
        let kinds_mask = query
            .kinds
            .as_ref()
            .map(|ks| ks.iter().fold(0u32, |acc, k| acc | k.bitmask()));

        let min_ts = query.min_timestamp_ns.map(normalize_to_nanos);
        let max_ts = query.max_timestamp_ns.map(normalize_to_nanos);
        let as_of_ts = query.as_of_timestamp_ns.map(normalize_to_nanos);

        let scan_req = IcebergScanRequest {
            branch,
            snapshot_id: query.snapshot_id,
            as_of_timestamp_ns: as_of_ts,
            min_timestamp_ns: min_ts,
            max_timestamp_ns: max_ts,
            category_code: query.category.map(ContextCategory::to_code),
            kinds_mask,
            training_only: query.training_only,
            projection: None,
            include_realtime_buffer: query.snapshot_id.is_none() && as_of_ts.is_none(),
            newest_hours_first: true,
        };

        let batch_stream = self.table.scan_stream(scan_req).await?;
        let dim = self.config.embedding_dim.max(8);
        let cat_filter = query.category;
        let split_filter = query.train_split;
        let training_only = query.training_only;

        Ok(Box::pin(stream::unfold(
            (
                batch_stream,
                std::collections::VecDeque::<MemoryRecord>::new(),
                0usize,
                query.limit,
            ),
            move |(mut bstream, mut queue, mut yielded, limit)| async move {
                loop {
                    if limit > 0 && yielded >= limit {
                        return None;
                    }
                    if let Some(rec) = queue.pop_front() {
                        yielded += 1;
                        return Some((Ok(rec), (bstream, queue, yielded, limit)));
                    }
                    match bstream.next().await {
                        Some(Ok(batch)) => match decode_record_batch(&batch, dim) {
                            Ok(recs) => {
                                for r in recs {
                                    if min_ts.map(|lo| r.created_at_ns < lo).unwrap_or(false) {
                                        continue;
                                    }
                                    if max_ts.map(|hi| r.created_at_ns > hi).unwrap_or(false) {
                                        continue;
                                    }
                                    if cat_filter.map(|c| r.category != c).unwrap_or(false) {
                                        continue;
                                    }
                                    if kinds_mask
                                        .map(|m| (m & r.record_kind.bitmask()) == 0)
                                        .unwrap_or(false)
                                    {
                                        continue;
                                    }
                                    if training_only && !r.is_training_ready {
                                        continue;
                                    }
                                    if split_filter.map(|s| r.train_split != s).unwrap_or(false) {
                                        continue;
                                    }
                                    queue.push_back(r);
                                }
                            }
                            Err(e) => {
                                return Some((Err(e), (bstream, queue, limit.max(1), limit.max(1))));
                            }
                        },
                        Some(Err(e)) => {
                            return Some((Err(e), (bstream, queue, limit.max(1), limit.max(1))));
                        }
                        None => return None,
                    }
                }
            },
        )))
    }

    /// Streams chronological history audit records (`UserTurn`, `AssistantTurn`, `ToolCall`,
    /// `ToolResult`, `Critique`, `Correction`, `A2AWire`, `Checkpoint`) over `[min_ts_ns, max_ts_ns]`.
    pub async fn stream_history_audit(
        &self,
        branch: Option<&str>,
        min_timestamp_ns: Option<i64>,
        max_timestamp_ns: Option<i64>,
    ) -> Result<MemoryRecordStream> {
        let bname = branch
            .map(normalize_branch_name)
            .unwrap_or_else(|| self.active_branch());
        let min_ns = min_timestamp_ns.map(normalize_to_nanos);
        let max_ns = max_timestamp_ns.map(normalize_to_nanos);
        let scan_req = IcebergScanRequest {
            branch: bname,
            min_timestamp_ns: min_ns,
            max_timestamp_ns: max_ns,
            newest_hours_first: false, // Chronological oldest-to-newest for audit trails!
            ..IcebergScanRequest::default()
        };
        let batch_stream = self.table.scan_stream(scan_req).await?;
        let dim = self.config.embedding_dim.max(8);

        Ok(Box::pin(stream::unfold(
            (batch_stream, std::collections::VecDeque::<MemoryRecord>::new()),
            move |(mut bstream, mut queue)| async move {
                loop {
                    if let Some(rec) = queue.pop_front() {
                        return Some((Ok(rec), (bstream, queue)));
                    }
                    match bstream.next().await {
                        Some(Ok(batch)) => match decode_record_batch(&batch, dim) {
                            Ok(recs) => {
                                for r in recs {
                                    if !r.record_kind.is_audit_event() {
                                        continue;
                                    }
                                    if min_ns.map(|lo| r.created_at_ns < lo).unwrap_or(false) {
                                        continue;
                                    }
                                    if max_ns.map(|hi| r.created_at_ns > hi).unwrap_or(false) {
                                        continue;
                                    }
                                    queue.push_back(r);
                                }
                            }
                            Err(e) => return Some((Err(e), (bstream, queue))),
                        },
                        Some(Err(e)) => return Some((Err(e), (bstream, queue))),
                        None => return None,
                    }
                }
            },
        )))
    }

    /// Collects the most recent `limit` chronological history audit events on `branch`
    /// by streaming through [`Self::stream_history_audit`] with bounded ring-buffer memory.
    pub async fn recent_history_audit(
        &self,
        branch: Option<&str>,
        limit: usize,
    ) -> Result<Vec<MemoryRecord>> {
        let cap = limit.max(1);
        let mut s = self.stream_history_audit(branch, None, None).await?;
        let mut ring = std::collections::VecDeque::with_capacity(cap.min(256));
        while let Some(item) = s.next().await {
            let rec = item?;
            if ring.len() >= cap {
                ring.pop_front();
            }
            ring.push_back(rec);
        }
        Ok(ring.into_iter().collect())
    }

    /// Reconstructs conversation turns `(role_str, content, optional_tool_name)` directly from
    /// the hourly-partitioned Arrow history audit table for best-effort crash-resilient session recovery!
    pub fn reconstruct_chat_turns(&self, branch: Option<&str>, max_turns: usize) -> Vec<(String, String, Option<String>)> {
        let Ok(guard) = self.inner.read() else {
            return Vec::new();
        };
        let bname = branch
            .map(normalize_branch_name)
            .unwrap_or_else(|| guard.active_branch.clone());
        let Some(idx) = guard.branches.get(&bname) else {
            return Vec::new();
        };

        let mut turns = Vec::new();
        for list in idx.by_hour.values() {
            for r in list {
                match r.record_kind {
                    MemoryRecordKind::UserTurn => {
                        turns.push(("user".to_string(), r.content.clone(), None));
                    }
                    MemoryRecordKind::AssistantTurn => {
                        let text = if !r.response_text.is_empty() {
                            r.response_text.clone()
                        } else {
                            r.content.clone()
                        };
                        turns.push(("assistant".to_string(), text, None));
                    }
                    MemoryRecordKind::ToolResult => {
                        let tool_name = r
                            .variant_meta
                            .get("tool")
                            .and_then(VariantValue::as_str)
                            .map(ToString::to_string);
                        turns.push(("tool".to_string(), r.content.clone(), tool_name));
                    }
                    _ => {}
                }
            }
        }
        if max_turns > 0 && turns.len() > max_turns {
            turns.drain(0..turns.len() - max_turns);
        }
        turns
    }

    /// Streams pre-prepared training `RecordBatch`es directly from `IcebergTable` using
    /// **zero-copy Arrow columnar projection pushdown** onto `TRAINING_PROJECTION_COLS`
    /// (`[id, category, quality_score, train_split, train_weight, reward, instruction_text, response_text, content_hash]`)!
    pub async fn stream_training_batches(
        &self,
        branch: Option<&str>,
        split_filter: Option<TrainSplit>,
        batch_rows: usize,
    ) -> Result<RecordBatchStream> {
        let bname = branch
            .map(normalize_branch_name)
            .unwrap_or_else(|| self.active_branch());

        // Project ONLY `is_training_ready` + `TRAINING_PROJECTION_COLS` so heavy `embedding`,
        // `side_data`, `variant_meta`, and `content` columns are never even touched on disk!
        let mut proj = vec![COL_IS_TRAINING_READY];
        proj.extend_from_slice(TRAINING_PROJECTION_COLS);

        let scan_req = IcebergScanRequest {
            branch: bname,
            training_only: true,
            projection: Some(proj),
            newest_hours_first: false,
            ..IcebergScanRequest::default()
        };

        let raw_stream = self.table.scan_stream(scan_req).await?;
        let step = batch_rows.max(1);
        let target_split_code = split_filter.map(TrainSplit::to_code);

        Ok(Box::pin(stream::unfold(
            (
                raw_stream,
                std::collections::VecDeque::<RecordBatch>::new(),
                BTreeSet::<u64>::new(),
            ),
            move |(mut src, mut ready_chunks, mut seen_hashes)| async move {
                loop {
                    if let Some(chunk) = ready_chunks.pop_front() {
                        return Some((Ok(chunk), (src, ready_chunks, seen_hashes)));
                    }
                    match src.next().await {
                        Some(Ok(batch)) => {
                            // Column 0 is `is_training_ready`; columns 1..=9 are `TRAINING_PROJECTION_COLS`:
                            // 4 = `train_split`, 9 = `content_hash`.
                            let Some(ready_col) =
                                batch.column(0).as_any().downcast_ref::<BooleanArray>()
                            else {
                                continue;
                            };
                            let split_col = batch.column(4).as_any().downcast_ref::<UInt8Array>();
                            let hash_col = batch.column(9).as_any().downcast_ref::<UInt64Array>();

                            let mut keep = Vec::with_capacity(batch.num_rows());
                            for r in 0..batch.num_rows() {
                                if ready_col.is_null(r) || !ready_col.value(r) {
                                    continue;
                                }
                                if let (Some(want), Some(sc)) = (target_split_code, split_col) {
                                    if sc.value(r) != want {
                                        continue;
                                    }
                                }
                                if let Some(hc) = hash_col {
                                    let h = hc.value(r);
                                    if h != 0 && !seen_hashes.insert(h) {
                                        continue; // Instant exact streaming deduplication!
                                    }
                                }
                                keep.push(r as u32);
                            }

                            if keep.is_empty() {
                                continue;
                            }
                            // Drop column 0 (`is_training_ready`) so output matches `TRAINING_PROJECTION_COLS`
                            let out_indices: Vec<usize> = (1..batch.num_columns()).collect();
                            match take_batch_rows(&batch, &keep)
                                .and_then(|b| {
                                    b.project(&out_indices).map_err(|e| {
                                        Error::Cache(format!("training project error: {e}"))
                                    })
                                })
                            {
                                Ok(clean_batch) => {
                                    for sl in chunk_record_batch(&clean_batch, step) {
                                        ready_chunks.push_back(sl);
                                    }
                                }
                                Err(e) => {
                                    return Some((Err(e), (src, ready_chunks, seen_hashes)));
                                }
                            }
                        }
                        Some(Err(e)) => {
                            return Some((Err(e), (src, ready_chunks, seen_hashes)));
                        }
                        None => return None,
                    }
                }
            },
        )))
    }

    /// Computes summary metrics across pre-prepared training samples on `branch`.
    pub fn training_summary(&self, branch: Option<&str>) -> TrainingDatasetSummary {
        let Ok(guard) = self.inner.read() else {
            return TrainingDatasetSummary::default();
        };
        let bname = branch
            .map(normalize_branch_name)
            .unwrap_or_else(|| guard.active_branch.clone());
        let Some(idx) = guard.branches.get(&bname) else {
            return TrainingDatasetSummary {
                branch: bname,
                ..Default::default()
            };
        };

        let mut summary = TrainingDatasetSummary {
            branch: bname,
            ..Default::default()
        };
        let mut sum_reward = 0.0f64;
        let mut sum_weight = 0.0f64;

        for list in idx.by_hour.values() {
            for r in list {
                if !r.is_training_ready {
                    summary.rejected_count += 1;
                    continue;
                }
                summary.total_ready += 1;
                sum_reward += r.reward as f64;
                sum_weight += r.train_weight as f64;
                match r.train_split {
                    TrainSplit::Train => summary.train_count += 1,
                    TrainSplit::Validation => summary.val_count += 1,
                    TrainSplit::Test => summary.test_count += 1,
                    TrainSplit::Rejected => summary.rejected_count += 1,
                }
            }
        }
        if summary.total_ready > 0 {
            summary.mean_reward = (sum_reward / (summary.total_ready as f64)) as f32;
            summary.mean_weight = (sum_weight / (summary.total_ready as f64)) as f32;
        }
        summary
    }

    // =========================================================================
    // Async Compaction, Flush & Telemetry
    // =========================================================================

    /// Async auto-compaction on the active branch:
    /// 1. Deduplicates near-identical records within each `ContextCategory`.
    /// 2. Condenses excess low-importance older records per category into a compact `CompactedDigest`.
    /// 3. Spills evicted cold records as a standardized Arrow IPC archive into `DramPool` if attached.
    /// 4. Commits compacted hourly-partitioned chunks into `IcebergTable` (`compact_branch` / `replace`).
    pub async fn compact_async(&self) -> Result<CompactionReport> {
        let dim = self.config.embedding_dim.max(8);
        let dedup_thresh = self.config.dedup_cosine_threshold.clamp(0.5, 0.999);
        let per_cat_cap = self.config.max_records_per_category.max(2);
        let branch = self.active_branch();

        let (records_before, deduplicated, condensed, evicted_archive, kept_records) = {
            let mut guard = self
                .inner
                .write()
                .map_err(|_| Error::Cache("ArrowMemoryStore lock poisoned".to_string()))?;
            let idx = guard.branches.entry(branch.clone()).or_default();
            let all = idx.all_records_chronological();
            let before = all.len();

            let mut grouped: BTreeMap<ContextCategory, Vec<MemoryRecord>> = BTreeMap::new();
            for rec in all {
                grouped.entry(rec.category).or_default().push(rec);
            }

            let mut dedup_count = 0usize;
            let mut condensed_count = 0usize;
            let mut archived: Vec<MemoryRecord> = Vec::new();
            let mut kept_all: Vec<MemoryRecord> = Vec::new();

            for (cat, mut list) in grouped {
                // Sort highest importance + quality + newest 64-bit nanosecond timestamp first!
                list.sort_by(|a, b| {
                    (b.importance + b.quality_score * 0.25)
                        .partial_cmp(&(a.importance + a.quality_score * 0.25))
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then_with(|| b.created_at_ns.cmp(&a.created_at_ns))
                });

                // 1. Deduplicate near-identical embeddings or identical content hashes
                let mut unique: Vec<MemoryRecord> = Vec::with_capacity(list.len());
                for rec in list {
                    let is_dup = unique.iter().any(|u| {
                        (u.content_hash != 0 && u.content_hash == rec.content_hash)
                            || cosine_similarity(&u.embedding, &rec.embedding) >= dedup_thresh
                    });
                    if is_dup {
                        dedup_count += 1;
                    } else {
                        unique.push(rec);
                    }
                }

                // 2. Condense overflow per category into a single digest record + archive evicted rows
                if unique.len() > per_cat_cap {
                    let overflow = unique.split_off(per_cat_cap - 1);
                    condensed_count += overflow.len();
                    let min_evicted_ns = overflow
                        .iter()
                        .map(|r| r.created_at_ns)
                        .min()
                        .unwrap_or_else(monotonic_now_ns);
                    let max_evicted_ns = overflow
                        .iter()
                        .map(|r| r.created_at_ns)
                        .max()
                        .unwrap_or(min_evicted_ns);
                    let digest_lines: Vec<String> = overflow
                        .iter()
                        .take(12)
                        .map(|r| format!("- {}", r.summary))
                        .collect();
                    let digest_content = format!(
                        "[Compacted {} {} memories]\n{}",
                        overflow.len(),
                        cat,
                        digest_lines.join("\n")
                    );
                    let meta = VariantValue::object()
                        .with("compacted_count", overflow.len())
                        .with("min_timestamp_ns", min_evicted_ns)
                        .with("max_timestamp_ns", max_evicted_ns);
                    let digest = MemoryRecord::new_memory(
                        &digest_content,
                        Some(cat),
                        0.68,
                        Some(&self.storage_uri),
                        &branch,
                        dim,
                    )
                    .with_kind(MemoryRecordKind::CompactedDigest)
                    .with_variant(meta);

                    archived.extend(overflow);
                    unique.push(digest);
                }

                kept_all.extend(unique);
            }

            kept_all.sort_by_key(|r| r.created_at_ns);
            *idx = BranchHourlyIndex::from_records(kept_all.clone());
            guard.compactions += 1;
            (before, dedup_count, condensed_count, archived, kept_all)
        };

        let mut archived_to_dram = false;
        if !evicted_archive.is_empty() {
            if let Some(dram) = &self.dram {
                if let Ok(archive_batch) = encode_records_to_batch(&evicted_archive, dim) {
                    let schema = memory_arrow_schema(dim);
                    let archive_key = format!("arrow_archive_{}", monotonic_now_ns());
                    if dram
                        .put_arrow_batches(
                            &archive_key,
                            &schema,
                            &[archive_batch],
                            self.config.chunk_size_rows,
                            None,
                        )
                        .await
                        .is_ok()
                    {
                        archived_to_dram = true;
                    }
                }
            }

            // Record v3 Deletion Vectors in IcebergTable for deduplicated/evicted IDs, then compact!
            let evicted_ids: BTreeSet<String> =
                evicted_archive.iter().map(|r| r.id.clone()).collect();
            let _ = self.table.flush_branch(&branch).await;
            let _ = self
                .table
                .delete_by_ids(&branch, COL_ID, &evicted_ids)
                .await;
        }

        // Replace/sync compacted branch state cleanly
        self.rebuild_iceberg_branch(&branch, &kept_records).await?;
        let arrow_bytes_written = self.flush().await?;
        let records_after = kept_records.len();

        Ok(CompactionReport {
            records_before,
            records_after,
            deduplicated,
            condensed,
            archived_to_dram,
            arrow_bytes_written,
        })
    }

    async fn rebuild_iceberg_branch(&self, branch: &str, records: &[MemoryRecord]) -> Result<()> {
        let dim = self.config.embedding_dim.max(8);
        // Delete rows not in `records` via v3 Deletion Vectors + append any new digest rows + compact!
        let _ = self.table.flush_branch(branch).await?;
        let existing_batches = self
            .table
            .scan_batches(IcebergScanRequest {
                branch: branch.to_string(),
                projection: Some(vec![COL_ID]),
                ..IcebergScanRequest::default()
            })
            .await?;

        let keep_ids: BTreeSet<&str> = records.iter().map(|r| r.id.as_str()).collect();
        let mut present_ids: BTreeSet<String> = BTreeSet::new();
        let mut remove_ids: BTreeSet<String> = BTreeSet::new();
        for b in existing_batches {
            if let Some(ids) = b.column(0).as_any().downcast_ref::<StringArray>() {
                for i in 0..ids.len() {
                    let id = ids.value(i);
                    if keep_ids.contains(id) {
                        present_ids.insert(id.to_string());
                    } else {
                        remove_ids.insert(id.to_string());
                    }
                }
            }
        }
        if !remove_ids.is_empty() {
            let _ = self.table.delete_by_ids(branch, COL_ID, &remove_ids).await?;
        }
        let missing: Vec<MemoryRecord> = records
            .iter()
            .filter(|r| !present_ids.contains(&r.id))
            .cloned()
            .collect();
        if !missing.is_empty() {
            let batch = encode_records_to_batch(&missing, dim)?;
            let _ = self.table.append_batch(branch, batch).await?;
        }
        let _ = self.table.compact_branch(branch).await?;
        Ok(())
    }

    /// Flushes all pending realtime batches to hourly-partitioned chunked Apache Arrow IPC files
    /// in the backing Iceberg v3 table (and updates the standalone `.arrow` file view when opened on `.arrow`).
    pub async fn flush(&self) -> Result<u64> {
        let _ = self.table.flush_all_branches().await?;
        let branch = self.active_branch();
        let records = self.records_on_branch(&branch, None);

        let dim = self.config.embedding_dim.max(8);
        let ipc_bytes = encode_arrow_ipc_bytes_chunked(
            &records,
            dim,
            self.config.chunk_size_rows,
        )?;
        let byte_len = ipc_bytes.len() as u64;

        if self.has_compat_arrow_file {
            let stream = stream_from_bytes(ipc_bytes, &self.config.stream_batch);
            let written = self
                .storage_uri
                .write_stream(stream, &self.config.stream_batch)
                .await?;
            if let Ok(mut guard) = self.inner.write() {
                guard.last_arrow_bytes = written;
            }
            return Ok(written);
        }

        if let Ok(mut guard) = self.inner.write() {
            guard.last_arrow_bytes = byte_len;
        }
        Ok(byte_len)
    }

    /// Returns a snapshot of all records on the active branch (optionally filtered by `ContextCategory`).
    pub fn records(&self, category: Option<ContextCategory>) -> Vec<MemoryRecord> {
        self.records_on_branch(&self.active_branch(), category)
    }

    /// Returns a snapshot of all records on `branch` (optionally filtered by `ContextCategory`).
    pub fn records_on_branch(
        &self,
        branch: &str,
        category: Option<ContextCategory>,
    ) -> Vec<MemoryRecord> {
        let Ok(guard) = self.inner.read() else {
            return Vec::new();
        };
        let bname = normalize_branch_name(branch);
        let Some(idx) = guard.branches.get(&bname) else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(idx.total_records);
        for list in idx.by_hour.values() {
            for r in list {
                if category.map(|c| r.category == c).unwrap_or(true) {
                    out.push(r.clone());
                }
            }
        }
        out
    }

    /// Returns rich live telemetry across hourly partitions, Iceberg v3 branches/snapshots,
    /// history audit records, and pre-prepared training records.
    pub fn stats(&self) -> ArrowMemoryStats {
        let table_stats = self.table.stats();
        let Ok(guard) = self.inner.read() else {
            return ArrowMemoryStats::default();
        };
        let active = guard.active_branch.clone();
        let mut by_category: BTreeMap<String, usize> = BTreeMap::new();
        let mut by_hour: BTreeMap<String, usize> = BTreeMap::new();
        let mut total_tokens = 0u64;
        let mut total_records = 0usize;
        let mut audit_records = 0usize;
        let mut training_ready_records = 0usize;
        let mut hour_partitions = 0usize;

        if let Some(idx) = guard.branches.get(&active) {
            hour_partitions = idx.by_hour.len();
            for (&h, list) in &idx.by_hour {
                if !list.is_empty() {
                    by_hour.insert(
                        crate::iceberg::hour_bucket_from_epoch_hour(h),
                        list.len(),
                    );
                }
                for r in list {
                    total_records += 1;
                    *by_category.entry(r.category.to_string()).or_insert(0) += 1;
                    total_tokens += r.token_count as u64;
                    if r.record_kind.is_audit_event() {
                        audit_records += 1;
                    }
                    if r.is_training_ready {
                        training_ready_records += 1;
                    }
                }
            }
        }

        let mut branch_names: Vec<String> = table_stats
            .branches
            .into_iter()
            .map(|(b, _)| b)
            .collect();
        for b in guard.branches.keys() {
            if !branch_names.contains(b) {
                branch_names.push(b.clone());
            }
        }

        ArrowMemoryStats {
            storage_uri: self.storage_uri.to_string(),
            iceberg_uri: self.iceberg_uri.to_string(),
            active_branch: active,
            branches: branch_names,
            hour_partitions,
            iceberg_snapshots: table_stats.snapshot_count,
            total_records,
            audit_records,
            training_ready_records,
            total_tokens,
            by_category,
            by_hour,
            compactions: guard.compactions,
            last_arrow_bytes: guard.last_arrow_bytes,
        }
    }
}

// =============================================================================
// URL / Table Resolution & Sync Hydration Helpers
// =============================================================================

fn resolve_table_urls(storage_uri: &URI) -> Result<(URL, IcebergUri, String, bool)> {
    if let Some(ice) = storage_uri.as_iceberg() {
        let root = ice.resolve_storage_url()?;
        let branch = ice.branch();
        return Ok((root, ice.clone(), branch, false));
    }

    let base_url = storage_uri.to_url()?;
    let is_arrow_file = base_url
        .extension()
        .map(|ext| ext.eq_ignore_ascii_case("arrow"))
        .unwrap_or(false);

    let table_url = if is_arrow_file {
        base_url.clone().with_extension(Some("iceberg"))?
    } else {
        base_url
    };
    let branch = storage_uri
        .query_param("branch")
        .map(normalize_branch_name)
        .unwrap_or_else(|| MAIN_BRANCH.to_string());
    let ice_uri = IcebergUri::from_table_url(&table_url, Some(&branch))?;
    Ok((table_url, ice_uri, branch, is_arrow_file))
}

/// Synchronously reads committed local/RAM Iceberg data files + deletion vectors for `branch`
/// during `Runtime::build` / `open_sync` (no tokio block_on needed!).
fn hydrate_branch_records_sync(
    table: &IcebergTable,
    branch: &str,
    snapshot_id: i64,
    dim: usize,
) -> Vec<MemoryRecord> {
    let mut out = Vec::new();
    let root = table.root_url();

    if snapshot_id > 0 {
        let meta = table.metadata();
        if let Some(snap) = meta.snapshot(snapshot_id) {
            if let Some(ml_bytes) = read_url_bytes_sync(root, &snap.manifest_list) {
                if let Ok(mlist) =
                    serde_json::from_slice::<crate::iceberg::IcebergManifestList>(&ml_bytes)
                {
                    let mut data_files = Vec::new();
                    let mut dvs = std::collections::HashMap::new();
                    for mle in mlist.manifests {
                        if let Some(m_bytes) = read_url_bytes_sync(root, &mle.manifest_path) {
                            if let Ok(man) =
                                serde_json::from_slice::<crate::iceberg::IcebergManifest>(&m_bytes)
                            {
                                for entry in man.entries {
                                    if entry.status == crate::iceberg::ManifestEntryStatus::Deleted
                                    {
                                        continue;
                                    }
                                    match entry.data_file.content {
                                        crate::iceberg::DataFileContent::Data => {
                                            data_files.push(entry.data_file);
                                        }
                                        crate::iceberg::DataFileContent::DeletionVector => {
                                            if let Some(ref_p) =
                                                entry.data_file.referenced_data_file
                                            {
                                                if let Some(dv_raw) =
                                                    read_url_bytes_sync(root, &entry.data_file.file_path)
                                                {
                                                    let mapped = MappedBytes::Owned(
                                                        bytes::Bytes::from(dv_raw),
                                                    );
                                                    if let Ok(dv) =
                                                        crate::iceberg::DeletionVector::decode_arrow_bytes(
                                                            &mapped,
                                                        )
                                                    {
                                                        dvs.insert(ref_p, dv);
                                                    }
                                                }
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                    }

                    for df in data_files {
                        if let Some(raw) = read_url_bytes_sync(root, &df.file_path) {
                            let mapped = MappedBytes::Owned(bytes::Bytes::from(raw));
                            if let Ok(batches) = decode_mapped_arrow_batches(&mapped, None) {
                                let dv_opt = dvs.get(&df.file_path);
                                let mut offset = 0u32;
                                for b in batches {
                                    let nrows = b.num_rows() as u32;
                                    if let Ok(recs) = decode_record_batch(&b, dim) {
                                        for (i, r) in recs.into_iter().enumerate() {
                                            let pos = offset + (i as u32);
                                            if !dv_opt.map(|d| d.is_deleted(pos)).unwrap_or(false) {
                                                out.push(r);
                                            }
                                        }
                                    }
                                    offset += nrows;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // Also include any recovered WAL rows on local disk for `branch`
    if let Some(wal_raw) = read_url_bytes_sync(root, &format!("wal/{branch}.wal.arrow")) {
        let mapped = MappedBytes::Owned(bytes::Bytes::from(wal_raw));
        if let Ok(batches) = decode_mapped_arrow_batches(&mapped, None) {
            for b in batches {
                if let Ok(recs) = decode_record_batch(&b, dim) {
                    out.extend(recs);
                }
            }
        }
    }

    out.sort_by_key(|r| r.created_at_ns);
    out
}

fn read_url_bytes_sync(root: &URL, rel: &str) -> Option<Vec<u8>> {
    let joined = root.join(rel).ok()?;
    if let Some(lrl) = joined.as_lrl() {
        let path = lrl.to_path().ok()?;
        return std::fs::read(path).ok();
    }
    if let Some(mrl) = joined.as_mrl() {
        return mrl.read_shared().map(|arc| (*arc).clone());
    }
    None
}

// =============================================================================
// Standardized Apache Arrow IPC v2 Encoding & Backward-Compatible Decoding
// =============================================================================

/// Encodes `MemoryRecord` rows into a typed 34-column Apache Arrow `RecordBatch`
/// with 64-bit UTC nanosecond timestamps (`TimestampNanosecondArray`).
pub fn encode_records_to_batch(
    records: &[MemoryRecord],
    embedding_dim: usize,
) -> Result<RecordBatch> {
    let dim = embedding_dim.max(8);
    let schema = memory_arrow_schema(dim);
    let n = records.len();

    let ids: Vec<&str> = records.iter().map(|r| r.id.as_str()).collect();
    let row_ids: Vec<u64> = records.iter().map(|r| r.row_id).collect();
    let seqs: Vec<u64> = records.iter().map(|r| r.sequence_number).collect();
    let branches: Vec<&str> = records.iter().map(|r| r.branch.as_str()).collect();
    let kinds: Vec<u8> = records.iter().map(|r| r.record_kind.to_code()).collect();
    let cats: Vec<u8> = records.iter().map(|r| r.category.to_code()).collect();
    let hours: Vec<i32> = records.iter().map(|r| r.partition_hour).collect();
    let created: Vec<i64> = records.iter().map(|r| r.created_at_ns).collect();
    let updated: Vec<i64> = records.iter().map(|r| r.updated_at_ns).collect();
    let accessed: Vec<i64> = records.iter().map(|r| r.last_accessed_at_ns).collect();
    let agents: Vec<&str> = records.iter().map(|r| r.agent_uri.as_str()).collect();
    let models: Vec<&str> = records.iter().map(|r| r.model_id.as_str()).collect();
    let turns: Vec<&str> = records.iter().map(|r| r.turn_id.as_str()).collect();
    let importances: Vec<f32> = records.iter().map(|r| r.importance).collect();
    let qualities: Vec<f32> = records.iter().map(|r| r.quality_score).collect();
    let latencies: Vec<u32> = records.iter().map(|r| r.latency_ms).collect();
    let accesses: Vec<u32> = records.iter().map(|r| r.access_count).collect();
    let p_tokens: Vec<u32> = records.iter().map(|r| r.prompt_tokens).collect();
    let c_tokens: Vec<u32> = records.iter().map(|r| r.completion_tokens).collect();
    let t_tokens: Vec<u32> = records.iter().map(|r| r.token_count).collect();
    let summaries: Vec<&str> = records.iter().map(|r| r.summary.as_str()).collect();
    let contents: Vec<&str> = records.iter().map(|r| r.content.as_str()).collect();
    let sources: Vec<&str> = records.iter().map(|r| r.source_uri.as_str()).collect();
    let mimes: Vec<&str> = records.iter().map(|r| r.side_mime.as_str()).collect();

    let mut side_builder = BinaryBuilder::with_capacity(n, n * 16);
    let mut variant_builder = BinaryBuilder::with_capacity(n, n * 24);
    let mut ready_builder = BooleanBuilder::with_capacity(n);
    let mut emb_builder =
        FixedSizeListBuilder::with_capacity(Float32Builder::with_capacity(n * dim), dim as i32, n);

    for rec in records {
        side_builder.append_value(&rec.side_data);
        let vbytes = rec.variant_meta.encode_binary();
        variant_builder.append_value(&vbytes);
        ready_builder.append_value(rec.is_training_ready);
        for i in 0..dim {
            let val = rec.embedding.get(i).copied().unwrap_or(0.0);
            emb_builder.values().append_value(val);
        }
        emb_builder.append(true);
    }

    let splits: Vec<u8> = records.iter().map(|r| r.train_split.to_code()).collect();
    let weights: Vec<f32> = records.iter().map(|r| r.train_weight).collect();
    let rewards: Vec<f32> = records.iter().map(|r| r.reward).collect();
    let instructions: Vec<&str> = records.iter().map(|r| r.instruction_text.as_str()).collect();
    let responses: Vec<&str> = records.iter().map(|r| r.response_text.as_str()).collect();
    let hashes: Vec<u64> = records.iter().map(|r| r.content_hash).collect();

    let utc: Arc<str> = Arc::from("UTC");
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(StringArray::from(ids)),
            Arc::new(UInt64Array::from(row_ids)),
            Arc::new(UInt64Array::from(seqs)),
            Arc::new(StringArray::from(branches)),
            Arc::new(UInt8Array::from(kinds)),
            Arc::new(UInt8Array::from(cats)),
            Arc::new(Int32Array::from(hours)),
            Arc::new(TimestampNanosecondArray::from(created).with_timezone(Arc::clone(&utc))),
            Arc::new(TimestampNanosecondArray::from(updated).with_timezone(Arc::clone(&utc))),
            Arc::new(TimestampNanosecondArray::from(accessed).with_timezone(utc)),
            Arc::new(StringArray::from(agents)),
            Arc::new(StringArray::from(models)),
            Arc::new(StringArray::from(turns)),
            Arc::new(Float32Array::from(importances)),
            Arc::new(Float32Array::from(qualities)),
            Arc::new(UInt32Array::from(latencies)),
            Arc::new(UInt32Array::from(accesses)),
            Arc::new(UInt32Array::from(p_tokens)),
            Arc::new(UInt32Array::from(c_tokens)),
            Arc::new(UInt32Array::from(t_tokens)),
            Arc::new(StringArray::from(summaries)),
            Arc::new(StringArray::from(contents)),
            Arc::new(StringArray::from(sources)),
            Arc::new(StringArray::from(mimes)),
            Arc::new(side_builder.finish()),
            Arc::new(variant_builder.finish()),
            Arc::new(ready_builder.finish()),
            Arc::new(UInt8Array::from(splits)),
            Arc::new(Float32Array::from(weights)),
            Arc::new(Float32Array::from(rewards)),
            Arc::new(StringArray::from(instructions)),
            Arc::new(StringArray::from(responses)),
            Arc::new(UInt64Array::from(hashes)),
            Arc::new(emb_builder.finish()),
        ],
    )
    .map_err(|e| Error::Cache(format!("Arrow v2 RecordBatch build error: {e}")))
}

/// Encodes `MemoryRecord` rows into chunked Apache Arrow IPC File bytes (`chunk_rows` per `RecordBatch`).
pub fn encode_arrow_ipc_bytes_chunked(
    records: &[MemoryRecord],
    embedding_dim: usize,
    chunk_rows: usize,
) -> Result<Vec<u8>> {
    let dim = embedding_dim.max(8);
    let schema = memory_arrow_schema(dim);
    let batch = encode_records_to_batch(records, dim)?;
    encode_batches_arrow_file(&schema, &[batch], chunk_rows.max(1))
}

/// Encodes `MemoryRecord` rows into standard chunked Apache Arrow IPC File bytes (default `128` rows/chunk).
pub fn encode_arrow_ipc_bytes(records: &[MemoryRecord], embedding_dim: usize) -> Result<Vec<u8>> {
    encode_arrow_ipc_bytes_chunked(records, embedding_dim, 128)
}

/// Decodes standard Apache Arrow IPC File bytes (supporting BOTH 34-column v2 and legacy 10-column v1!)
/// back into `MemoryRecord` rows.
pub fn decode_arrow_ipc_bytes(bytes: &[u8], expected_dim: usize) -> Result<Vec<MemoryRecord>> {
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    let reader = FileReader::try_new(Cursor::new(bytes), None)
        .map_err(|e| Error::Cache(format!("Arrow IPC reader error: {e}")))?;

    let mut out = Vec::new();
    for batch_res in reader {
        let batch = batch_res.map_err(|e| Error::Cache(format!("Arrow IPC batch error: {e}")))?;
        out.extend(decode_record_batch(&batch, expected_dim)?);
    }
    Ok(out)
}

fn extract_ts_ns_column(batch: &RecordBatch, idx: usize, name: &str) -> Result<Vec<i64>> {
    let col = batch.column(idx);
    let n = batch.num_rows();
    if let Some(ns_arr) = col.as_any().downcast_ref::<TimestampNanosecondArray>() {
        return Ok((0..n).map(|r| ns_arr.value(r)).collect());
    }
    if let Some(us_arr) = col.as_any().downcast_ref::<TimestampMicrosecondArray>() {
        return Ok((0..n)
            .map(|r| us_arr.value(r).saturating_mul(1_000))
            .collect());
    }
    if let Some(i64_arr) = col.as_any().downcast_ref::<Int64Array>() {
        return Ok((0..n)
            .map(|r| normalize_to_nanos(i64_arr.value(r)))
            .collect());
    }
    Err(Error::Cache(format!(
        "invalid Arrow Timestamp column '{name}' (expected Nanosecond or legacy Microsecond)"
    )))
}

/// Decodes a single Arrow `RecordBatch` (34-column v2 nanosecond/microsecond OR legacy 10-column v1)
/// into `MemoryRecord`s.
pub fn decode_record_batch(batch: &RecordBatch, expected_dim: usize) -> Result<Vec<MemoryRecord>> {
    if batch.num_rows() == 0 {
        return Ok(Vec::new());
    }
    if batch.num_columns() < 34 {
        return decode_legacy_v1_batch(batch, expected_dim);
    }

    let down_str = |idx: usize, name: &str| -> Result<&StringArray> {
        batch
            .column(idx)
            .as_any()
            .downcast_ref::<StringArray>()
            .ok_or_else(|| Error::Cache(format!("invalid Arrow String column '{name}'")))
    };
    let down_u64 = |idx: usize, name: &str| -> Result<&UInt64Array> {
        batch
            .column(idx)
            .as_any()
            .downcast_ref::<UInt64Array>()
            .ok_or_else(|| Error::Cache(format!("invalid Arrow UInt64 column '{name}'")))
    };
    let down_u32 = |idx: usize, name: &str| -> Result<&UInt32Array> {
        batch
            .column(idx)
            .as_any()
            .downcast_ref::<UInt32Array>()
            .ok_or_else(|| Error::Cache(format!("invalid Arrow UInt32 column '{name}'")))
    };
    let down_u8 = |idx: usize, name: &str| -> Result<&UInt8Array> {
        batch
            .column(idx)
            .as_any()
            .downcast_ref::<UInt8Array>()
            .ok_or_else(|| Error::Cache(format!("invalid Arrow UInt8 column '{name}'")))
    };
    let down_f32 = |idx: usize, name: &str| -> Result<&Float32Array> {
        batch
            .column(idx)
            .as_any()
            .downcast_ref::<Float32Array>()
            .ok_or_else(|| Error::Cache(format!("invalid Arrow Float32 column '{name}'")))
    };
    let down_bin = |idx: usize, name: &str| -> Result<&BinaryArray> {
        batch
            .column(idx)
            .as_any()
            .downcast_ref::<BinaryArray>()
            .ok_or_else(|| Error::Cache(format!("invalid Arrow Binary column '{name}'")))
    };

    let ids = down_str(COL_ID, "id")?;
    let row_ids = down_u64(COL_ROW_ID, "row_id")?;
    let seqs = down_u64(COL_SEQUENCE_NUMBER, "sequence_number")?;
    let branches = down_str(COL_BRANCH, "branch")?;
    let kinds = down_u8(COL_RECORD_KIND, "record_kind")?;
    let cats = down_u8(COL_CATEGORY, "category")?;
    let hours = batch
        .column(COL_PARTITION_HOUR)
        .as_any()
        .downcast_ref::<Int32Array>()
        .ok_or_else(|| Error::Cache("invalid Arrow Int32 column 'partition_hour'".to_string()))?;
    let created = extract_ts_ns_column(batch, COL_CREATED_AT_NS, "created_at_ns")?;
    let updated = extract_ts_ns_column(batch, COL_UPDATED_AT_NS, "updated_at_ns")?;
    let accessed = extract_ts_ns_column(batch, COL_LAST_ACCESSED_AT_NS, "last_accessed_at_ns")?;
    let agents = down_str(COL_AGENT_URI, "agent_uri")?;
    let models = down_str(COL_MODEL_ID, "model_id")?;
    let turns = down_str(COL_TURN_ID, "turn_id")?;
    let importances = down_f32(COL_IMPORTANCE, "importance")?;
    let qualities = down_f32(COL_QUALITY_SCORE, "quality_score")?;
    let latencies = down_u32(COL_LATENCY_MS, "latency_ms")?;
    let accesses = down_u32(COL_ACCESS_COUNT, "access_count")?;
    let p_tokens = down_u32(COL_PROMPT_TOKENS, "prompt_tokens")?;
    let c_tokens = down_u32(COL_COMPLETION_TOKENS, "completion_tokens")?;
    let t_tokens = down_u32(COL_TOKEN_COUNT, "token_count")?;
    let summaries = down_str(COL_SUMMARY, "summary")?;
    let contents = down_str(COL_CONTENT, "content")?;
    let sources = down_str(COL_SOURCE_URI, "source_uri")?;
    let mimes = down_str(COL_SIDE_MIME, "side_mime")?;
    let sides = down_bin(COL_SIDE_DATA, "side_data")?;
    let variants = down_bin(COL_VARIANT_META, "variant_meta")?;
    let readies = batch
        .column(COL_IS_TRAINING_READY)
        .as_any()
        .downcast_ref::<BooleanArray>()
        .ok_or_else(|| Error::Cache("invalid Arrow Boolean column 'is_training_ready'".to_string()))?;
    let splits = down_u8(COL_TRAIN_SPLIT, "train_split")?;
    let weights = down_f32(COL_TRAIN_WEIGHT, "train_weight")?;
    let rewards = down_f32(COL_REWARD, "reward")?;
    let instructions = down_str(COL_INSTRUCTION_TEXT, "instruction_text")?;
    let responses = down_str(COL_RESPONSE_TEXT, "response_text")?;
    let hashes = down_u64(COL_CONTENT_HASH, "content_hash")?;
    let embs = batch
        .column(COL_EMBEDDING)
        .as_any()
        .downcast_ref::<FixedSizeListArray>()
        .ok_or_else(|| Error::Cache("invalid Arrow FixedSizeList column 'embedding'".to_string()))?;

    let mut out = Vec::with_capacity(batch.num_rows());
    for row in 0..batch.num_rows() {
        let list_val = embs.value(row);
        let floats = list_val.as_any().downcast_ref::<Float32Array>();
        let mut embedding = Vec::with_capacity(expected_dim);
        if let Some(arr) = floats {
            embedding.extend_from_slice(arr.values());
        }
        let created_ns = created[row];
        out.push(MemoryRecord {
            id: ids.value(row).to_string(),
            row_id: row_ids.value(row),
            sequence_number: seqs.value(row),
            branch: branches.value(row).to_string(),
            record_kind: MemoryRecordKind::from_code(kinds.value(row)),
            category: ContextCategory::from_code(cats.value(row)),
            partition_hour: hours.value(row),
            created_at_ns: created_ns,
            updated_at_ns: updated[row],
            last_accessed_at_ns: accessed[row],
            timestamp_ms: created_ns / NANOS_PER_MILLI,
            agent_uri: agents.value(row).to_string(),
            model_id: models.value(row).to_string(),
            turn_id: turns.value(row).to_string(),
            importance: importances.value(row),
            quality_score: qualities.value(row),
            latency_ms: latencies.value(row),
            access_count: accesses.value(row),
            prompt_tokens: p_tokens.value(row),
            completion_tokens: c_tokens.value(row),
            token_count: t_tokens.value(row),
            summary: summaries.value(row).to_string(),
            content: contents.value(row).to_string(),
            source_uri: sources.value(row).to_string(),
            side_mime: mimes.value(row).to_string(),
            side_data: sides.value(row).to_vec(),
            variant_meta: VariantValue::decode_binary(variants.value(row)),
            is_training_ready: !readies.is_null(row) && readies.value(row),
            train_split: TrainSplit::from_code(splits.value(row)),
            train_weight: weights.value(row),
            reward: rewards.value(row),
            instruction_text: instructions.value(row).to_string(),
            response_text: responses.value(row).to_string(),
            content_hash: hashes.value(row),
            embedding,
        });
    }
    Ok(out)
}

fn decode_legacy_v1_batch(batch: &RecordBatch, expected_dim: usize) -> Result<Vec<MemoryRecord>> {
    let ids = batch
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .ok_or_else(|| Error::Cache("invalid Arrow v1 column 'id'".to_string()))?;
    let cats = batch
        .column(1)
        .as_any()
        .downcast_ref::<StringArray>()
        .ok_or_else(|| Error::Cache("invalid Arrow v1 column 'category'".to_string()))?;
    let timestamps = batch
        .column(2)
        .as_any()
        .downcast_ref::<Int64Array>()
        .ok_or_else(|| Error::Cache("invalid Arrow v1 column 'timestamp_ms'".to_string()))?;
    let importances = batch
        .column(3)
        .as_any()
        .downcast_ref::<Float32Array>()
        .ok_or_else(|| Error::Cache("invalid Arrow v1 column 'importance'".to_string()))?;
    let accesses = batch
        .column(4)
        .as_any()
        .downcast_ref::<UInt32Array>()
        .ok_or_else(|| Error::Cache("invalid Arrow v1 column 'access_count'".to_string()))?;
    let tokens = batch
        .column(5)
        .as_any()
        .downcast_ref::<UInt32Array>()
        .ok_or_else(|| Error::Cache("invalid Arrow v1 column 'token_count'".to_string()))?;
    let summaries = batch
        .column(6)
        .as_any()
        .downcast_ref::<StringArray>()
        .ok_or_else(|| Error::Cache("invalid Arrow v1 column 'summary'".to_string()))?;
    let contents = batch
        .column(7)
        .as_any()
        .downcast_ref::<StringArray>()
        .ok_or_else(|| Error::Cache("invalid Arrow v1 column 'content'".to_string()))?;
    let sources = batch
        .column(8)
        .as_any()
        .downcast_ref::<StringArray>()
        .ok_or_else(|| Error::Cache("invalid Arrow v1 column 'source_uri'".to_string()))?;
    let embs = batch
        .column(9)
        .as_any()
        .downcast_ref::<FixedSizeListArray>()
        .ok_or_else(|| Error::Cache("invalid Arrow v1 column 'embedding'".to_string()))?;

    let mut out = Vec::with_capacity(batch.num_rows());
    for row in 0..batch.num_rows() {
        let cat = cats.value(row).parse::<ContextCategory>().unwrap_or_default();
        let list_val = embs.value(row);
        let floats = list_val.as_any().downcast_ref::<Float32Array>();
        let mut embedding = Vec::with_capacity(expected_dim);
        if let Some(arr) = floats {
            embedding.extend_from_slice(arr.values());
        }
        let ts_ms = timestamps.value(row);
        let ts_ns = ts_ms.saturating_mul(NANOS_PER_MILLI);
        let content = contents.value(row);
        let chash = fnv1a_64(content.as_bytes());
        let (instr, resp) = extract_instruction_and_response(content);
        let ready = !content.is_empty();
        out.push(MemoryRecord {
            id: ids.value(row).to_string(),
            row_id: 0,
            sequence_number: 0,
            branch: MAIN_BRANCH.to_string(),
            record_kind: if content.starts_with("CORRECTION:") {
                MemoryRecordKind::Correction
            } else {
                MemoryRecordKind::Memory
            },
            category: cat,
            partition_hour: epoch_hour_from_nanos(ts_ns),
            created_at_ns: ts_ns,
            updated_at_ns: ts_ns,
            last_accessed_at_ns: ts_ns,
            timestamp_ms: ts_ms,
            agent_uri: String::new(),
            model_id: String::new(),
            turn_id: String::new(),
            importance: importances.value(row),
            quality_score: 0.85,
            latency_ms: 0,
            access_count: accesses.value(row),
            prompt_tokens: 0,
            completion_tokens: 0,
            token_count: tokens.value(row),
            summary: summaries.value(row).to_string(),
            content: content.to_string(),
            source_uri: sources.value(row).to_string(),
            side_mime: String::new(),
            side_data: Vec::new(),
            variant_meta: VariantValue::Null,
            is_training_ready: ready,
            train_split: TrainSplit::from_hash(chash, ready),
            train_weight: importances.value(row).clamp(0.05, 1.5),
            reward: 0.85,
            instruction_text: instr,
            response_text: resp,
            content_hash: chash,
            embedding,
        });
    }
    Ok(out)
}

fn extract_instruction_and_response(text: &str) -> (String, String) {
    if let Some(rest) = text.strip_prefix("User:") {
        if let Some((u, a)) = rest.split_once("| Assistant:") {
            return (u.trim().to_string(), a.trim().to_string());
        }
    }
    if let Some(rest) = text.strip_prefix("CORRECTION:") {
        if let Some((before, after)) = rest.split_once("-> use='") {
            let topic_flaw = before.trim();
            let fix = after.trim_end_matches('\'').trim();
            return (topic_flaw.to_string(), fix.to_string());
        }
    }
    (String::new(), text.trim().to_string())
}

fn summarize_snippet(text: &str, max_chars: usize) -> String {
    let compact: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.chars().count() <= max_chars {
        compact
    } else {
        let mut s: String = compact.chars().take(max_chars.saturating_sub(3)).collect();
        s.push_str("...");
        s
    }
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}
