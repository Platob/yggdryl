//! Isolated domain integration & stress tests for `yggdryl::table` (`BaseTable`, `Table`,
//! all 9 structured formats in single-file & multi-part folder modes, Arrow metadata preservation,
//! optimistic error-driven auto-create, auto-cast on write, auto-add-columns schema evolution,
//! auto-spill mmap `DramTable`, and concurrent reader/writer safety).

use std::collections::HashMap;
use std::sync::Arc;

use arrow_array::{
    Array, BooleanArray, Float64Array, Int32Array, Int64Array, RecordBatch, StringArray,
    TimestampMicrosecondArray, TimestampNanosecondArray,
};
use arrow_schema::{DataType, Field, Schema, TimeUnit};
use tempfile::TempDir;

use yggdryl::expr::{ARROW_STATS_PRUNED_FILES_META_KEY, ARROW_STATS_ROW_COUNT_META_KEY, Expression};
use yggdryl::memory::DramConfig;
use yggdryl::table::{
    BaseTable, Table, TableFormat, TableReadOptions, TableWriteOptions, WriteMode,
};
use yggdryl::uri::{Lrl, URI};

fn make_base_batch(offset_id: i64, count: usize) -> RecordBatch {
    let mut f_id = Field::new("id", DataType::Int64, false);
    f_id.set_metadata(HashMap::from([(
        "yggdryl.col.role".to_string(),
        "primary_key".to_string(),
    )]));
    let fields = vec![
        f_id,
        Field::new("name", DataType::Utf8, false),
        Field::new("score", DataType::Float64, false),
        Field::new("active", DataType::Boolean, false),
        Field::new(
            "created_at_ns",
            DataType::Timestamp(TimeUnit::Nanosecond, Some("UTC".into())),
            false,
        ),
    ];
    let schema = Arc::new(Schema::new_with_metadata(
        fields,
        HashMap::from([("yggdryl.table.owner".to_string(), "core_suite".to_string())]),
    ));

    let base_ns: i64 = 1_767_225_600_000_000_000;
    let ids: Vec<i64> = (0..count).map(|i| offset_id + i as i64).collect();
    let names: Vec<String> = ids.iter().map(|id| format!("item_{id}")).collect();
    let scores: Vec<f64> = ids.iter().map(|id| (*id as f64) * 1.5).collect();
    let actives: Vec<bool> = ids.iter().map(|id| id % 2 == 0).collect();
    let ts: Vec<i64> = ids
        .iter()
        .map(|id| base_ns + (*id) * 1_000_000_000)
        .collect();

    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from(ids)),
            Arc::new(StringArray::from(names)),
            Arc::new(Float64Array::from(scores)),
            Arc::new(BooleanArray::from(actives)),
            Arc::new(TimestampNanosecondArray::from(ts).with_timezone("UTC")),
        ],
    )
    .expect("make_base_batch")
}

