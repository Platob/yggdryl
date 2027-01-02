//! Managed tiered memory (`DramPool` with GPU/RAM/CPU/Disk auto-spilling, mmap & GC),
//! single-authority capacity `MemoryLedger` + `MemoryLimits`, and Apache Arrow IPC columnar
//! categorized context memory (`ArrowMemoryStore`), rooted under `$HOME/.cache/yggdryl/{ai,dram,agents}`.

pub mod arrow_store;
pub mod dram;
pub mod ledger;
pub mod variant;

use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

pub use arrow_store::{
    ArrowMemoryConfig, ArrowMemoryStats, ArrowMemoryStore, CompactionReport, MemoryQuery,
    MemoryRecord, MemoryRecordKind, MemoryRecordStream, TrainSplit, TrainingDatasetSummary,
    decode_arrow_ipc_bytes, encode_arrow_ipc_bytes, encode_records_to_batch, memory_arrow_schema,
};
pub use dram::{
    DefragReport, DramConfig, DramPool, DramStats, GcReport, MemoryTier, YGGDRAM_REMOTE_MAGIC,
    decode_remote_spill_frame, encode_remote_spill_frame,
};
pub use ledger::{
    AdmissionOutcome, AdmissionRequest, AdmittedReservation, CacheCategory, CommittedCategory,
    LedgerEntry, LedgerEntryKind, MemoryLedger, MemoryLimits,
};
pub use variant::{
    ARROW_VARIANT_EXT_NAME, ICEBERG_FIELD_ID_META_KEY, ICEBERG_TYPE_META_KEY, RecordBatchStream,
    VariantValue, arrow_batches_to_byte_stream, byte_stream_to_arrow_batches, chunk_record_batch,
    decode_mapped_arrow_batches, encode_batches_arrow_file, read_uri_arrow_stream,
    variant_arrow_field,
};

/// Default dense embedding dimension for fast local Arrow IPC similarity & deduplication.
pub const DEFAULT_EMBEDDING_DIM: usize = 64;

/// Returns the home-rooted Yggdryl cache root (`$HOME/.cache/yggdryl` or `YGGDRYL_HOME_CACHE`).
pub fn yggdryl_home_cache_root() -> PathBuf {
    if let Ok(custom) = std::env::var("YGGDRYL_HOME_CACHE") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    crate::error::platform_home_dir()
        .or_else(crate::error::platform_cache_dir)
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".cache")
        .join("yggdryl")
}

/// Returns the home-rooted AI memory & self-improvement directory (`.cache/yggdryl/ai`).
pub fn yggdryl_ai_dir() -> PathBuf {
    yggdryl_home_cache_root().join("ai")
}

/// Returns the home-rooted unified Agent storage root (`.cache/yggdryl/agents`).
pub fn yggdryl_agents_dir() -> PathBuf {
    yggdryl_home_cache_root().join("agents")
}

/// Returns the home-rooted spilled disk-DRAM directory (`.cache/yggdryl/dram`).
pub fn yggdryl_dram_dir() -> PathBuf {
    yggdryl_home_cache_root().join("dram")
}

/// Semantic context category used for Arrow IPC memory partitioning and Mixture-of-Experts routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ContextCategory {
    /// Programming, Rust/Python/TS/SQL, debugging, refactoring, architecture.
    Coding,
    /// Multi-step logic, planning, tradeoffs, proofs, debugging root causes.
    Reasoning,
    /// Arithmetic, linear algebra, statistics, quantization math, tensor shapes.
    Math,
    /// Shell commands, hardware profiling, caching, AWS/cloud, filesystems, DevOps.
    SystemOps,
    /// Factual lookups, definitions, concepts, summaries.
    Knowledge,
    /// General dialogue, greetings, short Q&A.
    #[default]
    Conversation,
    /// Model refinement, weight shrinking, self-evaluation, memory compaction, MoE tuning.
    SelfImprovement,
}

impl ContextCategory {
    /// All canonical context categories in deterministic order.
    pub fn all() -> &'static [Self] {
        &[
            Self::Coding,
            Self::Reasoning,
            Self::Math,
            Self::SystemOps,
            Self::Knowledge,
            Self::Conversation,
            Self::SelfImprovement,
        ]
    }

    /// Canonical snake_case label.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Coding => "coding",
            Self::Reasoning => "reasoning",
            Self::Math => "math",
            Self::SystemOps => "system_ops",
            Self::Knowledge => "knowledge",
            Self::Conversation => "conversation",
            Self::SelfImprovement => "self_improvement",
        }
    }

    /// Compact single-byte `UInt8` Arrow column encoding (`0..=6`).
    pub const fn to_code(self) -> u8 {
        match self {
            Self::Coding => 0,
            Self::Reasoning => 1,
            Self::Math => 2,
            Self::SystemOps => 3,
            Self::Knowledge => 4,
            Self::Conversation => 5,
            Self::SelfImprovement => 6,
        }
    }

    /// Decodes a compact `UInt8` Arrow column code back into `ContextCategory`.
    pub const fn from_code(code: u8) -> Self {
        match code {
            0 => Self::Coding,
            1 => Self::Reasoning,
            2 => Self::Math,
            3 => Self::SystemOps,
            4 => Self::Knowledge,
            6 => Self::SelfImprovement,
            _ => Self::Conversation,
        }
    }
}

