//! Isolated tests for streaming `BaseURI` (`read_stream`, `write_stream`, `read_mmap`),
//! scalable auto-spilling `DramPool` (`.cache/yggdryl/dram` + mmap + GC), and
//! Apache Arrow IPC `ArrowMemoryStore` (`.cache/yggdryl/ai` + categorization + async auto-compaction).

use std::sync::Arc;

use futures_util::StreamExt;
use tempfile::TempDir;

use yggdryl::hardware::{AcceleratorKind, ComputeTier, HardwareProfile, StaticProbe};
use yggdryl::memory::{
    ArrowMemoryConfig, ArrowMemoryStore, ContextCategory, DramConfig, DramPool, MemoryTier,
    classify_context,
};
use yggdryl::uri::{BaseURI, Lrl, Mrl, StreamBatchConfig, URI, stream_from_bytes};

fn test_probe(avail_bytes: u64, vram_bytes: Option<u64>) -> Arc<StaticProbe> {
    Arc::new(StaticProbe::new(HardwareProfile {
        os: "linux".to_string(),
        arch: "x86_64".to_string(),
        cpu_brand: "Test CPU".to_string(),
        physical_cores: 8,
        logical_cores: 16,
        total_memory_bytes: avail_bytes * 2,
        available_memory_bytes: avail_bytes,
        accelerator: if vram_bytes.is_some() {
            AcceleratorKind::Cuda
        } else {
            AcceleratorKind::CpuOnly
        },
        gpu_vram_bytes: vram_bytes,
        tier: ComputeTier::Workstation,
    }))
}

#[tokio::test]
async fn generic_uri_read_write_stream_and_mmap_work_on_disk_and_ram() {
    let tmp = TempDir::new().unwrap();
    let payload: Vec<u8> = (0..(128 * 1024)).map(|i| (i % 251) as u8).collect();
    let batch_cfg = StreamBatchConfig::default()
        .with_batch_bytes(16 * 1024)
        .with_flush_every(2)
        .with_mmap(true);

    // 1. Disk `Lrl` streaming write -> OS `mmap` read -> batched `read_stream`
    let disk_uri = URI::from(Lrl::from_path(&tmp.path().join("streamed.bin")));
    let written = disk_uri
        .write_stream(stream_from_bytes(payload.clone(), &batch_cfg), &batch_cfg)
        .await
        .unwrap();
    assert_eq!(written, payload.len() as u64);

    let mapped = disk_uri.read_mmap().await.unwrap();
    assert!(mapped.is_mmap(), "disk read_mmap must use OS mmap");
    assert_eq!(mapped.as_slice(), payload.as_slice());

    let mut stream = disk_uri.read_stream(&batch_cfg).await.unwrap();
    let mut batches = 0usize;
    let mut collected = Vec::new();
    while let Some(chunk) = stream.next().await {
        let b = chunk.unwrap();
        assert!(b.len() <= 16 * 1024);
        batches += 1;
        collected.extend_from_slice(&b);
    }
    assert_eq!(batches, 8);
    assert_eq!(collected, payload);

    // 2. RAM `Mrl` streaming write -> zero-copy `Shared` read_mmap -> batched `read_stream`
    let ram_uri = URI::from(Mrl::new("stream_test", "tensor_a").unwrap());
    let ram_written = ram_uri
        .write_stream(stream_from_bytes(payload.clone(), &batch_cfg), &batch_cfg)
        .await
        .unwrap();
    assert_eq!(ram_written, payload.len() as u64);

    let ram_mapped = ram_uri.read_mmap().await.unwrap();
    assert!(ram_mapped.is_ram(), "RAM read_mmap must return zero-copy Shared");
    assert_eq!(ram_mapped.as_slice(), payload.as_slice());
    assert!(ram_uri.delete().await.unwrap());
}

#[tokio::test]
async fn dram_pool_auto_spills_mmaps_promotes_and_garbage_collects() {
    let tmp = TempDir::new().unwrap();
    let probe = test_probe(16 * 1024 * 1024 * 1024, Some(8 * 1024 * 1024 * 1024));

    let cfg = DramConfig {
        dram_dir: tmp.path().join("dram"),
        ram_soft_ratio: 0.5,
        ram_cap_bytes: Some(8 * 1024), // Tight 8 KiB RAM cap to trigger spilling deterministically
        disk_cap_bytes: 32 * 1024,
        default_ttl_secs: 60,
        promote_after_hits: 2,
        stream_batch: StreamBatchConfig::small(),
        min_free_disk_bytes: 0,
        remote_spill_uri: None,
        ..DramConfig::default()
    };
    let dram = DramPool::open(cfg, probe).unwrap();
    assert_eq!(dram.live_gpu_budget_bytes(), 8 * 1024 * 1024 * 1024);

    let block_a = vec![0xAAu8; 5 * 1024];
    let block_b = vec![0xBBu8; 5 * 1024];

    // Insert A -> fits in RAM
    dram.put("block_a", &block_a, None).await.unwrap();
    assert_eq!(dram.tier_of("block_a"), Some(MemoryTier::Ram));

    // Insert B -> exceeds 8 KiB RAM cap, auto-spills A to `.cache/yggdryl/dram` via Lrl!
    dram.put("block_b", &block_b, None).await.unwrap();
    assert_eq!(dram.tier_of("block_a"), Some(MemoryTier::DiskDram));
    assert_eq!(dram.tier_of("block_b"), Some(MemoryTier::Ram));

    // Reading spilled A uses OS mmap zero-copy!
    let mapped_a = dram.get_mmap("block_a").await.unwrap().expect("block_a exists");
    assert!(mapped_a.is_mmap());
    assert_eq!(mapped_a.as_slice(), block_a.as_slice());

    // Remove B to free RAM, read A again (hit #2 >= promote_after_hits) -> auto-promotes A back to RAM!
    assert!(dram.remove("block_b").await.unwrap());
    let _ = dram.get_mmap("block_a").await.unwrap().expect("block_a exists");
    assert_eq!(dram.tier_of("block_a"), Some(MemoryTier::Ram));
    assert!(dram.stats().total_promotions >= 1);

    // Create an orphan `.dram` file on disk and verify dedicated GC sweeps it cleanly!
    let orphan_lrl = Lrl::from_path(&tmp.path().join("dram").join("stale_orphan.dram"));
    orphan_lrl.write_bytes(b"orphaned-dram-bytes").await.unwrap();
    assert!(orphan_lrl.exists().await.unwrap());

    let gc_rep = dram.gc().await.unwrap();
    assert_eq!(gc_rep.orphans_swept, 1);
    assert!(gc_rep.reclaimed_bytes >= 19);
    assert!(!orphan_lrl.exists().await.unwrap());
}