#[tokio::test]
async fn all_nine_table_formats_roundtrip_sql_update_delete_in_file_and_folder_modes() {
    let tmp = TempDir::new().expect("tempdir");
    let b1 = make_base_batch(1, 5);
    let b2 = make_base_batch(6, 5);

    // 1. Test ALL 7 URI-file formats in BOTH Single-File AND Multi-Part Folder modes!
    let uri_formats = [
        TableFormat::ArrowIpc,
        TableFormat::Parquet,
        TableFormat::Json,
        TableFormat::JsonLines,
        TableFormat::Csv,
        TableFormat::Tsv,
        TableFormat::Avro,
    ];

    for fmt in uri_formats {
        for is_folder in [false, true] {
            let target_path = if is_folder {
                // Deeply nested non-existent directory to verify optimistic auto-create!
                tmp.path()
                    .join("auto_parents")
                    .join(format!("{}_folder_tbl", fmt.as_str()))
            } else {
                tmp.path()
                    .join("auto_parents")
                    .join(format!("{}_single.{}", fmt.as_str(), fmt.file_extension()))
            };
            let uri = URI::from(Lrl::from_path(&target_path));
            let tbl = if is_folder {
                Table::open_folder(uri, fmt).expect("open folder")
            } else {
                Table::open_file(uri, fmt).expect("open file")
            };

            let mut wopts = TableWriteOptions::append();
            wopts.target_chunk_rows = 3; // Force multiple part files in folder mode!

            let rep1 = tbl
                .write_batches(vec![b1.clone()], &wopts)
                .await
                .unwrap_or_else(|e| panic!("{fmt} (folder={is_folder}) write 1 failed: {e}"));
            assert!(rep1.created_table);
            assert_eq!(rep1.rows_written, 5);

            let rep2 = tbl
                .write_batches(vec![b2.clone()], &wopts)
                .await
                .unwrap_or_else(|e| panic!("{fmt} (folder={is_folder}) write 2 failed: {e}"));
            assert_eq!(rep2.rows_written, 5);

            // Verify Arrow Schema & Field metadata preservation!
            let sch = tbl.schema().await.expect("schema");
            assert_eq!(
                sch.metadata().get("yggdryl.table.owner").map(String::as_str),
                Some("core_suite"),
                "schema metadata preserved for {fmt} (folder={is_folder})"
            );
            assert_eq!(
                sch.field_with_name("id")
                    .unwrap()
                    .metadata()
                    .get("yggdryl.col.role")
                    .map(String::as_str),
                Some("primary_key"),
                "field metadata preserved for {fmt} (folder={is_folder})"
            );

            // Execute SQL query (`SELECT`, `WHERE`, `ORDER BY`, `LIMIT`) transparently!
            let q_batches = tbl
                .query_sql_batches(
                    "SELECT id, name, score FROM tbl WHERE active AND id >= 4 ORDER BY id DESC LIMIT 3",
                )
                .await
                .expect("query_sql_batches");
            let matched_ids: Vec<i64> = q_batches
                .iter()
                .flat_map(|b| {
                    let a = b.column(0).as_any().downcast_ref::<Int64Array>().unwrap();
                    (0..a.len()).map(|i| a.value(i)).collect::<Vec<_>>()
                })
                .collect();
            // Even IDs >= 4 in 1..=10 are [10, 8, 6, 4] -> top 3 DESC = [10, 8, 6]!
            assert_eq!(
                matched_ids,
                vec![10, 8, 6],
                "SQL result mismatch on {fmt} (folder={is_folder})"
            );

            // Vectorized `UPDATE ... WHERE`
            let pred_upd = Expression::parse_filter("id = 10").unwrap();
            let assign_expr = Expression::parse("score + 100.0").unwrap();
            let updated_n = tbl
                .update_where(&pred_upd, &[("score".to_string(), assign_expr)])
                .await
                .expect("update_where");
            assert_eq!(updated_n, 1);

            // Vectorized `DELETE ... WHERE`
            let pred_del = Expression::parse_filter("id <= 3").unwrap();
            let deleted_n = tbl.delete_where(&pred_del).await.expect("delete_where");
            assert_eq!(deleted_n, 3);

            let after_stats = tbl.stats().await.expect("stats");
            assert_eq!(after_stats.row_count, Some(7));

            if is_folder {
                let files_after = tbl.compact(16).await.expect("compact");
                assert_eq!(files_after, 1);
            }
        }
    }

    // 2. Test Format #8 (`Table::Iceberg`) & Format #9 (`Table::Dram`) through the exact same `BaseTable` trait!
    let ice_uri = URI::from(Lrl::from_path(&tmp.path().join("iceberg_v3_table")));
    let ice_tbl = Table::open_with_format(ice_uri, TableFormat::Iceberg).unwrap();
    let dram_tbl = Table::dram(
        "unified_dram",
        DramConfig {
            dram_dir: tmp.path().join("dram_spill"),
            ..Default::default()
        },
    )
    .unwrap();

    for (label, tbl) in [("iceberg", ice_tbl), ("dram", dram_tbl)] {
        let rep = tbl
            .write_batches(vec![b1.clone(), b2.clone()], &TableWriteOptions::append())
            .await
            .expect(label);
        assert_eq!(rep.rows_written, 10);

        let agg = tbl
            .query_sql_batches("SELECT COUNT(*) AS cnt, MAX(id) AS max_id FROM t WHERE active")
            .await
            .expect("agg");
        assert_eq!(
            agg[0]
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap()
                .value(0),
            5
        );
        assert_eq!(
            agg[0]
                .column(1)
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap()
                .value(0),
            10
        );

        let del = tbl
            .delete_where(&Expression::parse_filter("id > 8").unwrap())
            .await
            .expect("delete");
        assert_eq!(del, 2);
        assert_eq!(tbl.stats().await.unwrap().row_count, Some(8));
    }
}

