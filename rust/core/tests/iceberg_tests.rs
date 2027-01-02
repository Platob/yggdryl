//! Isolated integration tests for the dedicated Apache Iceberg Format Version 3 (`format-version: 3`)
//! module (`yggdryl::iceberg`):
//! - `Scheme::Iceberg`, `IcebergUri` (`iceberg://`, `ice://`, `iceberg3://`), `URL::Iceberg`, and `URN` round-trip
//! - True incremental streaming `BaseURI::write_stream` <-> `read_stream` with Arrow IPC `RecordBatch`es
//! - Iceberg v3 specification: `format_version == 3`, `Variant` & `TimestamptzNs` types, row lineage (`next_row_id`),
//!   hourly partitioning (`hour=YYYY-MM-DD-HH`), zone-map pruning, and columnar projection pushdown
//! - Named branches, fast-forward & 3-way `merge_branch`, `rollback_branch`, and `as_of_timestamp_ns` time-travel
//! - Iceberg v3 unified binary `DeletionVector`s (`delete_by_ids`), concurrent OCC commits, `compact_branch`,
//!   multi-branch `expire_snapshots`, and `StorageIcebergCatalog` (Local Disk `Lrl` + RAM `Mrl`).

use std::collections::BTreeSet;
use std::sync::Arc;

use arrow_array::{Array, StringArray};
use futures_util::StreamExt;
use tempfile::TempDir;

use yggdryl::iceberg::{
    BaseIcebergCatalog, ICEBERG_FORMAT_VERSION_V3, IcebergConfig, IcebergScanRequest, IcebergSchema,
    IcebergTable, IcebergType, IcebergUri, NANOS_PER_HOUR, StorageIcebergCatalog,
    monotonic_now_ns,
};
use yggdryl::memory::{
    ContextCategory, MemoryRecord, VariantValue, arrow_batches_to_byte_stream,
    byte_stream_to_arrow_batches, encode_records_to_batch, memory_arrow_schema,
};
use yggdryl::uri::{BaseURI, Lrl, Mrl, Scheme, StreamBatchConfig, URI, URL};

#[tokio::test]
async fn iceberg_uri_scheme_urn_and_streaming_arrow_ipc_round_trip() {
    let tmp = TempDir::new().unwrap();
    let warehouse_path = tmp.path().join("ice_warehouse");
    let table_url = URL::from_local_path(&warehouse_path.join("ai").join("audit_events"));

    // Construct `IcebergUri` from physical table URL + branch
    let ice_uri = IcebergUri::from_table_url(&table_url, Some("exp_v3")).unwrap();
    assert_eq!(ice_uri.scheme_kind(), Scheme::Iceberg);
    assert_eq!(ice_uri.branch(), "exp_v3");
    assert!(ice_uri.canonical_string().starts_with("iceberg://local/"));

    // Generic `URI::parse` & `URL::parse` & `to_urn` round-trip (`iceberg://` and `ice://` aliases)
    let parsed_generic = URI::parse(&ice_uri.to_string()).unwrap();
    assert_eq!(parsed_generic.scheme_kind(), Scheme::Iceberg);
    assert!(parsed_generic.as_iceberg().is_some());
    assert_eq!(parsed_generic.canonical_string(), ice_uri.canonical_string());

    let urn = parsed_generic.to_urn().unwrap();
    assert!(urn.to_string().starts_with("urn:yggdryl:iceberg:"));

    // True incremental Arrow IPC streaming write -> streaming read directly through `BaseURI`!
    let schema = memory_arrow_schema(16);
    let mut batches = Vec::new();
    for i in 0..3 {
        let recs = vec![
            MemoryRecord::new_memory(
                &format!("Streamed Iceberg Arrow record #{i}a"),
                Some(ContextCategory::Coding),
                0.8,
                None,
                "exp_v3",
                16,
            ),
            MemoryRecord::new_memory(
                &format!("Streamed Iceberg Arrow record #{i}b"),
                Some(ContextCategory::SystemOps),
                0.9,
                None,
                "exp_v3",
                16,
            ),
        ];
        batches.push(encode_records_to_batch(&recs, 16).unwrap());
    }

    let batch_cfg = StreamBatchConfig::small();
    let in_stream = futures_util::stream::iter(batches.into_iter().map(Ok));
    let byte_stream = arrow_batches_to_byte_stream(Arc::clone(&schema), Box::pin(in_stream), 2);

    let bytes_written = parsed_generic
        .write_stream(byte_stream, &batch_cfg)
        .await
        .unwrap();
    assert!(bytes_written > 0);
    assert!(parsed_generic.exists().await.unwrap());

    // Stream back via `BaseURI::read_stream` -> incremental `StreamDecoder`
    let read_bytes = parsed_generic.read_stream(&batch_cfg).await.unwrap();
    let mut decoded_stream = byte_stream_to_arrow_batches(read_bytes);
    let mut total_rows = 0usize;
    while let Some(b) = decoded_stream.next().await {
        total_rows += b.unwrap().num_rows();
    }
    assert_eq!(total_rows, 6);
}