#[tokio::test]
async fn arrow_memory_store_categorizes_persists_ipc_and_auto_compacts() {
    let tmp = TempDir::new().unwrap();
    let probe = test_probe(8 * 1024 * 1024 * 1024, None);
    let dram = Arc::new(
        DramPool::open(
            DramConfig {
                dram_dir: tmp.path().join("dram"),
                ..DramConfig::default()
            },
            probe,
        )
        .unwrap(),
    );

    let arrow_uri = URI::from(Lrl::from_path(&tmp.path().join("ai").join("memory.arrow")));
    let cfg = ArrowMemoryConfig {
        embedding_dim: 64,
        max_records: 8,
        max_records_per_category: 3,
        dedup_cosine_threshold: 0.96,
        stream_batch: StreamBatchConfig::small(),
        ..ArrowMemoryConfig::default()
    };

    let store = ArrowMemoryStore::open(arrow_uri.clone(), cfg.clone(), Some(Arc::clone(&dram)))
        .await
        .unwrap();

    // Verify semantic categorization
    assert_eq!(
        classify_context("Refactor this Rust struct impl trait async fn"),
        ContextCategory::Coding
    );
    assert_eq!(
        classify_context("Refine model weights and quantize vectors for self-improvement"),
        ContextCategory::SelfImprovement
    );
    assert_eq!(
        classify_context("Check AWS s3:// bucket disk cache and GPU VRAM"),
        ContextCategory::SystemOps
    );

    // Populate diverse coding records + duplicates so auto-compaction deduplicates & condenses!
    store
        .remember("Rust trait BaseURI supports async streaming", None, 0.9, None)
        .await
        .unwrap();
    store
        .remember("Rust trait BaseURI supports async streaming", None, 0.5, None) // duplicate
        .await
        .unwrap();
    for i in 0..5 {
        store
            .remember(
                &format!("Rust async fn module_{i} implements zero-copy Arrow IPC buffer handling"),
                Some(ContextCategory::Coding),
                0.4 + (i as f32) * 0.05,
                None,
            )
            .await
            .unwrap();
    }

    let rep = store.compact_async().await.unwrap();
    assert!(rep.deduplicated >= 1);
    assert!(rep.condensed >= 1);
    assert!(rep.archived_to_dram, "evicted Arrow IPC batch must spill to DramPool");
    assert!(rep.records_after <= 3);
    assert!(rep.arrow_bytes_written > 0);

    // Reopen fresh from `.arrow` / `.iceberg` via mmap and verify persisted records & similarity recall
    let reopened = ArrowMemoryStore::open(arrow_uri, cfg, None).await.unwrap();
    assert_eq!(reopened.stats().total_records, rep.records_after);

    let hits = reopened.recall("BaseURI async streaming", Some(ContextCategory::Coding), 2);
    assert!(!hits.is_empty());
    assert!(hits[0].content.contains("BaseURI"));
}