#[tokio::test]
async fn auto_cast_auto_add_columns_and_error_modes_work_across_backends() {
    let tmp = TempDir::new().expect("tempdir");

    // Verify `auto_create = false` returns an error on missing table instead of creating
    let strict_uri = URI::from(Lrl::from_path(&tmp.path().join("missing_strict.parquet")));
    let strict_tbl = Table::open_file(strict_uri, TableFormat::Parquet).unwrap();
    let err = strict_tbl
        .write_batches(vec![make_base_batch(1, 2)], &TableWriteOptions::strict())
        .await
        .expect_err("auto_create=false must error on missing table");
    assert!(err.to_string().to_ascii_lowercase().contains("not"));

    // Verify `WriteMode::ErrorIfExists` rejects duplicate writes and `WriteMode::Overwrite` atomically replaces
    strict_tbl
        .write_batches(vec![make_base_batch(1, 4)], &TableWriteOptions::append())
        .await
        .unwrap();
    let mut err_if_exists_opts = TableWriteOptions::append();
    err_if_exists_opts.mode = WriteMode::ErrorIfExists;
    assert!(
        strict_tbl
            .write_batches(vec![make_base_batch(5, 2)], &err_if_exists_opts)
            .await
            .is_err()
    );
    let mut overwrite_opts = TableWriteOptions::append();
    overwrite_opts.mode = WriteMode::Overwrite;
    strict_tbl
        .write_batches(vec![make_base_batch(10, 2)], &overwrite_opts)
        .await
        .unwrap();
    assert_eq!(strict_tbl.stats().await.unwrap().row_count, Some(2));

    // Test Auto-Cast + Auto-Add-Columns across Parquet Folder, JSONL File, DRAM, and Iceberg!
    let targets = vec![
        Table::open_folder(
            URI::from(Lrl::from_path(&tmp.path().join("evolve_parquet_dir"))),
            TableFormat::Parquet,
        )
        .unwrap(),
        Table::open_file(
            URI::from(Lrl::from_path(&tmp.path().join("evolve_single.jsonl"))),
            TableFormat::JsonLines,
        )
        .unwrap(),
        Table::dram(
            "evolve_dram",
            DramConfig {
                dram_dir: tmp.path().join("evolve_dram_dir"),
                ..Default::default()
            },
        )
        .unwrap(),
        Table::open_with_format(
            URI::from(Lrl::from_path(&tmp.path().join("evolve_iceberg"))),
            TableFormat::Iceberg,
        )
        .unwrap(),
    ];

    // Batch 2 has mismatched types (`id: Int32`, `score: Utf8`, `active: Utf8`, `created_at_ns: Microsecond`)
    // PLUS a brand-new column `tag: Utf8` not present in Batch 1!
    let mismatched_schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("name", DataType::Utf8, false),
        Field::new("score", DataType::Utf8, false),
        Field::new("active", DataType::Utf8, false),
        Field::new(
            "created_at_ns",
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
        ),
        Field::new("tag", DataType::Utf8, true),
    ]));
    let evolved_batch = RecordBatch::try_new(
        mismatched_schema,
        vec![
            Arc::new(Int32Array::from(vec![100, 101])),
            Arc::new(StringArray::from(vec!["evolved_a", "evolved_b"])),
            Arc::new(StringArray::from(vec!["42.5", "99.25"])),
            Arc::new(StringArray::from(vec!["true", "no"])),
            Arc::new(
                TimestampMicrosecondArray::from(vec![1_767_225_700_000_000, 1_767_225_800_000])
                    .with_timezone("UTC"),
            ),
            Arc::new(StringArray::from(vec![Some("v2"), Some("v2")])),
        ],
    )
    .unwrap();

    for tbl in targets {
        let fmt = tbl.format();
        tbl.write_batches(vec![make_base_batch(1, 3)], &TableWriteOptions::append())
            .await
            .unwrap();

        let rep = tbl
            .write_batches(vec![evolved_batch.clone()], &TableWriteOptions::append())
            .await
            .unwrap_or_else(|e| panic!("auto-cast + auto-add failed on {fmt}: {e}"));
        assert_eq!(rep.added_columns, vec!["tag".to_string()]);
        assert!(!rep.casted_columns.is_empty());

        // Evolved schema now has 6 columns, and timestamps remain 64-bit Nanosecond!
        let sch = tbl.schema().await.unwrap();
        assert_eq!(sch.fields().len(), 6);
        assert!(matches!(
            sch.field_with_name("created_at_ns").unwrap().data_type(),
            DataType::Timestamp(TimeUnit::Nanosecond, _)
        ));

        // Query across both historical rows (`tag IS NULL`) and newly evolved rows (`tag = 'v2'`)!
        let null_rows = tbl
            .query_sql_batches("SELECT COUNT(*) FROM t WHERE tag IS NULL")
            .await
            .unwrap();
        assert_eq!(
            null_rows[0]
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap()
                .value(0),
            3,
            "historical rows widened with NULL on {fmt}"
        );

        let v2_rows = tbl
            .query_sql_batches("SELECT id, score, active FROM t WHERE tag = 'v2' ORDER BY id ASC")
            .await
            .unwrap();
        assert_eq!(v2_rows[0].num_rows(), 2);
        let scores = v2_rows[0]
            .column(1)
            .as_any()
            .downcast_ref::<Float64Array>()
            .unwrap();
        assert!((scores.value(0) - 42.5).abs() < 1e-6);
        let actives = v2_rows[0]
            .column(2)
            .as_any()
            .downcast_ref::<BooleanArray>()
            .unwrap();
        assert!(actives.value(0));
        assert!(!actives.value(1));
    }
}