#[tokio::test]
async fn iceberg_v3_branches_merges_deletion_vectors_time_travel_occ_compaction_and_cleanup() {
    let tmp = TempDir::new().unwrap();
    let catalog = StorageIcebergCatalog::new(
        "local_test",
        URL::Lrl(Lrl::from_path(&tmp.path().join("warehouse"))),
    );

    let schema = memory_arrow_schema(16);
    // Verify Arrow <-> Iceberg v3 schema preserves v3 `Variant` and `TimestamptzNs` types
    let ice_schema = IcebergSchema::from_arrow_schema(1, &schema);
    assert!(
        ice_schema
            .fields
            .iter()
            .any(|f| f.name == "variant_meta" && f.field_type == IcebergType::Variant)
    );
    assert!(
        ice_schema
            .fields
            .iter()
            .any(|f| f.name == "created_at_ns" && f.field_type == IcebergType::TimestamptzNs)
    );

    let cfg = IcebergConfig {
        chunk_size_rows: 3,
        auto_commit_rows: 3,
        hourly_partitioned: true,
        min_snapshots_to_keep: 2,
        ..IcebergConfig::default()
    };
    let table = catalog
        .load_or_create_table(&["yggdryl", "ai"], "memories", Arc::clone(&schema), cfg)
        .await
        .unwrap();

    assert_eq!(table.metadata().format_version, ICEBERG_FORMAT_VERSION_V3);

    // 1. Append 5 records across 2 hours on `main` -> chunked into `<= 3` rows per Arrow chunk file
    let t0 = monotonic_now_ns() - 2 * NANOS_PER_HOUR;
    let mut main_recs = Vec::new();
    for i in 0..5 {
        let ts = t0 + ((i / 3) as i64) * NANOS_PER_HOUR + (i as i64) * 100_000;
        let mut r = MemoryRecord::new_memory(
            &format!("Main record {i}"),
            Some(ContextCategory::Knowledge),
            0.75,
            None,
            "main",
            16,
        )
        .with_timestamp_ns(ts)
        .with_variant(VariantValue::object().with("idx", i as i64));
        r.id = format!("rec_main_{i}");
        main_recs.push(r);
    }
    let auto_snap = table
        .append_batch("main", encode_records_to_batch(&main_recs, 16).unwrap())
        .await
        .unwrap();
    let snap_main_1 = table
        .flush_branch("main")
        .await
        .unwrap()
        .or(auto_snap)
        .expect("snap1");
    assert!(table.metadata().next_row_id >= 5, "v3 next_row_id lineage must advance");
    let ts_after_snap1 = monotonic_now_ns();

    // 2. Fork branch `alpha` and `beta` from `main` for 3-way merge testing!
    let _ = table.create_branch("alpha", Some("main")).await.unwrap();
    let _ = table.create_branch("beta", Some("main")).await.unwrap();

    let mut r_alpha = MemoryRecord::new_memory(
        "Alpha exclusive insight",
        Some(ContextCategory::Coding),
        0.9,
        None,
        "alpha",
        16,
    );
    r_alpha.id = "rec_alpha_1".to_string();
    table
        .append_batch("alpha", encode_records_to_batch(&[r_alpha], 16).unwrap())
        .await
        .unwrap();
    table.flush_branch("alpha").await.unwrap();

    let mut r_beta = MemoryRecord::new_memory(
        "Beta exclusive insight",
        Some(ContextCategory::Math),
        0.9,
        None,
        "beta",
        16,
    );
    r_beta.id = "rec_beta_1".to_string();
    table
        .append_batch("beta", encode_records_to_batch(&[r_beta], 16).unwrap())
        .await
        .unwrap();
    table.flush_branch("beta").await.unwrap();

    // Fast-forward merge `alpha` -> `main`, then 3-way merge `beta` -> `main`!
    assert!(table.merge_branch("alpha", "main").await.unwrap().is_some());
    assert!(table.merge_branch("beta", "main").await.unwrap().is_some());

    let merged_batches = table
        .scan_batches(IcebergScanRequest {
            branch: "main".to_string(),
            projection: Some(vec![0]), // project ONLY `id` column (`idx = 0`)
            ..IcebergScanRequest::default()
        })
        .await
        .unwrap();
    let merged_ids: BTreeSet<String> = merged_batches
        .iter()
        .flat_map(|b| {
            let col = b.column(0).as_any().downcast_ref::<StringArray>().unwrap();
            (0..col.len()).map(move |i| col.value(i).to_string())
        })
        .collect();
    assert_eq!(merged_ids.len(), 7); // 5 main + 1 alpha + 1 beta
    assert!(merged_ids.contains("rec_alpha_1"));
    assert!(merged_ids.contains("rec_beta_1"));

    // 3. Time-travel (`snapshot_id` & `as_of_timestamp_ns`) back to `snap_main_1` -> must see exactly 5 rows!
    let tt_batches = table
        .scan_batches(IcebergScanRequest {
            branch: "main".to_string(),
            snapshot_id: Some(snap_main_1),
            projection: Some(vec![0]),
            ..IcebergScanRequest::default()
        })
        .await
        .unwrap();
    let tt_rows: usize = tt_batches.iter().map(|b| b.num_rows()).sum();
    assert_eq!(tt_rows, 5);

    let as_of_batches = table
        .scan_batches(IcebergScanRequest {
            branch: "main".to_string(),
            as_of_timestamp_ns: Some(ts_after_snap1),
            projection: Some(vec![0]),
            ..IcebergScanRequest::default()
        })
        .await
        .unwrap();
    let as_of_rows: usize = as_of_batches.iter().map(|b| b.num_rows()).sum();
    assert_eq!(as_of_rows, 5);

    // 4. Iceberg v3 Unified Binary Deletion Vectors (`delete_by_ids`) without rewriting data files!
    let del_set: BTreeSet<String> = ["rec_main_1".to_string(), "rec_main_3".to_string()]
        .into_iter()
        .collect();
    let deleted = table.delete_by_ids("main", 0, &del_set).await.unwrap();
    assert_eq!(deleted, 2);

    let post_del_batches = table
        .scan_batches(IcebergScanRequest {
            branch: "main".to_string(),
            projection: Some(vec![0]),
            ..IcebergScanRequest::default()
        })
        .await
        .unwrap();
    let post_del_rows: usize = post_del_batches.iter().map(|b| b.num_rows()).sum();
    assert_eq!(post_del_rows, 5); // 7 - 2 deleted = 5 live rows!

    // 5. Concurrent multi-task OCC writers on RAM-backed `StorageIcebergCatalog` (`URL::Mrl`)
    let ram_cat = StorageIcebergCatalog::new(
        "ram_test",
        URL::Mrl(Mrl::new("ice_ram_wh", "warehouse").unwrap()),
    );
    let ram_table: Arc<IcebergTable> = ram_cat
        .load_or_create_table(
            &["ns"],
            "concurrent_tbl",
            Arc::clone(&schema),
            IcebergConfig::default(),
        )
        .await
        .unwrap();
    let mut handles = Vec::new();
    for worker in 0..4 {
        let t_clone = Arc::clone(&ram_table);
        handles.push(tokio::spawn(async move {
            let mut r = MemoryRecord::new_memory(
                &format!("Concurrent worker {worker}"),
                Some(ContextCategory::SystemOps),
                0.8,
                None,
                "main",
                16,
            );
            r.id = format!("occ_{worker}");
            t_clone
                .append_batch("main", encode_records_to_batch(&[r], 16).unwrap())
                .await
                .unwrap();
            t_clone.flush_branch("main").await.unwrap();
        }));
    }
    for h in handles {
        h.await.unwrap();
    }
    let occ_rows: usize = ram_table
        .scan_batches(IcebergScanRequest::on_branch("main"))
        .await
        .unwrap()
        .iter()
        .map(|b| b.num_rows())
        .sum();
    assert_eq!(occ_rows, 4);

    // 6. Compaction (materializes v3 Deletion Vectors & merges small hourly chunks) + Snapshot Cleanup!
    let comp = table.compact_branch("main").await.unwrap();
    assert!(comp.deletion_vectors_applied >= 1);
    assert_eq!(comp.rows_compacted, 5);

    let cleanup = table.expire_snapshots(1, None).await.unwrap();
    assert!(cleanup.snapshots_expired >= 1);
    // Live data across all active branches (`main`, `alpha`, `beta`) remains 100% readable!
    let final_main_rows: usize = table
        .scan_batches(IcebergScanRequest::on_branch("main"))
        .await
        .unwrap()
        .iter()
        .map(|b| b.num_rows())
        .sum();
    assert_eq!(final_main_rows, 5);
}