#[tokio::test]
async fn arrow_v2_typed_columns_side_data_variant_hourly_pruning_branches_audit_and_training_streams() {
    use yggdryl::iceberg::{NANOS_PER_HOUR, monotonic_now_ns};
    use yggdryl::memory::{
        MemoryQuery, MemoryRecord, MemoryRecordKind, VariantValue, encode_records_to_batch,
        memory_arrow_schema,
    };

    let tmp = TempDir::new().unwrap();
    let probe = test_probe(8 * 1024 * 1024 * 1024, None);
    let dram = Arc::new(
        DramPool::open(
            DramConfig {
                dram_dir: tmp.path().join("dram"),
                ..DramConfig::default()
            },
            probe,
        )
        .unwrap(),
    );

    // 1. Standardized Arrow IPC batches in DramPool with zero-copy projection pushdown
    let schema = memory_arrow_schema(32);
    let sample_rec = MemoryRecord::new_memory(
        "Projected Arrow DRAM test",
        Some(ContextCategory::SystemOps),
        0.88,
        None,
        "main",
        32,
    )
    .with_side_data("application/x-tensor", vec![1, 2, 3, 4, 5])
    .with_variant(
        VariantValue::object()
            .with("layer", 7i64)
            .with("tags", VariantValue::Array(vec!["arrow".into(), "v3".into()])),
    );
    let batch = encode_records_to_batch(std::slice::from_ref(&sample_rec), 32).unwrap();
    dram.put_arrow_batches("dram_arrow_test", &schema, &[batch], 16, None)
        .await
        .unwrap();
    let projected = dram
        .get_arrow_batches("dram_arrow_test", Some(vec![0, 21, 25]))
        .await
        .unwrap()
        .expect("dram arrow batches");
    assert_eq!(projected.len(), 1);
    assert_eq!(projected[0].num_columns(), 3); // projected strictly to 3 columns!
    assert_eq!(projected[0].num_rows(), 1);

    // 2. Open hourly-partitioned, chunked ArrowMemoryStore backed by Iceberg v3
    let store_uri = URI::from(Lrl::from_path(&tmp.path().join("ai").join("v2_audit.arrow")));
    let cfg = ArrowMemoryConfig {
        embedding_dim: 32,
        chunk_size_rows: 4,
        hourly_partitioned: true,
        max_records: 512,
        max_records_per_category: 128,
        ..ArrowMemoryConfig::default()
    };
    let store = ArrowMemoryStore::open(store_uri.clone(), cfg.clone(), Some(Arc::clone(&dram)))
        .await
        .unwrap();

    // Insert records across 3 distinct UTC hours to verify hourly partitioning & time-window pruning
    let base_ns = monotonic_now_ns() - 3 * NANOS_PER_HOUR;
    for h in 0..3 {
        let ts = base_ns + (h as i64) * NANOS_PER_HOUR + 1_000_000;
        let rec = MemoryRecord::new_memory(
            &format!("Hourly memory event in bucket {h}"),
            Some(ContextCategory::Coding),
            0.85,
            None,
            "main",
            32,
        )
        .with_timestamp_ns(ts)
        .with_side_data("application/octet-stream", vec![h as u8; 12])
        .with_variant(
            VariantValue::object()
                .with("hour_idx", h as i64)
                .with("verified", true),
        );
        let _ = store.remember_realtime_fast(rec).unwrap();
    }

    // Record chat audit turns + pre-prepared SFT training rows
    for turn_idx in 0..6 {
        let q = format!("How does Iceberg v3 partition chunk #{turn_idx}?");
        let a = format!("Iceberg v3 partitions chunk #{turn_idx} by hour with Arrow IPC.");
        let _ = store
            .record_audit_fast(
                MemoryRecordKind::UserTurn,
                &q,
                Some(ContextCategory::Coding),
                "file:///agents/dev",
                "yggdryl-local-q4",
                &format!("t{turn_idx}"),
                0.92,
                0,
                10,
                0,
                None,
                None,
                None,
                VariantValue::object().with("turn", turn_idx as i64),
            )
            .unwrap();
        let _ = store
            .record_audit_fast(
                MemoryRecordKind::AssistantTurn,
                &a,
                Some(ContextCategory::Coding),
                "file:///agents/dev",
                "yggdryl-local-q4",
                &format!("t{turn_idx}"),
                0.94,
                15,
                10,
                14,
                Some(&q),
                Some(&a),
                Some(("application/x-logits", vec![42, (turn_idx as u8)])),
                VariantValue::object()
                    .with("turn", turn_idx as i64)
                    .with("critic_passed", true),
            )
            .unwrap();
    }

    // Flush chunks to Iceberg v3 hourly directories
    let written_bytes = store.flush().await.unwrap();
    assert!(written_bytes > 0);
    let st = store.stats();
    assert!(st.hour_partitions >= 3, "expected >=3 hourly buckets, got {}", st.hour_partitions);
    assert!(st.training_ready_records >= 6);

    // 3. Hourly-pruned lookup (`MemoryQuery` restricted solely to bucket 1's hour window)
    let bucket1_start = base_ns + NANOS_PER_HOUR;
    let bucket1_end = bucket1_start + 10_000_000;
    let pruned_hits = store.recall_query(&MemoryQuery {
        min_timestamp_ns: Some(bucket1_start),
        max_timestamp_ns: Some(bucket1_end),
        ..MemoryQuery::default()
    });
    assert_eq!(pruned_hits.len(), 1);
    assert!(pruned_hits[0].content.contains("bucket 1"));
    assert_eq!(pruned_hits[0].side_data, vec![1u8; 12]);
    assert_eq!(
        pruned_hits[0].variant_meta.get("hour_idx").and_then(VariantValue::as_i64),
        Some(1)
    );
    assert!(pruned_hits[0].access_count >= 1);
    assert!(pruned_hits[0].last_accessed_at_ns >= pruned_hits[0].created_at_ns);

    // 4. Branch isolation & merge (`main` -> `feature_x` -> `main`)
    let _ = store.create_branch("feature_x", Some("main")).await.unwrap();
    store.checkout_branch("feature_x").await.unwrap();
    store
        .remember(
            "Feature-branch exclusive memory about v3 Deletion Vectors",
            Some(ContextCategory::SystemOps),
            0.99,
            None,
        )
        .await
        .unwrap();
    store.flush().await.unwrap();

    // `main` must NOT see `feature_x` record before merge
    let main_before = store.recall_query(
        &MemoryQuery::default()
            .on_branch("main")
            .with_similarity("Deletion Vectors", 5),
    );
    assert!(
        !main_before
            .iter()
            .any(|r| r.content.contains("Feature-branch exclusive"))
    );

    // Merge `feature_x` -> `main` and checkout `main`
    store.checkout_branch("main").await.unwrap();
    let merge_snap = store.merge_branch("feature_x", "main").await.unwrap();
    assert!(merge_snap.is_some());
    let main_after = store.recall("Feature-branch exclusive Deletion Vectors", None, 3);
    assert!(
        main_after
            .iter()
            .any(|r| r.content.contains("Feature-branch exclusive"))
    );

    // 5. Streamed history audit & chat turn reconstruction
    let mut audit_stream = store.stream_history_audit(Some("main"), None, None).await.unwrap();
    let mut audit_count = 0usize;
    let mut prev_ts = i64::MIN;
    while let Some(item) = audit_stream.next().await {
        let rec = item.unwrap();
        assert!(rec.created_at_ns >= prev_ts, "audit stream must be chronological");
        prev_ts = rec.created_at_ns;
        audit_count += 1;
    }
    assert!(audit_count >= 15);
    let turns = store.reconstruct_chat_turns(Some("main"), 20);
    assert_eq!(turns.len(), 12); // 6 user + 6 assistant turns

    // 6. Projected training batch stream (projects ONLY 9 lightweight columns, zero embedding/side_data IO!)
    let mut train_stream = store
        .stream_training_batches(Some("main"), None, 3)
        .await
        .unwrap();
    let mut total_train_rows = 0usize;
    while let Some(b_res) = train_stream.next().await {
        let b = b_res.unwrap();
        assert_eq!(b.num_columns(), 9);
        assert!(b.num_rows() <= 3, "training stream must respect batch_rows=3");
        assert!(b.column_by_name("instruction_text").is_some());
        assert!(b.column_by_name("response_text").is_some());
        assert!(b.column_by_name("embedding").is_none());
        total_train_rows += b.num_rows();
    }
    // 6 SFT AssistantTurn pairs + 3 main domain memories + 1 merged feature_x memory = 10 training-ready rows (0 UserTurn leaks!)
    assert_eq!(total_train_rows, 10);
}

