//! Apache Arrow IPC columnar cache and categorized context memory (`ArrowMemoryStore`),
//! persisted via generic `URI` streaming & `mmap` under `$HOME/.cache/yggdryl/ai` with
//! async auto-compaction and optional `DramPool` cold-archive spilling.

use std::collections::BTreeMap;
use std::io::Cursor;
use std::sync::{Arc, RwLock};

use arrow_array::builder::{FixedSizeListBuilder, Float32Builder};
use arrow_array::{
    Array, FixedSizeListArray, Float32Array, Int64Array, RecordBatch, StringArray, UInt32Array,
};
use arrow_ipc::reader::FileReader;
use arrow_ipc::writer::FileWriter;
use arrow_schema::{DataType, Field, Schema};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::memory::{
    ContextCategory, DEFAULT_EMBEDDING_DIM, DramPool, classify_context, cosine_similarity,
    embed_text, yggdryl_ai_dir,
};
use crate::uri::{BaseURI, Lrl, StreamBatchConfig, URI, stream_from_bytes};

/// Configuration for `ArrowMemoryStore` caching and async auto-compaction.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArrowMemoryConfig {
    /// Embedding vector dimension stored in Arrow `FixedSizeList<Float32>`.
    pub embedding_dim: usize,
    /// Maximum total records before auto-compaction triggers (default: 512).
    pub max_records: usize,
    /// Maximum records retained per `ContextCategory` after compaction (default: 64).
    pub max_records_per_category: usize,
    /// Cosine similarity threshold above which two records in the same category deduplicate.
    pub dedup_cosine_threshold: f32,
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
            stream_batch: StreamBatchConfig::default(),
        }
    }
}

/// A single categorized memory entry stored as a row inside the Arrow IPC table.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryRecord {
    /// Unique record UUID.
    pub id: String,
    /// Semantic context category (`Coding`, `Reasoning`, `Math`, ...).
    pub category: ContextCategory,
    /// Creation / last-update UNIX timestamp in milliseconds.
    pub timestamp_ms: i64,
    /// Importance score (`0.0..=1.0`).
    pub importance: f32,
    /// Retrieval access counter.
    pub access_count: u32,
    /// Approximate token count.
    pub token_count: u32,
    /// Concise one-line summary for rapid prompt injection.
    pub summary: String,
    /// Full text content of this memory entry.
    pub content: String,
    /// Optional provenance URI (file, memory slot, S3 object, HTTP URL, etc.).
    pub source_uri: String,
    /// L2-normalized dense embedding vector.
    pub embedding: Vec<f32>,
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
    /// Final Arrow IPC file size written in bytes.
    pub arrow_bytes_written: u64,
}

/// Live statistics for `ArrowMemoryStore`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ArrowMemoryStats {
    /// Target `URI` where the Arrow IPC file is persisted.
    pub storage_uri: String,
    /// Total records currently held in memory.
    pub total_records: usize,
    /// Approximate total tokens across all records.
    pub total_tokens: u64,
    /// Per-category record distribution.
    pub by_category: BTreeMap<String, usize>,
    /// Cumulative compaction runs executed.
    pub compactions: u64,
    /// Last persisted Arrow IPC file size in bytes.
    pub last_arrow_bytes: u64,
}

/// Builds the canonical Apache Arrow `Schema` for `ArrowMemoryStore`.
pub fn memory_arrow_schema(embedding_dim: usize) -> Arc<Schema> {
    let dim = embedding_dim.max(8) as i32;
    Arc::new(Schema::new(vec![
        Field::new("id", DataType::Utf8, false),
        Field::new("category", DataType::Utf8, false),
        Field::new("timestamp_ms", DataType::Int64, false),
        Field::new("importance", DataType::Float32, false),
        Field::new("access_count", DataType::UInt32, false),
        Field::new("token_count", DataType::UInt32, false),
        Field::new("summary", DataType::Utf8, false),
        Field::new("content", DataType::Utf8, false),
        Field::new("source_uri", DataType::Utf8, false),
        Field::new(
            "embedding",
            DataType::FixedSizeList(Arc::new(Field::new("item", DataType::Float32, true)), dim),
            false,
        ),
    ]))
}