#[tokio::test]
async fn dram_table_auto_spills_to_mmap_disk_prunes_chunks_and_survives_high_concurrency() {
    let tmp = TempDir::new().expect("tempdir");

    // Configure an intentionally tiny 4 KiB RAM cap so DramPool actively spills chunks to `.dram` mmap disk files!
    let dram_cfg = DramConfig {
        dram_dir: tmp.path().join("dram_stress"),
        ram_cap_bytes: Some(4 * 1024),
        promote_after_hits: 2,
        ..Default::default()
    };
    let tbl = Arc::new(Table::dram("spill_challenge", dram_cfg).unwrap());

    // 1. Concurrent multi-writer + multi-reader stress test (12 writers x 40 rows = 480 rows across 24 chunks)
    let mut handles = Vec::new();
    for worker in 0..12i64 {
        let t_clone = Arc::clone(&tbl);
        handles.push(tokio::spawn(async move {
            let mut wopts = TableWriteOptions::append();
            wopts.target_chunk_rows = 20;
            let batch = make_base_batch(worker * 1_000, 40);
            t_clone.write_batches(vec![batch], &wopts).await.unwrap();
        }));
    }
    // Concurrent readers querying while writers are actively spilling to disk!
    for _ in 0..6 {
        let t_clone = Arc::clone(&tbl);
        handles.push(tokio::spawn(async move {
            let _ = t_clone
                .query_sql_batches("SELECT COUNT(*) FROM dram WHERE score >= 0.0")
                .await
                .unwrap();
        }));
    }

    for h in handles {
        h.await.expect("concurrent task panicked");
    }

    // Verify DramPool actually spilled chunks to `.dram` disk files and tracks exact row totals!
    let st = tbl.stats().await.unwrap();
    assert_eq!(st.row_count, Some(480));
    let disk_entries = st
        .extra
        .get("disk_entries")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    assert!(
        disk_entries > 0,
        "expected DramTable to auto-spill chunks under 4 KiB RAM cap, stats={:?}",
        st.extra
    );

    // 2. Verify zero-I/O zone-map pruning across mixed RAM + mmap DiskDram chunks!
    let ropts = TableReadOptions {
        filter: Some(Expression::parse_filter("id >= 11000").unwrap()),
        ..Default::default()
    };
    let pruned_batches = tbl.read_batches(&ropts).await.unwrap();
    assert!(!pruned_batches.is_empty());
    let last_meta = pruned_batches.last().unwrap().schema();
    let pruned_files: usize = last_meta
        .metadata()
        .get(ARROW_STATS_PRUNED_FILES_META_KEY)
        .unwrap()
        .parse()
        .unwrap();
    assert!(
        pruned_files >= 20,
        "expected >= 20 of 24 DRAM chunks pruned via zone-maps, got {pruned_files}"
    );
    assert_eq!(
        last_meta
            .metadata()
            .get(ARROW_STATS_ROW_COUNT_META_KEY)
            .map(String::as_str),
        Some("40")
    );
}

