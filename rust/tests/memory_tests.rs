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

    // Reopen fresh from `.arrow` IPC file via mmap and verify persisted records & similarity recall
    let reopened = ArrowMemoryStore::open(arrow_uri, cfg, None).await.unwrap();
    assert_eq!(reopened.stats().total_records, rep.records_after);

    let hits = reopened.recall("BaseURI async streaming", Some(ContextCategory::Coding), 2);
    assert!(!hits.is_empty());
    assert!(hits[0].content.contains("BaseURI"));
}