#[test]
fn memory_ledger_executes_7step_capacity_negotiation_limits_and_flex_idle() {
    use std::collections::BTreeMap;
    use yggdryl::error::Error;
    use yggdryl::hardware::{DeviceTopology, PhysicalStoreKind};
    use yggdryl::memory::{
        AdmissionOutcome, AdmissionRequest, CacheCategory, CommittedCategory, LedgerEntry,
        LedgerEntryKind, MemoryLedger, MemoryLimits,
    };
    use yggdryl::model::{BaseModel, ModelPresets};

    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * 1024 * 1024;

    // 0. Verify configurable `MemoryLimits` govern `MemoryLedger::from_topology_with_limits`.
    let raw_topo = DeviceTopology::synthetic_discrete_gpu(
        "RTX 4090",
        24 * GIB,
        936.0,
        64 * GIB,
        56 * GIB,
        90.0,
        24.0,
        1024 * GIB,
        7.0,
    );
    let mut per_dev = BTreeMap::new();
    per_dev.insert("vram0".to_string(), 10 * GIB);
    let limits = MemoryLimits {
        ram_max_bytes: Some(16 * GIB),
        ram_reserve_bytes: Some(2 * GIB),
        vram_max_bytes: Some(12 * GIB),
        vram_reserve_bytes: Some(2 * GIB),
        per_device_vram_max: per_dev,
    };
    let capped_ledger = MemoryLedger::from_topology_with_limits(&raw_topo, &limits);
    assert_eq!(
        capped_ledger.capacity_bytes(PhysicalStoreKind::DeviceVram),
        10 * GIB
    );
    assert_eq!(
        capped_ledger.capacity_bytes(PhysicalStoreKind::HostRam),
        16 * GIB
    );

    let mut budgets = BTreeMap::new();
    budgets.insert(PhysicalStoreKind::DeviceVram, 8 * GIB);
    let mut ledger = MemoryLedger::with_store_budgets(budgets, false);

    // Seed caches & an idle background model to exercise Steps 1..5 in exact sequence:
    ledger.register_entry(LedgerEntry {
        id: "prefix_old_unspared".to_string(),
        model_id: "shared".to_string(),
        store: PhysicalStoreKind::DeviceVram,
        kind: LedgerEntryKind::Cache(CacheCategory::PrefixKvCache),
        bytes: GIB,
        floor_bytes: 0,
        seconds_saved_per_byte: 5.0e-6,
        last_touched_ns: 100,
        spared: false,
    });
    ledger.register_entry(LedgerEntry {
        id: "prefix_active_spared".to_string(),
        model_id: "shared".to_string(),
        store: PhysicalStoreKind::DeviceVram,
        kind: LedgerEntryKind::Cache(CacheCategory::PrefixKvCache),
        bytes: 512 * MIB,
        floor_bytes: 0,
        seconds_saved_per_byte: 9.0e-4,
        last_touched_ns: 200,
        spared: true,
    });
    ledger.register_entry(LedgerEntry {
        id: "idle_drafter_low_rank".to_string(),
        model_id: "shared".to_string(),
        store: PhysicalStoreKind::DeviceVram,
        kind: LedgerEntryKind::Cache(CacheCategory::IdleDrafter),
        bytes: 512 * MIB,
        floor_bytes: 0,
        seconds_saved_per_byte: 1.0e-8,
        last_touched_ns: 300,
        spared: false,
    });
    ledger.register_entry(LedgerEntry {
        id: "other_expert_cache".to_string(),
        model_id: "warm_moe".to_string(),
        store: PhysicalStoreKind::DeviceVram,
        kind: LedgerEntryKind::Cache(CacheCategory::ExpertBankCache),
        bytes: 1536 * MIB,
        floor_bytes: 0,
        seconds_saved_per_byte: 1.0e-7,
        last_touched_ns: 350,
        spared: false,
    });
    ledger.register_entry(LedgerEntry {
        id: "idle_bg_model:shared_weights".to_string(),
        model_id: "idle_bg_model".to_string(),
        store: PhysicalStoreKind::DeviceVram,
        kind: LedgerEntryKind::Committed(CommittedCategory::SharedWeights),
        bytes: 3072 * MIB,
        floor_bytes: 3072 * MIB,
        seconds_saved_per_byte: f64::INFINITY,
        last_touched_ns: 50,
        spared: true,
    });
    ledger.mark_model_idle("idle_bg_model", true);

    let mut req = AdmissionRequest::for_model(
        ModelPresets::qwen3_8b_q4().spec(),
        PhysicalStoreKind::DeviceVram,
        2048,
        1024,
    );
    req.requested_context_tokens = 32_768;
    req.spared_prefix_ids = vec!["prefix_active_spared".to_string()];

    let AdmissionOutcome::Admitted(res) = ledger
        .negotiate_admission(&req)
        .expect("7-step negotiation must admit 8B model after cache yield, KV negotiation, and idle eviction");

    assert!(res.evicted_entry_ids.contains(&"prefix_old_unspared".to_string()));
    assert!(
        !res.evicted_entry_ids.contains(&"prefix_active_spared".to_string()),
        "spared prefix IDs must remain protected"
    );
    assert!(res.evicted_idle_models.contains(&"idle_bg_model".to_string()));
    assert!(res.negotiated_context_tokens >= 4096);

    // Mark admitted model idle and verify `flex_idle` shrinks sequence KV & opportunistic caches back to floor!
    ledger.mark_model_idle(&req.model_id, true);
    let flexed_bytes = ledger.flex_idle(Some(&req.model_id));
    assert!(
        flexed_bytes > 0,
        "flex_idle must reclaim excess idle sequence KV bytes above min_ctx floor"
    );

    // Step 6 safety checks: transactional rollback on `ContextLengthExceeded` and `CapacityShortage`.
    let used_before_fail = ledger.used_bytes(PhysicalStoreKind::DeviceVram);
    let mut ctx_exceed_req = req.clone();
    ctx_exceed_req.prompt_tokens = 300_000;
    let ctx_err = ledger.negotiate_admission(&ctx_exceed_req).unwrap_err();
    assert!(matches!(ctx_err, Error::ContextLengthExceeded { .. }));
    assert_eq!(
        ledger.used_bytes(PhysicalStoreKind::DeviceVram),
        used_before_fail,
        "failed admission must roll back cleanly without mutating ledger"
    );

    let mut huge_req = req.clone();
    huge_req.model_id = "impossible_dense".to_string();
    huge_req.shared_weights_bytes = 64 * GIB;
    let cap_err = ledger.negotiate_admission(&huge_req).unwrap_err();
    assert!(matches!(cap_err, Error::CapacityShortage { .. }));
}