#[tokio::test]
async fn iceberg_v3_row_level_predicate_parity_across_uncommitted_memtable_and_committed_chunks() {
    use yggdryl::memory::{ContextCategory, MemoryRecordKind};

    let tmp = TempDir::new().unwrap();
    let catalog = StorageIcebergCatalog::new(
        "pred_test",
        URL::Lrl(Lrl::from_path(&tmp.path().join("pred_warehouse"))),
    );
    let schema = memory_arrow_schema(16);
    let cfg = IcebergConfig {
        chunk_size_rows: 16,
        auto_commit_rows: 64, // keep rows uncommitted in BranchMemTable until explicit flush!
        hourly_partitioned: true,
        ..IcebergConfig::default()
    };
    let table = catalog
        .load_or_create_table(&["ai"], "predicate_parity", Arc::clone(&schema), cfg)
        .await
        .unwrap();

    let base_ts = monotonic_now_ns();
    let mut r_user = MemoryRecord::new_memory(
        "User prompt (non-trainable)",
        Some(ContextCategory::Coding),
        0.5,
        None,
        "main",
        16,
    )
    .with_kind(MemoryRecordKind::UserTurn)
    .with_timestamp_ns(base_ts);
    r_user.id = "u_turn".to_string();

    let mut r_asst = MemoryRecord::new_memory(
        "Assistant SFT response (trainable)",
        Some(ContextCategory::Coding),
        0.95,
        None,
        "main",
        16,
    )
    .with_kind(MemoryRecordKind::AssistantTurn)
    .with_training_pair(
        "How does Iceberg v3 work?",
        "Hourly Arrow chunks + branches.",
        0.95,
        1.0,
    )
    .with_timestamp_ns(base_ts + 500_000);
    r_asst.id = "a_turn".to_string();

    let mut r_math = MemoryRecord::new_memory(
        "Math domain fact",
        Some(ContextCategory::Math),
        0.9,
        None,
        "main",
        16,
    )
    .with_timestamp_ns(base_ts + 1_000_000);
    r_math.id = "m_fact".to_string();

    // Append all 3 into the SAME hour and keep them UNCOMMITTED in `BranchMemTable` first!
    let snap = table
        .append_batch(
            "main",
            encode_records_to_batch(&[r_user, r_asst, r_math], 16).unwrap(),
        )
        .await
        .unwrap();
    assert!(snap.is_none(), "must remain uncommitted in BranchMemTable before flush");

    let collect_ids = |batches: Vec<arrow_array::RecordBatch>| -> Vec<String> {
        let mut out = Vec::new();
        for b in batches {
            assert_eq!(b.num_columns(), 1, "projection=[0] must return strictly 1 column");
            let col = b.column(0).as_any().downcast_ref::<StringArray>().unwrap();
            for i in 0..col.len() {
                out.push(col.value(i).to_string());
            }
        }
        out.sort();
        out
    };

    // Verify exact row-level predicates BEFORE flush (uncommitted MemTable) AND AFTER flush
    // (mixed single committed hourly Arrow chunk file) while projecting ONLY `id` (`projection = [0]`)!
    for phase in ["uncommitted_memtable", "committed_hourly_chunk"] {
        // 1. `training_only = true` -> excludes `u_turn`, keeps `a_turn` and `m_fact`
        let train_ids = collect_ids(
            table
                .scan_batches(IcebergScanRequest {
                    branch: "main".to_string(),
                    projection: Some(vec![0]),
                    training_only: true,
                    ..IcebergScanRequest::default()
                })
                .await
                .unwrap(),
        );
        assert_eq!(
            train_ids,
            vec!["a_turn".to_string(), "m_fact".to_string()],
            "training_only parity failed in phase={phase}"
        );

        // 2. `category_code = Math` -> keeps ONLY `m_fact`
        let math_ids = collect_ids(
            table
                .scan_batches(IcebergScanRequest {
                    branch: "main".to_string(),
                    projection: Some(vec![0]),
                    category_code: Some(ContextCategory::Math.to_code()),
                    ..IcebergScanRequest::default()
                })
                .await
                .unwrap(),
        );
        assert_eq!(
            math_ids,
            vec!["m_fact".to_string()],
            "category_code parity failed in phase={phase}"
        );

        // 3. `kinds_mask = AssistantTurn` -> keeps ONLY `a_turn`
        let kind_ids = collect_ids(
            table
                .scan_batches(IcebergScanRequest {
                    branch: "main".to_string(),
                    projection: Some(vec![0]),
                    kinds_mask: Some(1u32 << MemoryRecordKind::AssistantTurn.to_code()),
                    ..IcebergScanRequest::default()
                })
                .await
                .unwrap(),
        );
        assert_eq!(
            kind_ids,
            vec!["a_turn".to_string()],
            "kinds_mask parity failed in phase={phase}"
        );

        // 4. Intra-hour nanosecond timestamp window `[base_ts + 250_000, base_ts + 750_000]` -> keeps ONLY `a_turn`
        let ts_ids = collect_ids(
            table
                .scan_batches(IcebergScanRequest {
                    branch: "main".to_string(),
                    projection: Some(vec![0]),
                    min_timestamp_ns: Some(base_ts + 250_000),
                    max_timestamp_ns: Some(base_ts + 750_000),
                    ..IcebergScanRequest::default()
                })
                .await
                .unwrap(),
        );
        assert_eq!(
            ts_ids,
            vec!["a_turn".to_string()],
            "sub-hour timestamp range parity failed in phase={phase}"
        );

        if phase == "uncommitted_memtable" {
            let committed = table.flush_branch("main").await.unwrap();
            assert!(committed.is_some(), "flush_branch must commit single mixed hourly chunk");
        }
    }
}