impl fmt::Display for ContextCategory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

impl FromStr for ContextCategory {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        let norm = s.trim().to_ascii_lowercase().replace(['-', ' '], "_");
        match norm.as_str() {
            "coding" | "code" | "dev" | "programming" | "rust" => Ok(Self::Coding),
            "reasoning" | "logic" | "plan" | "planning" | "analysis" => Ok(Self::Reasoning),
            "math" | "calc" | "arithmetic" | "algebra" | "tensor" => Ok(Self::Math),
            "system_ops" | "system" | "ops" | "sys" | "infra" | "aws" | "cli" => {
                Ok(Self::SystemOps)
            }
            "knowledge" | "facts" | "qa" | "docs" => Ok(Self::Knowledge),
            "self_improvement" | "improve" | "refine" | "training" | "moe" => {
                Ok(Self::SelfImprovement)
            }
            "" | "conversation" | "chat" | "general" => Ok(Self::Conversation),
            other => Err(format!("unknown context category: '{other}'")),
        }
    }
}

/// Fast zero-dependency semantic classifier assigning any prompt or memory record
/// to its optimal `ContextCategory` for Arrow IPC partitioning and MoE expert dispatch.
pub fn classify_context(text: &str) -> ContextCategory {
    let lower = text.to_ascii_lowercase();

    let score = |keywords: &[&str]| -> usize {
        keywords.iter().filter(|kw| lower.contains(*kw)).count()
    };

    let candidates = [
        (
            ContextCategory::SelfImprovement,
            score(&[
                "self-improv",
                "self improv",
                "refine model",
                "shrink",
                "quantiz",
                "prune",
                "mixture of expert",
                "moe",
                "compact memory",
                "rewrite vector",
                "distill",
            ]),
        ),
        (
            ContextCategory::Coding,
            score(&[
                "fn ",
                "struct ",
                "impl ",
                "trait ",
                "async ",
                "cargo",
                "rust",
                "python",
                "compile",
                "refactor",
                "bug",
                "function",
                "class ",
                "sql",
                "json",
                "code",
                "api",
            ]),
        ),
        (
            ContextCategory::Math,
            score(&[
                "calculate",
                "equation",
                "matrix",
                "vector",
                "derivative",
                "integral",
                "probability",
                "cosine",
                "sum ",
                "multiply",
                "sqrt",
                "math",
                " + ",
                " * ",
                " / ",
            ]),
        ),
        (
            ContextCategory::SystemOps,
            score(&[
                "aws",
                "s3://",
                "arn:",
                "docker",
                "linux",
                "windows",
                "ram",
                "vram",
                "gpu",
                "cpu",
                "mmap",
                "disk",
                "cache",
                "dram",
                "shell",
                "filesystem",
            ]),
        ),
        (
            ContextCategory::Reasoning,
            score(&[
                "why ",
                "compare",
                "tradeoff",
                "trade-off",
                "architecture",
                "design",
                "analyze",
                "step by step",
                "strategy",
                "plan",
                "prove",
            ]),
        ),
        (
            ContextCategory::Knowledge,
            score(&[
                "what is",
                "define ",
                "explain ",
                "history of",
                "capital of",
                "who is",
                "overview",
                "summary",
            ]),
        ),
    ];

    candidates
        .into_iter()
        .filter(|(_, s)| *s > 0)
        .max_by_key(|(_, s)| *s)
        .map(|(cat, _)| cat)
        .unwrap_or(ContextCategory::Conversation)
}

/// Computes a fast, deterministic L2-normalized feature-hashing embedding vector of length `dim`
/// using character trigrams and word tokens for local Arrow IPC similarity search & deduplication.
pub fn embed_text(text: &str, dim: usize) -> Vec<f32> {
    let d = dim.max(8);
    let mut vec = vec![0.0f32; d];
    let lower = text.to_ascii_lowercase();

    for word in lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
    {
        let h = fnv1a_hash(word.as_bytes());
        let idx = (h as usize) % d;
        let sign = if (h >> 63) == 0 { 1.0 } else { -1.0 };
        vec[idx] += sign * 2.0;

        let bytes = word.as_bytes();
        if bytes.len() >= 3 {
            for win in bytes.windows(3) {
                let gh = fnv1a_hash(win);
                let gidx = (gh as usize) % d;
                let gsign = if (gh >> 63) == 0 { 1.0 } else { -1.0 };
                vec[gidx] += gsign * 0.5;
            }
        }
    }

    let norm = vec.iter().map(|v| v * v).sum::<f32>().sqrt();
    if norm > 1e-8 {
        for v in &mut vec {
            *v /= norm;
        }
    }
    vec
}

/// Cosine similarity between two equal-length float vectors (`-1.0..=1.0`).
pub fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let mut dot = 0.0f32;
    let mut na = 0.0f32;
    let mut nb = 0.0f32;
    for (x, y) in a.iter().zip(b.iter()) {
        dot += x * y;
        na += x * x;
        nb += y * y;
    }
    let denom = na.sqrt() * nb.sqrt();
    if denom <= 1e-8 { 0.0 } else { dot / denom }
}

fn fnv1a_hash(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}