#[derive(Debug, Default)]
struct StoreInner {
    records: Vec<MemoryRecord>,
    compactions: u64,
    last_arrow_bytes: u64,
}

/// Apache Arrow IPC columnar memory store backed by any generic `URI` (`Lrl`, `Mrl`, `Arl`)
/// with semantic context categorization, vector similarity recall, and async auto-compaction.
pub struct ArrowMemoryStore {
    storage_uri: URI,
    config: ArrowMemoryConfig,
    dram: Option<Arc<DramPool>>,
    inner: RwLock<StoreInner>,
}

impl ArrowMemoryStore {
    /// Opens the default AI context memory store at `$HOME/.cache/yggdryl/ai/context_memory.arrow`.
    pub async fn open_default(dram: Option<Arc<DramPool>>) -> Result<Self> {
        let path = yggdryl_ai_dir().join("context_memory.arrow");
        Self::open(URI::from(Lrl::from_path(&path)), ArrowMemoryConfig::default(), dram).await
    }

    /// Synchronously opens the default local `.cache/yggdryl/ai/context_memory.arrow` store
    /// using zero-copy OS `mmap` if already present (ideal for synchronous `Runtime::build`).
    pub fn open_default_sync(dram: Option<Arc<DramPool>>) -> Result<Self> {
        Self::open_default_sync_with_config(ArrowMemoryConfig::default(), dram)
    }

    /// Synchronously opens the default local `.cache/yggdryl/ai/context_memory.arrow` store
    /// with an explicit `ArrowMemoryConfig`.
    pub fn open_default_sync_with_config(
        config: ArrowMemoryConfig,
        dram: Option<Arc<DramPool>>,
    ) -> Result<Self> {
        let dir = yggdryl_ai_dir();
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("context_memory.arrow");
        Self::open_sync(URI::from(Lrl::from_path(&path)), config, dram)
    }