#[tokio::test]
async fn iceberg_sql_expression_pushdown_prunes_chunks_and_collects_arrow_stats_metadata() {
    use arrow_array::{Int64Array, StringArray};
    use futures_util::StreamExt;
    use yggdryl::expr::{
        ARROW_FIELD_MAX_META_KEY, ARROW_FIELD_MIN_META_KEY, ARROW_STATS_PRUNED_FILES_META_KEY,
        ARROW_STATS_PRUNED_ROWS_META_KEY, ARROW_STATS_ROW_COUNT_META_KEY,
        ARROW_STATS_SCANNED_FILES_META_KEY, Expression,
    };
    use yggdryl::iceberg::NANOS_PER_HOUR;
    use yggdryl::memory::DEFAULT_EMBEDDING_DIM;

    let tmp = TempDir::new().expect("tempdir");
    let root_url = URL::from(Lrl::from_path(&tmp.path().join("sql_pushdown_iceberg")));
    let schema = memory_arrow_schema(DEFAULT_EMBEDDING_DIM);
    let table = IcebergTable::open_or_create(
        root_url,
        Arc::clone(&schema),
        IcebergConfig {
            chunk_size_rows: 10,
            auto_commit_rows: 1000,
            hourly_partitioned: true,
            enable_wal: false,
            ..IcebergConfig::default()
        },
    )
    .await
    .expect("open table");

    // Populate 6 distinct hourly partitions x 10 rows = 60 rows across 6 chunks!
    // Hours 0..3 are `Conversation` (quality 0.40), Hours 4..6 are `Coding` (quality 0.92).
    let base_ns: i64 = 1_767_225_600_000_000_000;
    for h in 0..6i64 {
        let mut recs = Vec::with_capacity(10);
        for i in 0..10i64 {
            let cat = if h >= 4 {
                ContextCategory::Coding
            } else {
                ContextCategory::Conversation
            };
            let mut r = MemoryRecord::new_memory(
                &format!("entry_h{h}_i{i}"),
                Some(cat),
                0.8,
                None,
                "main",
                DEFAULT_EMBEDDING_DIM,
            );
            r.id = format!("h{h}_i{i}");
            r.created_at_ns = base_ns + h * NANOS_PER_HOUR + i * 1_000_000;
            r.partition_hour = yggdryl::iceberg::epoch_hour_from_nanos(r.created_at_ns);
            r.quality_score = if h >= 4 { 0.92 } else { 0.40 };
            r.is_training_ready = h >= 4;
            recs.push(r);
        }
        let batch = encode_records_to_batch(&recs, DEFAULT_EMBEDDING_DIM).unwrap();
        table.append_batch("main", batch).await.unwrap();
    }
    table.flush_branch("main").await.unwrap();

    // 1. Zero-I/O `explain_sql` verifies 4 of 6 files (40 rows) are pruned via category + quality zone-maps!
    let sql = "SELECT id, summary, quality_score FROM memory \
               WHERE category = 'coding' AND quality_score >= 0.85 \
               ORDER BY created_at_ns DESC \
               LIMIT 3";
    let plan = table.explain_sql(sql).await.expect("explain_sql");
    assert_eq!(plan.files_total, 6);
    assert_eq!(plan.files_pruned, 4);
    assert_eq!(plan.pruned_rows, 40);
    assert_eq!(plan.files_scanned, 2);
    assert_eq!(plan.projected_columns.len(), 5); // Only [id, category, created_at_ns, quality_score, summary], not all 34!

    // 2. Execute `query_sql`: Top-K monotonic timestamp watermark scans ONLY 1 file (Hour 5 has 10 >= 3 rows!)
    //    and skips Hour 4 as well, bringing total runtime pruned files to 5 of 6!
    let mut stream = table.query_sql(sql).await.expect("query_sql");
    let out = stream.next().await.unwrap().unwrap();
    assert!(stream.next().await.is_none());
    assert_eq!(out.num_rows(), 3);

    let ids = out.column(0).as_any().downcast_ref::<StringArray>().unwrap();
    assert_eq!(ids.value(0), "h5_i9");
    assert_eq!(ids.value(1), "h5_i8");
    assert_eq!(ids.value(2), "h5_i7");

    let smeta = out.schema();
    assert_eq!(
        smeta
            .metadata()
            .get(ARROW_STATS_ROW_COUNT_META_KEY)
            .map(String::as_str),
        Some("3")
    );
    assert_eq!(
        smeta
            .metadata()
            .get(ARROW_STATS_SCANNED_FILES_META_KEY)
            .map(String::as_str),
        Some("1"),
        "Top-K monotonic watermark should scan ONLY 1 file (Hour 5) and skip Hour 4!"
    );
    assert_eq!(
        smeta
            .metadata()
            .get(ARROW_STATS_PRUNED_FILES_META_KEY)
            .map(String::as_str),
        Some("5")
    );
    assert_eq!(
        smeta
            .metadata()
            .get(ARROW_STATS_PRUNED_ROWS_META_KEY)
            .map(String::as_str),
        Some("50")
    );
    assert!(smeta.field(2).metadata().contains_key(ARROW_FIELD_MIN_META_KEY));
    assert!(smeta.field(2).metadata().contains_key(ARROW_FIELD_MAX_META_KEY));

    // 3. `SELECT COUNT(*)` projects 1 column and aggregates accurately
    let cnt_batches = table
        .query_batches(&Expression::parse_sql("SELECT COUNT(*) AS n FROM memory WHERE category = 'coding'").unwrap())
        .await
        .unwrap();
    let cnt = cnt_batches[0]
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .unwrap()
        .value(0);
    assert_eq!(cnt, 20);
}