#[tokio::test]
async fn dram_pool_three_tier_cascading_spill_lz4_xxh3_verification_and_promotion() {
    use yggdryl::memory::{
        YGGDRAM_REMOTE_MAGIC, decode_remote_spill_frame, encode_remote_spill_frame,
    };
    use yggdryl::xxhash::xxh3_64;

    let tmp = TempDir::new().unwrap();
    let probe = test_probe(16 * 1024 * 1024 * 1024, None);
    let remote_dir = tmp.path().join("remote_s3_sim");
    let remote_prefix = Lrl::from_path(&remote_dir).to_string();

    // Tight 8 KiB RAM cap and 12 KiB local DiskDram cap so 5 KiB blocks cascade `Ram -> DiskDram -> RemoteS3`!
    let cfg = DramConfig {
        dram_dir: tmp.path().join("dram_local"),
        ram_cap_bytes: Some(8 * 1024),
        disk_cap_bytes: 12 * 1024,
        min_free_disk_bytes: 0,
        remote_spill_uri: Some(remote_prefix),
        compress_remote_spill: true,
        promote_after_hits: 2,
        stream_batch: StreamBatchConfig::small(),
        ..DramConfig::default()
    };
    let dram = DramPool::open(cfg, probe).unwrap();
    assert!(!dram.session_id().is_empty());

    let make_block = |tag: u8| -> Vec<u8> {
        (0..(5 * 1024))
            .map(|i| tag.wrapping_add(((i / 64) % 13) as u8))
            .collect()
    };
    let b1 = make_block(0x10);
    let b2 = make_block(0x20);
    let b3 = make_block(0x30);
    let b4 = make_block(0x40);

    dram.put("block_1", &b1, None).await.unwrap();
    assert_eq!(dram.tier_of("block_1"), Some(MemoryTier::Ram));

    dram.put("block_2", &b2, None).await.unwrap();
    assert_eq!(dram.tier_of("block_1"), Some(MemoryTier::DiskDram));
    assert_eq!(dram.tier_of("block_2"), Some(MemoryTier::Ram));

    dram.put("block_3", &b3, None).await.unwrap();
    assert_eq!(dram.tier_of("block_1"), Some(MemoryTier::DiskDram));
    assert_eq!(dram.tier_of("block_2"), Some(MemoryTier::DiskDram));
    assert_eq!(dram.tier_of("block_3"), Some(MemoryTier::Ram));

    // Inserting block_4 spills block_3 to DiskDram (would hit 15 KiB > 12 KiB disk cap),
    // automatically evicting coldest DiskDram block (`block_1`) to `MemoryTier::RemoteS3`!
    dram.put("block_4", &b4, None).await.unwrap();
    assert_eq!(dram.tier_of("block_1"), Some(MemoryTier::RemoteS3));
    assert_eq!(dram.tier_of("block_2"), Some(MemoryTier::DiskDram));
    assert_eq!(dram.tier_of("block_3"), Some(MemoryTier::DiskDram));
    assert_eq!(dram.tier_of("block_4"), Some(MemoryTier::Ram));

    let st = dram.stats();
    assert_eq!(st.ram_entries, 1);
    assert_eq!(st.disk_entries, 2);
    assert_eq!(st.s3_entries, 1);
    assert_eq!(st.s3_bytes, b1.len() as u64);
    assert!(st.s3_spills >= 1);

    // Inspect the raw `YGGDRAM1` + `uncompressed_len: u64` + `xxh3_64: u64` + LZ4 frame on RemoteS3!
    let remote_b1_uri = dram.uri_of("block_1").expect("remote URI for block_1");
    assert!(remote_b1_uri.path().ends_with("block_1.dram.lz4"));
    assert!(remote_b1_uri.path().contains(dram.session_id()));

    let raw_frame = remote_b1_uri.read_bytes().await.unwrap();
    assert_eq!(&raw_frame[..8], &YGGDRAM_REMOTE_MAGIC);
    assert!(
        raw_frame.len() < b1.len(),
        "LZ4 remote spill frame ({}) must be smaller than raw payload ({})",
        raw_frame.len(),
        b1.len()
    );
    let mut len_le = [0u8; 8];
    len_le.copy_from_slice(&raw_frame[8..16]);
    assert_eq!(u64::from_le_bytes(len_le), b1.len() as u64);

    let mut hash_le = [0u8; 8];
    hash_le.copy_from_slice(&raw_frame[16..24]);
    assert_eq!(u64::from_le_bytes(hash_le), xxh3_64(&b1));

    // Verify `xxh3_64` tampering detection rejects corrupted frames deterministically!
    let mut corrupted = encode_remote_spill_frame(&b1, true).unwrap();
    corrupted[16] ^= 0xFF;
    assert!(decode_remote_spill_frame(&corrupted, true).is_err());

    // Free DiskDram headroom (while RAM remains occupied by `block_4`) and read `block_1`:
    // hit #1 (< promote_after_hits=2) transparently fetches from RemoteS3, verifies xxh3_64,
    // LZ4-decompresses, and promotes `RemoteS3 -> DiskDram`!
    assert!(dram.remove("block_2").await.unwrap());
    let fetched_1 = dram
        .get_mmap("block_1")
        .await
        .unwrap()
        .expect("block_1 fetched from RemoteS3");
    assert_eq!(fetched_1.as_slice(), b1.as_slice());
    drop(fetched_1);
    assert_eq!(dram.tier_of("block_1"), Some(MemoryTier::DiskDram));
    assert!(dram.stats().s3_promotions >= 1);
    assert!(
        !remote_b1_uri.exists().await.unwrap(),
        "remote object must be cleaned up on promotion to DiskDram"
    );

    // Free RAM headroom (`block_4`) and read `block_1` again (hit #2 >= promote_after_hits=2):
    // transparently promotes `DiskDram -> Ram`!
    assert!(dram.remove("block_4").await.unwrap());
    let fetched_2 = dram
        .get_mmap("block_1")
        .await
        .unwrap()
        .expect("block_1 promoted to Ram");
    assert_eq!(fetched_2.as_slice(), b1.as_slice());
    assert_eq!(dram.tier_of("block_1"), Some(MemoryTier::Ram));
    assert!(dram.stats().total_promotions >= 1);
}