#[tokio::test]
async fn generic_io_modes_overwrite_range_append_by_merge_by_and_by_selector_across_all_backends() {
    use yggdryl::expr::LiteralValue;
    use yggdryl::table::{ByKeepStrategy, BySelector};

    let tmp = TempDir::new().expect("tempdir");

    // Helper to build a tenant event batch: `(tenant_id, event_id, score, note, version)`
    let make_tenant_batch =
        |rows: &[(&str, i64, f64, &str, i64)]| -> RecordBatch {
            let sch = Arc::new(Schema::new(vec![
                Field::new("tenant_id", DataType::Utf8, false),
                Field::new("event_id", DataType::Int64, false),
                Field::new("score", DataType::Float64, false),
                Field::new("note", DataType::Utf8, false),
                Field::new("version", DataType::Int64, false),
            ]));
            RecordBatch::try_new(
                sch,
                vec![
                    Arc::new(StringArray::from(
                        rows.iter().map(|r| r.0).collect::<Vec<_>>(),
                    )),
                    Arc::new(Int64Array::from(
                        rows.iter().map(|r| r.1).collect::<Vec<_>>(),
                    )),
                    Arc::new(Float64Array::from(
                        rows.iter().map(|r| r.2).collect::<Vec<_>>(),
                    )),
                    Arc::new(StringArray::from(
                        rows.iter().map(|r| r.3).collect::<Vec<_>>(),
                    )),
                    Arc::new(Int64Array::from(
                        rows.iter().map(|r| r.4).collect::<Vec<_>>(),
                    )),
                ],
            )
            .unwrap()
        };

    // Partial-column batch omitting `note` (to test `MergeBy` preserving unmentioned columns!)
    let make_partial_upsert_batch = |rows: &[(&str, i64, f64, i64)]| -> RecordBatch {
        let sch = Arc::new(Schema::new(vec![
            Field::new("TenantId", DataType::Utf8, false), // 3-pass snake_case resolution!
            Field::new("EventId", DataType::Int64, false),
            Field::new("score", DataType::Float64, false),
            Field::new("version", DataType::Int64, false),
        ]));
        RecordBatch::try_new(
            sch,
            vec![
                Arc::new(StringArray::from(
                    rows.iter().map(|r| r.0).collect::<Vec<_>>(),
                )),
                Arc::new(Int64Array::from(
                    rows.iter().map(|r| r.1).collect::<Vec<_>>(),
                )),
                Arc::new(Float64Array::from(
                    rows.iter().map(|r| r.2).collect::<Vec<_>>(),
                )),
                Arc::new(Int64Array::from(
                    rows.iter().map(|r| r.3).collect::<Vec<_>>(),
                )),
            ],
        )
        .unwrap()
    };

    // Exercise all 4 storage engines: Single-File Parquet, Multi-Part Folder Parquet, DRAM, and Apache Iceberg v3!
    let backends: Vec<(&str, Table)> = vec![
        (
            "parquet_file",
            Table::open_file(
                URI::from(Lrl::from_path(&tmp.path().join("modes_single.parquet"))),
                TableFormat::Parquet,
            )
            .unwrap(),
        ),
        (
            "parquet_folder",
            Table::open_folder(
                URI::from(Lrl::from_path(&tmp.path().join("modes_folder"))),
                TableFormat::Parquet,
            )
            .unwrap(),
        ),
        (
            "dram",
            Table::dram(
                "modes_dram",
                DramConfig {
                    dram_dir: tmp.path().join("modes_dram_spill"),
                    ..Default::default()
                },
            )
            .unwrap(),
        ),
        (
            "iceberg_v3",
            Table::open_with_format(
                URI::from(Lrl::from_path(&tmp.path().join("modes_iceberg_v3"))),
                TableFormat::Iceberg,
            )
            .unwrap(),
        ),
    ];

    for (label, tbl) in backends {
        // 1. Seed initial 5 rows across two tenants (`acme` events 10, 20, 30; `globex` events 15, 25)
        let seed = make_tenant_batch(&[
            ("acme", 10, 1.0, "orig_a10", 1),
            ("acme", 20, 2.0, "orig_a20", 1),
            ("acme", 30, 3.0, "orig_a30", 1),
            ("globex", 15, 1.5, "orig_g15", 1),
            ("globex", 25, 2.5, "orig_g25", 1),
        ]);
        let mut init_opts = TableWriteOptions::overwrite();
        init_opts.target_chunk_rows = 2;
        let rep0 = tbl.write_batches(vec![seed], &init_opts).await.expect(label);
        assert_eq!(rep0.rows_written, 5, "{label} seed rows");

        // 2. `AppendBy` (`tenant_id, event_id` with camelCase 3-pass resolver + duplicate key inside incoming batch!):
        //    - `("acme", 20)` already exists -> MUST BE SKIPPED (preserving `orig_a20`!)
        //    - `("acme", 40)` appears twice in incoming -> deduplicated to 1 row (`version = 2` wins via default `ByKeepStrategy::Last`)
        //    - `("globex", 35)` is brand new -> APPENDED!
        let append_by_in = make_tenant_batch(&[
            ("acme", 20, 999.0, "should_skip", 9),
            ("acme", 40, 4.0, "new_a40_v1", 1),
            ("acme", 40, 4.5, "new_a40_v2", 2),
            ("globex", 35, 3.5, "new_g35", 1),
        ]);
        let rep_ab = tbl
            .append_by(vec![append_by_in], "TenantId, EventId")
            .await
            .expect(label);
        assert_eq!(rep_ab.rows_inserted, 2, "{label} AppendBy inserted");
        assert_eq!(rep_ab.rows_skipped, 2, "{label} AppendBy skipped (1 intra-dup + 1 existing)");
        assert_eq!(tbl.stats().await.unwrap().row_count, Some(7), "{label} count after AppendBy");

        // 3. `MergeBy` with `order_by("version")` + partial-column preservation (`note` omitted from incoming batch!):
        //    - `("acme", 20)` has two incoming candidates (`version=5` score `22.5`, `version=3` score `19.0`) -> `version=5` wins,
        //      AND its existing `note` (`"orig_a20"`) MUST BE PRESERVED!
        //    - `("globex", 50)` is unmatched -> inserted with default `note = ""`!
        let merge_in = make_partial_upsert_batch(&[
            ("acme", 20, 22.5, 5),
            ("acme", 20, 19.0, 3),
            ("globex", 50, 5.0, 1),
        ]);
        let merge_sel = BySelector::columns(["tenant_id", "event_id"])
            .with_order_by("version")
            .with_keep(ByKeepStrategy::Last);
        let rep_mb = tbl.merge_by(vec![merge_in], merge_sel).await.expect(label);
        assert_eq!(rep_mb.rows_updated, 1, "{label} MergeBy updated");
        assert_eq!(rep_mb.rows_inserted, 1, "{label} MergeBy inserted");
        assert_eq!(tbl.stats().await.unwrap().row_count, Some(8), "{label} count after MergeBy");

        let check_a20 = tbl
            .query_sql_batches(
                "SELECT score, note, version FROM tbl WHERE tenant_id = 'acme' AND event_id = 20",
            )
            .await
            .unwrap();
        assert_eq!(
            check_a20[0]
                .column(0)
                .as_any()
                .downcast_ref::<Float64Array>()
                .unwrap()
                .value(0),
            22.5,
            "{label} MergeBy winning score"
        );
        assert_eq!(
            check_a20[0]
                .column(1)
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap()
                .value(0),
            "orig_a20",
            "{label} MergeBy preserved unmentioned `note` column"
        );

        // 4. `OverwriteRange` with partitioned prefix + range column `["tenant_id", "event_id"]`:
        //    Incoming has `("acme", 20)` and `("acme", 30)` + new `("acme", 25)`:
        //    - Overwrites ONLY `acme` rows in `[20, 30]` (replacing old 20 & 30 with new 20, 25, 30),
        //    - Leaves `acme` 10 & 40 untouched, AND leaves `globex` 25 (even though 25 is inside `[20, 30]`!) completely untouched!
        let range_in = make_tenant_batch(&[
            ("acme", 20, 200.0, "range_a20", 10),
            ("acme", 25, 250.0, "range_a25", 10),
            ("acme", 30, 300.0, "range_a30", 10),
        ]);
        let rep_or = tbl
            .overwrite_range(vec![range_in], ["tenant_id", "event_id"])
            .await
            .expect(label);
        assert_eq!(rep_or.rows_deleted, 2, "{label} OverwriteRange replaced acme 20 & 30");
        assert_eq!(rep_or.rows_inserted, 3, "{label} OverwriteRange inserted acme 20, 25, 30");
        assert_eq!(tbl.stats().await.unwrap().row_count, Some(9), "{label} count after OverwriteRange");

        // Verify `globex` event 25 was NOT overwritten!
        let check_g25 = tbl
            .query_sql_batches(
                "SELECT note FROM tbl WHERE tenant_id = 'globex' AND event_id = 25",
            )
            .await
            .unwrap();
        assert_eq!(
            check_g25[0]
                .column(0)
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap()
                .value(0),
            "orig_g25",
            "{label} globex 25 untouched by acme range overwrite"
        );

        // 5. `TableReadOptions::by`:
        //    5a. Explicit range read via `BySelector::range("event_id", 20, 30)`
        let range_read_opts = TableReadOptions::default().with_by(BySelector::range(
            "event_id",
            LiteralValue::Int64(20),
            LiteralValue::Int64(30),
        ));
        let range_batches = tbl.read_batches(&range_read_opts).await.unwrap();
        let range_rows: usize = range_batches.iter().map(RecordBatch::num_rows).sum();
        // acme 20, 25, 30 + globex 25 = 4 rows!
        assert_eq!(range_rows, 4, "{label} BySelector::range read");

        //    5b. Deduplicated read via `TableReadOptions::default().with_by(...)`:
        //        Deduplicate by `tenant_id` keeping maximum `event_id` (`order_by = "event_id"`, `keep = Last`) -> 2 rows (`acme` 40, `globex` 50)!
        let dedup_read_opts = TableReadOptions::default()
            .with_projection(vec!["tenant_id".to_string(), "note".to_string()])
            .with_by(
                BySelector::column("tenant_id")
                    .with_order_by("event_id")
                    .with_keep(ByKeepStrategy::Last)
                    .with_deduplicate_on_read(true),
            );
        let dedup_batches = tbl.read_batches(&dedup_read_opts).await.unwrap();
        let dedup_rows: usize = dedup_batches.iter().map(RecordBatch::num_rows).sum();
        assert_eq!(dedup_rows, 2, "{label} BySelector deduplicated read");
        assert_eq!(dedup_batches[0].num_columns(), 2, "{label} projection restored after by-dedup");
    }
}