#[tokio::test]
async fn test_iceberg_v3_properties_default_snapshot_isolation_concurrent_occ_retries_and_multi_transform_partitions() {
    use std::collections::BTreeMap;
    use arrow_array::{Int64Array, RecordBatch, TimestampNanosecondArray};
    use arrow_schema::{DataType, Field, Schema, TimeUnit};
    use tempfile::tempdir;
    use yggdryl::expr::Expression;
    use yggdryl::iceberg::{
        IsolationLevel, PROP_COMMIT_RETRY_NUM_RETRIES, PROP_ISOLATION_LEVEL, PartitionTransform,
    };
    use yggdryl::uuid_ext::{arrow_uuid_field, uuid_v7_now, uuids_to_arrow_array};

    let dir = tempdir().unwrap();
    let root_url = URL::from_local_path(&dir.path().join("concurrent_iceberg"));

    let schema = Arc::new(Schema::new(vec![
        arrow_uuid_field("event_uuid", false),
        Field::new("region", DataType::Utf8, false),
        Field::new("account_id", DataType::Int64, false),
        Field::new(
            "created_at_ns",
            DataType::Timestamp(TimeUnit::Nanosecond, Some("UTC".into())),
            false,
        ),
    ]));

    let cfg = IcebergConfig {
        chunk_size_rows: 16,
        auto_commit_rows: 4,
        hourly_partitioned: false,
        ..IcebergConfig::default()
    };

    let table = IcebergTable::open_or_create(root_url.clone(), Arc::clone(&schema), cfg.clone())
        .await
        .unwrap();

    // 1. Verify default isolation level is `IsolationLevel::Snapshot` & test `set_properties` / `remove_properties`!
    assert_eq!(
        table.effective_properties().isolation_level,
        IsolationLevel::Snapshot
    );
    assert_eq!(
        table.properties().get(PROP_ISOLATION_LEVEL).map(String::as_str),
        Some("snapshot")
    );

    table
        .set_properties(BTreeMap::from([
            (PROP_COMMIT_RETRY_NUM_RETRIES.to_string(), "16".to_string()),
            ("custom.owner".to_string(), "data-eng".to_string()),
        ]))
        .await
        .unwrap();
    assert_eq!(table.effective_properties().commit_num_retries, 16);
    assert_eq!(
        table.properties().get("custom.owner").map(String::as_str),
        Some("data-eng")
    );
    table
        .remove_properties(&["custom.owner".to_string()])
        .await
        .unwrap();
    assert!(!table.properties().contains_key("custom.owner"));

    // 2. Evolve partition spec to multi-transform: `Identity(region)` + `Bucket(4)(account_id)` + `Day(created_at_ns)`!
    let spec_id = table
        .update_partition_spec(vec![
            ("region".to_string(), PartitionTransform::Identity),
            ("account_id".to_string(), PartitionTransform::Bucket(4)),
            ("created_at_ns".to_string(), PartitionTransform::Day),
        ])
        .await
        .unwrap();
    assert!(spec_id >= 1);
    assert_eq!(table.partition_spec().fields.len(), 3);

    // 3. Spawn 6 separate `IcebergTable::open_existing` writer handles racing concurrently against the SAME storage root
    //    plus concurrent snapshot readers — under `Snapshot` isolation + kernel-atomic CAS rebasing, ZERO rows can be lost!
    let writers = 6usize;
    let rows_per_writer = 8usize;
    let mut join_set = tokio::task::JoinSet::new();
    for w in 0..writers {
        let u = root_url.clone();
        let c = cfg.clone();
        let sch = Arc::clone(&schema);
        join_set.spawn(async move {
            let handle = IcebergTable::open_existing(u, c).await.unwrap();
            let region = match w % 3 {
                0 => "EU",
                1 => "US",
                _ => "APAC",
            };
            let uuids: Vec<Option<uuid::Uuid>> =
                (0..rows_per_writer).map(|_| Some(uuid_v7_now())).collect();
            let regions: Vec<&str> = vec![region; rows_per_writer];
            let accts: Vec<i64> = (0..rows_per_writer)
                .map(|i| (w * 100 + i) as i64)
                .collect();
            let base_day_ns = 1_735_689_600_000_000_000i64 + ((w as i64 % 2) * 86_400_000_000_000);
            let ts: Vec<i64> = vec![base_day_ns; rows_per_writer];

            let batch = RecordBatch::try_new(
                sch,
                vec![
                    Arc::new(uuids_to_arrow_array(&uuids)),
                    Arc::new(StringArray::from(regions)),
                    Arc::new(Int64Array::from(accts)),
                    Arc::new(TimestampNanosecondArray::from(ts).with_timezone("UTC")),
                ],
            )
            .unwrap();
            handle.append_batch(yggdryl::iceberg::MAIN_BRANCH, batch)
                .await
                .unwrap();
            handle.flush_branch(yggdryl::iceberg::MAIN_BRANCH)
                .await
                .unwrap();
        });
    }

    while let Some(res) = join_set.join_next().await {
        res.unwrap();
    }

    // Open fresh reader handle and verify ALL `6 * 8 = 48` rows were preserved across concurrent OCC rebases!
    let verifier = IcebergTable::open_existing(root_url.clone(), cfg).await.unwrap();
    let all_batches = verifier
        .scan_batches(IcebergScanRequest::on_branch(yggdryl::iceberg::MAIN_BRANCH))
        .await
        .unwrap();
    let total_rows: usize = all_batches.iter().map(|b| b.num_rows()).sum();
    assert_eq!(
        total_rows,
        writers * rows_per_writer,
        "Snapshot isolation OCC rebase must preserve 100% of concurrent commits!"
    );

    // 4. Verify O(1) manifest partition pruning on `region = 'EU'` AND `account_id = 0` (`Bucket(4)`)!
    let eu_plan = verifier
        .explain_query(&Expression::parse_sql("SELECT * FROM tbl WHERE region = 'EU'").unwrap())
        .await
        .unwrap();
    assert!(
        eu_plan.files_pruned > 0,
        "Identity(region) partition transform must prune non-EU data files in O(1): {eu_plan:?}"
    );

    let bucket_plan = verifier
        .explain_query(&Expression::parse_sql("SELECT * FROM tbl WHERE account_id = 1").unwrap())
        .await
        .unwrap();
    assert!(
        bucket_plan.files_pruned > 0,
        "Bucket(4)(account_id) partition transform must prune non-matching bucket files in O(1): {bucket_plan:?}"
    );
}