#[tokio::test]
async fn dram_pool_startup_gc_on_open_and_shutdown_cleanup_remove_local_and_remote_artifacts() {
    let tmp = TempDir::new().unwrap();
    let dram_dir = tmp.path().join("dram_gc_session");
    std::fs::create_dir_all(&dram_dir).unwrap();

    // Seed orphaned `.dram` files from prior crashed runs + a stale `duckdb_tmp` spill directory BEFORE `DramPool::open`!
    let orphan_1 = dram_dir.join("01900000-0000-7000-8000-deadbeef0001__old_chunk.dram");
    let orphan_2 = dram_dir.join("untracked_crash.dram");
    let duckdb_tmp = dram_dir.join("duckdb_tmp");
    std::fs::create_dir_all(&duckdb_tmp).unwrap();
    let stale_spill = duckdb_tmp.join("tmp_sort_run.tmp");

    std::fs::write(&orphan_1, vec![0x55u8; 2048]).unwrap();
    std::fs::write(&orphan_2, vec![0x66u8; 1024]).unwrap();
    std::fs::write(&stale_spill, vec![0x77u8; 4096]).unwrap();

    let probe = test_probe(16 * 1024 * 1024 * 1024, None);
    let remote_prefix = "mem://dram_shutdown_s3/spill".to_string();
    let cfg = DramConfig {
        dram_dir: dram_dir.clone(),
        ram_cap_bytes: Some(4 * 1024),
        disk_cap_bytes: 4 * 1024,
        min_free_disk_bytes: 0,
        remote_spill_uri: Some(remote_prefix.clone()),
        startup_gc_on_open: true,
        startup_gc_stale_secs: 0,
        ..DramConfig::default()
    };

    let dram = DramPool::open(cfg, probe).unwrap();
    assert!(!orphan_1.exists(), "startup_gc_cleanup must sweep dead-session .dram files");
    assert!(!orphan_2.exists(), "startup_gc_cleanup must sweep unprefixed orphan .dram files");
    assert!(!duckdb_tmp.exists(), "startup_gc_cleanup must sweep stale duckdb_tmp directory");

    let open_stats = dram.stats();
    assert!(
        open_stats.startup_gc_reclaimed_bytes >= (2048 + 1024 + 4096),
        "expected >= 7168 startup GC reclaimed bytes, got {}",
        open_stats.startup_gc_reclaimed_bytes
    );
    assert!(open_stats.startup_gc_files_removed >= 3);

    // Populate allocations across all 3 tiers (`Ram`, `DiskDram`, `RemoteS3`)
    dram.put("s3_item", &vec![0x11u8; 3 * 1024], None)
        .await
        .unwrap();
    dram.put("disk_item", &vec![0x22u8; 3 * 1024], None)
        .await
        .unwrap();
    dram.put("ram_item", &vec![0x33u8; 3 * 1024], None)
        .await
        .unwrap();

    assert_eq!(dram.tier_of("s3_item"), Some(MemoryTier::RemoteS3));
    assert_eq!(dram.tier_of("disk_item"), Some(MemoryTier::DiskDram));
    assert_eq!(dram.tier_of("ram_item"), Some(MemoryTier::Ram));

    let s3_uri = dram.uri_of("s3_item").unwrap();
    let disk_uri = dram.uri_of("disk_item").unwrap();
    assert!(s3_uri.exists().await.unwrap());
    assert!(disk_uri.exists().await.unwrap());

    // Execute `shutdown_cleanup` and verify all local `.dram` and remote `<session_id>/*` objects are deleted!
    let shut_rep = dram.shutdown_cleanup().await.unwrap();
    assert!(shut_rep.reclaimed_bytes >= 9 * 1024);
    assert!(shut_rep.orphans_swept >= 1);
    assert!(shut_rep.remote_removed >= 1);
    assert!(!s3_uri.exists().await.unwrap());
    assert!(!disk_uri.exists().await.unwrap());

    let after_stats = dram.stats();
    assert_eq!(after_stats.ram_entries, 0);
    assert_eq!(after_stats.disk_entries, 0);
    assert_eq!(after_stats.s3_entries, 0);
}

