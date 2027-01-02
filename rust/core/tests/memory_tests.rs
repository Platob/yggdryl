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