    /// Synchronously opens an `ArrowMemoryStore` at any `URI` (`Lrl` disk file or `Mrl` RAM URI),
    /// loading existing records via zero-copy OS `mmap` if already present on disk.
    pub fn open_sync(
        storage_uri: URI,
        config: ArrowMemoryConfig,
        dram: Option<Arc<DramPool>>,
    ) -> Result<Self> {
        let mut loaded = Vec::new();
        let mut last_bytes = 0u64;

        if let Some(lrl) = storage_uri.as_url().and_then(|u| u.as_lrl()) {
            if let Ok(path) = lrl.to_path() {
                if let Some(parent) = path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                if path.exists() {
                    if let Ok(file) = std::fs::File::open(&path) {
                        if let Ok(meta) = file.metadata() {
                            last_bytes = meta.len();
                            if last_bytes > 0 {
                                // SAFETY: Read-only mmap over atomically written Arrow IPC file.
                                if let Ok(mmap) = unsafe { memmap2::Mmap::map(&file) } {
                                    if let Ok(recs) =
                                        decode_arrow_ipc_bytes(&mmap, config.embedding_dim)
                                    {
                                        loaded = recs;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        Ok(Self {
            storage_uri,
            config,
            dram,
            inner: RwLock::new(StoreInner {
                records: loaded,
                compactions: 0,
                last_arrow_bytes: last_bytes,
            }),
        })
    }

    /// Copies all current Arrow IPC memory records into a brand-new `ArrowMemoryStore` at `dest_uri`
    /// (used when forking/copying an `Agent` or instantiating from a template).
    pub async fn copy_to_uri(&self, dest_uri: URI) -> Result<Self> {
        let cloned_records = self
            .inner
            .read()
            .map(|g| g.records.clone())
            .unwrap_or_default();
        let store = Self {
            storage_uri: dest_uri,
            config: self.config.clone(),
            dram: self.dram.clone(),
            inner: RwLock::new(StoreInner {
                records: cloned_records,
                compactions: 0,
                last_arrow_bytes: 0,
            }),
        };
        if !store.is_empty() {
            let _ = store.flush().await?;
        }
        Ok(store)
    }

    /// Returns `true` when zero memory records are stored.
    pub fn is_empty(&self) -> bool {
        self.inner
            .read()
            .map(|g| g.records.is_empty())
            .unwrap_or(true)
    }

    /// Opens (and loads via `read_mmap()` if existing) an `ArrowMemoryStore` at any `URI`.
    pub async fn open(
        storage_uri: URI,
        config: ArrowMemoryConfig,
        dram: Option<Arc<DramPool>>,
    ) -> Result<Self> {
        let mut loaded = Vec::new();
        let mut last_bytes = 0u64;

        if storage_uri.exists().await.unwrap_or(false) {
            if let Ok(mapped) = storage_uri.read_mmap().await {
                last_bytes = mapped.len() as u64;
                if !mapped.is_empty() {
                    if let Ok(recs) = decode_arrow_ipc_bytes(mapped.as_slice(), config.embedding_dim)
                    {
                        loaded = recs;
                    }
                }
            }
        }

        Ok(Self {
            storage_uri,
            config,
            dram,
            inner: RwLock::new(StoreInner {
                records: loaded,
                compactions: 0,
                last_arrow_bytes: last_bytes,
            }),
        })
    }

    /// Target storage `URI` where the `.arrow` IPC file is stored.
    pub fn storage_uri(&self) -> &URI {
        &self.storage_uri
    }

    /// Records a new memory entry, auto-categorizing when `category` is `None`,
    /// persisting to Arrow IPC via `URI::write_stream`, and auto-compacting when over budget.
    pub async fn remember(
        &self,
        content: &str,
        category: Option<ContextCategory>,
        importance: f32,
        source_uri: Option<&URI>,
    ) -> Result<MemoryRecord> {
        let clean = content.trim();
        let cat = category.unwrap_or_else(|| classify_context(clean));
        let dim = self.config.embedding_dim.max(8);
        let record = MemoryRecord {
            id: Uuid::new_v4().to_string(),
            category: cat,
            timestamp_ms: Utc::now().timestamp_millis(),
            importance: if importance.is_finite() {
                importance.clamp(0.0, 1.0)
            } else {
                0.5
            },
            access_count: 1,
            token_count: ((clean.len() / 4).max(1)) as u32,
            summary: summarize_snippet(clean, 140),
            content: clean.to_string(),
            source_uri: source_uri.map(ToString::to_string).unwrap_or_default(),
            embedding: embed_text(clean, dim),
        };

        let needs_compaction = {
            let mut guard = self
                .inner
                .write()
                .map_err(|_| Error::Cache("ArrowMemoryStore lock poisoned".to_string()))?;
            guard.records.push(record.clone());
            guard.records.len() > self.config.max_records
        };

        if needs_compaction {
            let _ = self.compact_async().await?;
        } else {
            let _ = self.flush().await?;
        }

        Ok(record)
    }

    /// Retrieves top-`k` relevant records ranked by cosine similarity + importance + recency,
    /// optionally scoped to a specific `ContextCategory`.
    pub fn recall(
        &self,
        query: &str,
        category: Option<ContextCategory>,
        top_k: usize,
    ) -> Vec<MemoryRecord> {
        let k = top_k.max(1);
        let q_emb = embed_text(query, self.config.embedding_dim.max(8));
        let now_ms = Utc::now().timestamp_millis();

        let Ok(mut guard) = self.inner.write() else {
            return Vec::new();
        };

        let mut scored: Vec<(usize, f32)> = guard
            .records
            .iter()
            .enumerate()
            .filter(|(_, r)| category.map(|c| r.category == c).unwrap_or(true))
            .map(|(idx, r)| {
                let sim = cosine_similarity(&q_emb, &r.embedding);
                let age_hours = ((now_ms - r.timestamp_ms).max(0) as f32) / 3_600_000.0;
                let recency = 1.0 / (1.0 + age_hours * 0.05);
                let score = (sim * 0.65) + (r.importance * 0.25) + (recency * 0.10);
                (idx, score)
            })
            .collect();

        scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        let mut results = Vec::with_capacity(k.min(scored.len()));
        for (idx, _) in scored.into_iter().take(k) {
            guard.records[idx].access_count = guard.records[idx].access_count.saturating_add(1);
            results.push(guard.records[idx].clone());
        }
        results
    }

    /// Async auto-compaction:
    /// 1. Deduplicates near-identical records within each `ContextCategory`.
    /// 2. Condenses excess low-importance older records per category into a compact digest.
    /// 3. Spills evicted cold records as an Arrow IPC archive into `DramPool` (`.cache/yggdryl/dram`) if attached.
    /// 4. Flushes the compact Arrow IPC table atomically to `storage_uri` via `write_stream`.
    pub async fn compact_async(&self) -> Result<CompactionReport> {
        let dim = self.config.embedding_dim.max(8);
        let dedup_thresh = self.config.dedup_cosine_threshold.clamp(0.5, 0.999);
        let per_cat_cap = self.config.max_records_per_category.max(2);

        let (records_before, deduplicated, condensed, evicted_archive) = {
            let mut guard = self
                .inner
                .write()
                .map_err(|_| Error::Cache("ArrowMemoryStore lock poisoned".to_string()))?;

            let before = guard.records.len();
            let mut grouped: BTreeMap<ContextCategory, Vec<MemoryRecord>> = BTreeMap::new();
            for rec in guard.records.drain(..) {
                grouped.entry(rec.category).or_default().push(rec);
            }

            let mut dedup_count = 0usize;
            let mut condensed_count = 0usize;
            let mut archived: Vec<MemoryRecord> = Vec::new();
            let mut kept_all: Vec<MemoryRecord> = Vec::new();

            for (cat, mut list) in grouped {
                // Sort highest importance + newest first so duplicates keep the best record.
                list.sort_by(|a, b| {
                    b.importance
                        .partial_cmp(&a.importance)
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then_with(|| b.timestamp_ms.cmp(&a.timestamp_ms))
                });

                // 1. Deduplicate near-identical records.
                let mut unique: Vec<MemoryRecord> = Vec::with_capacity(list.len());
                for rec in list {
                    let is_dup = unique
                        .iter()
                        .any(|u| cosine_similarity(&u.embedding, &rec.embedding) >= dedup_thresh);
                    if is_dup {
                        dedup_count += 1;
                    } else {
                        unique.push(rec);
                    }
                }

                // 2. Condense overflow per category into a single digest record + archive evicted rows.
                if unique.len() > per_cat_cap {
                    let overflow = unique.split_off(per_cat_cap - 1);
                    condensed_count += overflow.len();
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
                    let digest = MemoryRecord {
                        id: Uuid::new_v4().to_string(),
                        category: cat,
                        timestamp_ms: Utc::now().timestamp_millis(),
                        importance: 0.65,
                        access_count: 1,
                        token_count: ((digest_content.len() / 4).max(1)) as u32,
                        summary: format!("Compacted digest of {} {} entries", overflow.len(), cat),
                        embedding: embed_text(&digest_content, dim),
                        content: digest_content,
                        source_uri: self.storage_uri.to_string(),
                    };
                    archived.extend(overflow);
                    unique.push(digest);
                }

                kept_all.extend(unique);
            }

            guard.records = kept_all;
            guard.compactions += 1;
            (before, dedup_count, condensed_count, archived)
        };

        let mut archived_to_dram = false;
        if !evicted_archive.is_empty() {
            if let Some(dram) = &self.dram {
                if let Ok(ipc_bytes) = encode_arrow_ipc_bytes(&evicted_archive, dim) {
                    let archive_key = format!("arrow_archive_{}", Utc::now().timestamp_millis());
                    if dram.put(&archive_key, &ipc_bytes, None).await.is_ok() {
                        archived_to_dram = true;
                    }
                }
            }
        }

        let arrow_bytes_written = self.flush().await?;
        let records_after = self.inner.read().map(|g| g.records.len()).unwrap_or(0);

        Ok(CompactionReport {
            records_before,
            records_after,
            deduplicated,
            condensed,
            archived_to_dram,
            arrow_bytes_written,
        })
    }

    /// Serializes all current memory records into an Apache Arrow IPC file and streams
    /// it atomically to `storage_uri` via `URI::write_stream()`.
    pub async fn flush(&self) -> Result<u64> {
        let records = {
            let guard = self
                .inner
                .read()
                .map_err(|_| Error::Cache("ArrowMemoryStore lock poisoned".to_string()))?;
            guard.records.clone()
        };

        let ipc_bytes = encode_arrow_ipc_bytes(&records, self.config.embedding_dim.max(8))?;
        let stream = stream_from_bytes(ipc_bytes, &self.config.stream_batch);
        let written = self
            .storage_uri
            .write_stream(stream, &self.config.stream_batch)
            .await?;

        if let Ok(mut guard) = self.inner.write() {
            guard.last_arrow_bytes = written;
        }
        Ok(written)
    }

    /// Returns a snapshot of all records (optionally filtered by category).
    pub fn records(&self, category: Option<ContextCategory>) -> Vec<MemoryRecord> {
        let Ok(guard) = self.inner.read() else {
            return Vec::new();
        };
        guard
            .records
            .iter()
            .filter(|r| category.map(|c| r.category == c).unwrap_or(true))
            .cloned()
            .collect()
    }

    /// Returns live statistics for `ArrowMemoryStore`.
    pub fn stats(&self) -> ArrowMemoryStats {
        let Ok(guard) = self.inner.read() else {
            return ArrowMemoryStats::default();
        };
        let mut by_category: BTreeMap<String, usize> = BTreeMap::new();
        let mut total_tokens = 0u64;
        for r in &guard.records {
            *by_category.entry(r.category.to_string()).or_insert(0) += 1;
            total_tokens += r.token_count as u64;
        }
        ArrowMemoryStats {
            storage_uri: self.storage_uri.to_string(),
            total_records: guard.records.len(),
            total_tokens,
            by_category,
            compactions: guard.compactions,
            last_arrow_bytes: guard.last_arrow_bytes,
        }
    }
}

/// Encodes `MemoryRecord` rows into standard Apache Arrow IPC File bytes.
pub fn encode_arrow_ipc_bytes(records: &[MemoryRecord], embedding_dim: usize) -> Result<Vec<u8>> {
    let dim = embedding_dim.max(8);
    let schema = memory_arrow_schema(dim);

    let ids: Vec<&str> = records.iter().map(|r| r.id.as_str()).collect();
    let cats: Vec<String> = records.iter().map(|r| r.category.to_string()).collect();
    let cat_refs: Vec<&str> = cats.iter().map(String::as_str).collect();
    let timestamps: Vec<i64> = records.iter().map(|r| r.timestamp_ms).collect();
    let importances: Vec<f32> = records.iter().map(|r| r.importance).collect();
    let accesses: Vec<u32> = records.iter().map(|r| r.access_count).collect();
    let tokens: Vec<u32> = records.iter().map(|r| r.token_count).collect();
    let summaries: Vec<&str> = records.iter().map(|r| r.summary.as_str()).collect();
    let contents: Vec<&str> = records.iter().map(|r| r.content.as_str()).collect();
    let sources: Vec<&str> = records.iter().map(|r| r.source_uri.as_str()).collect();

    let mut emb_builder = FixedSizeListBuilder::new(Float32Builder::new(), dim as i32);
    for rec in records {
        for i in 0..dim {
            let val = rec.embedding.get(i).copied().unwrap_or(0.0);
            emb_builder.values().append_value(val);
        }
        emb_builder.append(true);
    }

    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(StringArray::from(ids)),
            Arc::new(StringArray::from(cat_refs)),
            Arc::new(Int64Array::from(timestamps)),
            Arc::new(Float32Array::from(importances)),
            Arc::new(UInt32Array::from(accesses)),
            Arc::new(UInt32Array::from(tokens)),
            Arc::new(StringArray::from(summaries)),
            Arc::new(StringArray::from(contents)),
            Arc::new(StringArray::from(sources)),
            Arc::new(emb_builder.finish()),
        ],
    )
    .map_err(|e| Error::Cache(format!("Arrow RecordBatch build error: {e}")))?;

    let mut buf = Vec::new();
    {
        let mut writer = FileWriter::try_new(&mut buf, &schema)
            .map_err(|e| Error::Cache(format!("Arrow IPC writer init error: {e}")))?;
        writer
            .write(&batch)
            .map_err(|e| Error::Cache(format!("Arrow IPC write error: {e}")))?;
        writer
            .finish()
            .map_err(|e| Error::Cache(format!("Arrow IPC finish error: {e}")))?;
    }
    Ok(buf)
}

/// Decodes standard Apache Arrow IPC File bytes back into `MemoryRecord` rows.
pub fn decode_arrow_ipc_bytes(bytes: &[u8], expected_dim: usize) -> Result<Vec<MemoryRecord>> {
    let reader = FileReader::try_new(Cursor::new(bytes), None)
        .map_err(|e| Error::Cache(format!("Arrow IPC reader error: {e}")))?;

    let mut out = Vec::new();
    for batch_res in reader {
        let batch = batch_res.map_err(|e| Error::Cache(format!("Arrow IPC batch error: {e}")))?;
        let ids = batch
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .ok_or_else(|| Error::Cache("invalid Arrow column 'id'".to_string()))?;
        let cats = batch
            .column(1)
            .as_any()
            .downcast_ref::<StringArray>()
            .ok_or_else(|| Error::Cache("invalid Arrow column 'category'".to_string()))?;
        let timestamps = batch
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .ok_or_else(|| Error::Cache("invalid Arrow column 'timestamp_ms'".to_string()))?;
        let importances = batch
            .column(3)
            .as_any()
            .downcast_ref::<Float32Array>()
            .ok_or_else(|| Error::Cache("invalid Arrow column 'importance'".to_string()))?;
        let accesses = batch
            .column(4)
            .as_any()
            .downcast_ref::<UInt32Array>()
            .ok_or_else(|| Error::Cache("invalid Arrow column 'access_count'".to_string()))?;
        let tokens = batch
            .column(5)
            .as_any()
            .downcast_ref::<UInt32Array>()
            .ok_or_else(|| Error::Cache("invalid Arrow column 'token_count'".to_string()))?;
        let summaries = batch
            .column(6)
            .as_any()
            .downcast_ref::<StringArray>()
            .ok_or_else(|| Error::Cache("invalid Arrow column 'summary'".to_string()))?;
        let contents = batch
            .column(7)
            .as_any()
            .downcast_ref::<StringArray>()
            .ok_or_else(|| Error::Cache("invalid Arrow column 'content'".to_string()))?;
        let sources = batch
            .column(8)
            .as_any()
            .downcast_ref::<StringArray>()
            .ok_or_else(|| Error::Cache("invalid Arrow column 'source_uri'".to_string()))?;
        let embs = batch
            .column(9)
            .as_any()
            .downcast_ref::<FixedSizeListArray>()
            .ok_or_else(|| Error::Cache("invalid Arrow column 'embedding'".to_string()))?;

        for row in 0..batch.num_rows() {
            let cat = cats.value(row).parse::<ContextCategory>().unwrap_or_default();
            let list_val = embs.value(row);
            let floats = list_val.as_any().downcast_ref::<Float32Array>();
            let mut embedding = Vec::with_capacity(expected_dim);
            if let Some(arr) = floats {
                for j in 0..arr.len() {
                    embedding.push(arr.value(j));
                }
            }
            out.push(MemoryRecord {
                id: ids.value(row).to_string(),
                category: cat,
                timestamp_ms: timestamps.value(row),
                importance: importances.value(row),
                access_count: accesses.value(row),
                token_count: tokens.value(row),
                summary: summaries.value(row).to_string(),
                content: contents.value(row).to_string(),
                source_uri: sources.value(row).to_string(),
                embedding,
            });
        }
    }
    Ok(out)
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