#[tokio::test]
async fn dram_pool_defragment_and_rebalance_compacts_buffers_and_rebalances_across_all_three_tiers() {
    let tmp = TempDir::new().unwrap();
    let probe = test_probe(16 * 1024 * 1024 * 1024, None);

    let cfg = DramConfig {
        dram_dir: tmp.path().join("dram_defrag"),
        ram_cap_bytes: Some(8 * 1024),
        disk_cap_bytes: 8 * 1024,
        min_free_disk_bytes: 0,
        remote_spill_uri: Some("mem://dram_defrag_s3/bucket".to_string()),
        promote_after_hits: 2,
        defrag_slack_threshold_ratio: 0.25,
        stream_batch: StreamBatchConfig::small(),
        ..DramConfig::default()
    };
    let dram = DramPool::open(cfg, probe).unwrap();

    // 1. Verify `RamStore` excess Vec capacity compaction (`1 KiB` len inside `16 KiB` capacity -> 93.75% slack)
    let mut slack_vec = Vec::with_capacity(16 * 1024);
    slack_vec.extend_from_slice(&[0x99u8; 1024]);
    dram.put_owned("slack_buf", slack_vec, None).await.unwrap();
    let compact_rep = dram.defragment_and_rebalance().await.unwrap();
    assert_eq!(compact_rep.compacted_ram_entries, 1);
    assert!(compact_rep.compacted_ram_slack_bytes >= 15 * 1024);
    dram.remove("slack_buf").await.unwrap();

    // 2. Populate 3 blocks (5 KiB each) across `RemoteS3`, `DiskDram`, and `Ram`:
    let payload_hot: Vec<u8> = (0..(5 * 1024)).map(|i| ((i % 97) as u8) ^ 0xA5).collect();
    let payload_warm: Vec<u8> = (0..(5 * 1024)).map(|i| ((i % 89) as u8) ^ 0x5A).collect();
    let payload_cold: Vec<u8> = (0..(5 * 1024)).map(|i| ((i % 83) as u8) ^ 0x3C).collect();

    dram.put("hot_in_s3", &payload_hot, None).await.unwrap();
    dram.put("warm_in_disk", &payload_warm, None).await.unwrap();
    dram.put("cold_in_ram", &payload_cold, None).await.unwrap();

    assert_eq!(dram.tier_of("hot_in_s3"), Some(MemoryTier::RemoteS3));
    assert_eq!(dram.tier_of("warm_in_disk"), Some(MemoryTier::DiskDram));
    assert_eq!(dram.tier_of("cold_in_ram"), Some(MemoryTier::Ram));

    // Touch `hot_in_s3` twice (`hits = 2 >= promote_after_hits`) and `warm_in_disk` once (`hits = 1`),
    // leaving `cold_in_ram` untouched (`hits = 0`). Because both Ram (5/8 KiB) and DiskDram (5/8 KiB)
    // lack free room for another 5 KiB block, `get_mmap` cannot promote without evicting colder blocks!
    let _ = dram.get_mmap("hot_in_s3").await.unwrap().unwrap();
    let _ = dram.get_mmap("hot_in_s3").await.unwrap().unwrap();
    let _ = dram.get_mmap("warm_in_disk").await.unwrap().unwrap();
    assert_eq!(dram.tier_of("hot_in_s3"), Some(MemoryTier::RemoteS3));

    // Run `defragment_and_rebalance`: resolves the temperature inversion across all 3 tiers!
    let reb_rep = dram.defragment_and_rebalance().await.unwrap();
    assert!(reb_rep.promoted_to_ram >= 1);
    assert!(reb_rep.demoted_ram_to_disk >= 1);
    assert!(reb_rep.rebalanced_bytes >= 10 * 1024);

    assert_eq!(dram.tier_of("hot_in_s3"), Some(MemoryTier::Ram));
    assert_eq!(dram.tier_of("warm_in_disk"), Some(MemoryTier::DiskDram));
    assert_eq!(dram.tier_of("cold_in_ram"), Some(MemoryTier::RemoteS3));

    // Data integrity remains 100% intact across all 3 rebalanced tiers!
    assert_eq!(
        dram.get_mmap("hot_in_s3").await.unwrap().unwrap().as_slice(),
        payload_hot.as_slice()
    );
    assert_eq!(
        dram.get_mmap("warm_in_disk").await.unwrap().unwrap().as_slice(),
        payload_warm.as_slice()
    );
    assert_eq!(
        dram.get_mmap("cold_in_ram").await.unwrap().unwrap().as_slice(),
        payload_cold.as_slice()
    );
    assert!(dram.stats().defragmentations >= 2);
}

#[test]
fn worker_resource_bounds_adapts_supervisor_memory_limits_threads_and_prefill_under_ram_pressure() {
    use yggdryl::engine::{EngineSupervisor, WorkerResourceBounds};
    use yggdryl::hardware::{DeviceTopology, PhysicalStoreKind};
    use yggdryl::model::{BaseModel, ModelPresets};

    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * 1024 * 1024;

    let bounds = WorkerResourceBounds::default();
    assert!((bounds.max_ram_fraction - 0.78).abs() < 1e-9);
    assert!((bounds.max_vram_fraction - 0.90).abs() < 1e-9);
    assert_eq!(bounds.min_free_os_ram_bytes, GIB);
    assert_eq!(bounds.min_threads, 1);
    assert_eq!(bounds.max_prefill_chunk_size, 512);
    assert_eq!(bounds.min_context_tokens, 256);
    assert!(bounds.auto_scale_to_worker);

    // Constrained worker topology: 8 GiB total RAM, ~2.0 GiB currently free -> high RAM pressure!
    let constrained_topo = DeviceTopology::synthetic_cpu_only(
        8 * GIB,
        2050 * MIB,
        32.0,
        128 * GIB,
        3.5,
    );
    let sup = EngineSupervisor::with_topology(constrained_topo);
    let applied = sup.apply_worker_bounds(&bounds);

    assert!(applied.high_ram_pressure);
    assert!(applied.recommended_prefill_chunk_size <= 128);
    assert!(applied.recommended_threads < 8 && applied.recommended_threads >= 1);
    assert_eq!(applied.memory_limits.ram_reserve_bytes, Some(GIB));

    // Guarantees >= 1 GiB OS safety floor while admitting larger local models (`smollm2-360m-q4`, `qwen2.5-0.5b-q4`, `qwen2.5-1.5b-q4`) safely!
    let ledger_cap = sup
        .with_ledger(|l| l.capacity_bytes(PhysicalStoreKind::HostRam))
        .unwrap();
    assert!(ledger_cap <= 1350 * MIB);

    let smol_360m = ModelPresets::smollm2_360m_q4();
    let res_360m = sup.admit_model(smol_360m.spec(), 128, 128).unwrap();
    assert!(res_360m.committed_bytes > 0);
    sup.mark_model_idle(&smol_360m.spec().id, true);

    let mut qwen_1_5b_spec = ModelPresets::qwen25_0_5b_q4().into_spec();
    qwen_1_5b_spec.id = "qwen2.5-1.5b-q4".to_string();
    qwen_1_5b_spec.params_millions = 1_500;
    let res_1_5b = sup.admit_model(&qwen_1_5b_spec, 128, 128).unwrap();
    assert!(
        res_1_5b.evicted_idle_models.contains(&"smollm2-360m-q4".to_string()),
        "MemoryLedger must auto-evict idle 360M model so 1.5B fits inside WorkerResourceBounds without OOM"
    );
    let (committed, _cache) = sup.ledger_usage_totals();
    assert!(committed <= ledger_cap);
}

