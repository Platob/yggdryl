//! Dedicated Integration Test Suite for:
//! - Custom `yggdryl` DuckDB 2.0 Extension (`YggdrylDuckDb`, `yggdryl_scan` with projection pushdown,
//!   `yggdryl_iceberg`, `yggdryl_ls`, `yggdryl_glob`, vectorized `VArrowScalar` UDFs, zero-copy `ArrowBatchRegistration`,
//!   and transparent SQL URI table-literal rewriting across `.zip#entry`, `.gz`, `.avro`, `mem://`, and `iceberg://`)
//! - Native `arrow_ord` Multi-Column Vectorized Sort + Out-of-Core `ExternalArrowSorter` Spilling to `DramPool`
//! - Zero-Config Metadata-Aware Adaptive Auto-Cast (`cast_array_flexible_with_field`) & `Candle` GPU/CPU Cosine Similarity
//! - `GenericArrowReader`, `ArrowDisplay`, Inter-Agent `@A2A` `AdaptiveArrowIpc`, and `DataQueryTool`.

use std::collections::HashMap;
use std::sync::Arc;

use arrow_array::{
    Array, ArrayRef, BooleanArray, FixedSizeListArray, Float64Array, Int64Array, RecordBatch,
    StringArray, TimestampNanosecondArray,
};
use arrow_schema::{DataType, Field, Schema, TimeUnit};
use serde_json::json;
use tempfile::tempdir;

use yggdryl::agent::{A2AMessage, A2AOp, BaseTool, DataQueryTool};
use yggdryl::duckdb_ext::YggdrylDuckDb;
use yggdryl::expr::{SortOrder, cast_array_flexible_with_field, Expression};
use yggdryl::memory::{ARROW_VARIANT_EXT_NAME, VariantValue};
use yggdryl::table::{
    AdaptiveArrowIpc, AdaptiveComputeBudget, ArrowDisplay, ArrowIpcWireOptions, BaseTable,
    DisplayOptions, DisplayStyle, ExternalArrowSorter, GenericArrowReader, IpcWireCodec, Table,
    TableReadOptions, TableWriteOptions, compute_embedding_cosine_similarity_adaptive,
};
use yggdryl::uri::URI;

fn build_orders_batch() -> RecordBatch {
    let ts_ns = vec![
        1_735_689_600_000_000_111i64, // exact sub-microsecond nanosecond `.111`!
        1_735_689_660_000_000_222i64,
        1_735_689_720_000_000_333i64,
        1_735_689_780_000_000_444i64,
    ];
    let variants: Vec<Vec<u8>> = vec![
        VariantValue::from_json(&json!({"tier": "gold", "discount": 15})).encode_binary(),
        VariantValue::from_json(&json!({"tier": "silver", "discount": 5})).encode_binary(),
        VariantValue::from_json(&json!({"tier": "gold", "discount": 20})).encode_binary(),
        VariantValue::from_json(&json!({"tier": "bronze", "discount": 0})).encode_binary(),
    ];
    let mut var_field = Field::new("meta", DataType::Binary, false);
    var_field.set_metadata(HashMap::from([(
        "ARROW:extension:name".to_string(),
        ARROW_VARIANT_EXT_NAME.to_string(),
    )]));

    let schema = Arc::new(Schema::new(vec![
        Field::new("order_id", DataType::Int64, false),
        Field::new("customer_id", DataType::Int64, false),
        Field::new("region", DataType::Utf8, false),
        Field::new("amount", DataType::Float64, false),
        Field::new(
            "created_at_ns",
            DataType::Timestamp(TimeUnit::Nanosecond, Some("UTC".into())),
            false,
        ),
        var_field,
    ]));

    let mut vb = arrow_array::builder::BinaryBuilder::with_capacity(4, 128);
    for v in &variants {
        vb.append_value(v);
    }

    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from(vec![101, 102, 103, 104])),
            Arc::new(Int64Array::from(vec![1, 2, 1, 3])),
            Arc::new(StringArray::from(vec!["eu", "us", "eu", "ap"])),
            Arc::new(Float64Array::from(vec![250.0, 120.0, 450.0, 80.0])),
            Arc::new(TimestampNanosecondArray::from(ts_ns).with_timezone("UTC")),
            Arc::new(vb.finish()),
        ],
    )
    .unwrap()
}

fn build_customers_batch() -> RecordBatch {
    let schema = Arc::new(Schema::new(vec![
        Field::new("customer_id", DataType::Int64, false),
        Field::new("name", DataType::Utf8, false),
    ]));
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from(vec![1, 2, 3])),
            Arc::new(StringArray::from(vec!["Alice", "Bob", "Chihiro"])),
        ],
    )
    .unwrap()
}

#[tokio::test]
async fn test_yggdryl_duckdb_extension_cross_format_join_window_and_vscalars() {
    let dir = tempdir().unwrap();
    let zip_path = dir.path().join("lake.zip").to_string_lossy().replace('\\', "/");

    // 1. Write `orders` into `lake.zip#fact/orders.avro` (preserving binary VariantValue & 64-bit ns timestamps!)
    let orders_uri = URI::parse(&format!("{zip_path}#fact/orders.avro")).unwrap();
    let orders_tbl = Table::open(orders_uri.clone()).await.unwrap();
    orders_tbl
        .write_batches(vec![build_orders_batch()], &TableWriteOptions::default())
        .await
        .unwrap();

    // 2. Write `customers` into Gzip-compressed `customers.csv.gz`
    let cust_path = dir
        .path()
        .join("customers.csv.gz")
        .to_string_lossy()
        .replace('\\', "/");
    let cust_tbl = Table::open(cust_path.as_str()).await.unwrap();
    cust_tbl
        .write_batches(vec![build_customers_batch()], &TableWriteOptions::default())
        .await
        .unwrap();

    // 3. Query BOTH via `YggdrylDuckDb` using natural URI literals, CTE, JOIN, WINDOW `OVER (...)`,
    //    AND vectorized Arrow UDF `yggdryl_variant_get`!
    let db = YggdrylDuckDb::open_auto().unwrap();
    let sql = format!(
        "WITH enriched AS (
            SELECT
                o.order_id,
                c.name AS customer_name,
                o.region,
                o.amount,
                o.created_at_ns,
                yggdryl_variant_get(o.meta, 'tier') AS tier,
                ROW_NUMBER() OVER (PARTITION BY o.region ORDER BY o.amount DESC) AS rnk
            FROM '{zip_path}#fact/orders.avro' o
            JOIN '{cust_path}' c ON o.customer_id = c.customer_id
        )
        SELECT order_id, customer_name, region, amount, created_at_ns, tier, rnk
        FROM enriched
        ORDER BY order_id ASC"
    );

    let res = db.query_batches(&sql).unwrap();
    assert!(!res.is_empty());
    let total_rows: usize = res.iter().map(|b| b.num_rows()).sum();
    assert_eq!(total_rows, 4);

    let b0 = &res[0];
    let names = b0
        .column_by_name("customer_name")
        .unwrap()
        .as_any()
        .downcast_ref::<StringArray>()
        .unwrap();
    assert_eq!(names.value(0), "Alice");
    assert_eq!(names.value(1), "Bob");

    let tiers = b0
        .column_by_name("tier")
        .unwrap()
        .as_any()
        .downcast_ref::<StringArray>()
        .unwrap();
    assert_eq!(tiers.value(0), "gold");
    assert_eq!(tiers.value(1), "silver");

    // Verify exact 64-bit nanosecond `.111` sub-microsecond precision survived Avro -> DuckDB -> Arrow!
    let ts_col = b0
        .column_by_name("created_at_ns")
        .unwrap()
        .as_any()
        .downcast_ref::<TimestampNanosecondArray>()
        .unwrap();
    assert_eq!(ts_col.value(0), 1_735_689_600_000_000_111i64);

    // 4. Test `COUNT(*)` 0-column pushdown, out-of-order column projection, `yggdryl_ls`, `yggdryl_glob`, and URI UDFs!
    let cnt_batches = db
        .query_batches(&format!("SELECT COUNT(*) AS n FROM '{zip_path}#fact/orders.avro'"))
        .unwrap();
    let cnt = cnt_batches[0]
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .unwrap()
        .value(0);
    assert_eq!(cnt, 4);

    let udf_batches = db
        .query_batches(&format!(
            "SELECT
                yggdryl_uri_scheme('s3://bucket/a.parquet') AS sch,
                yggdryl_uri_ext('{zip_path}#fact/orders.csv.gz') AS ext,
                yggdryl_now_ns() AS now_ts
             FROM yggdryl_glob('{zip_path}#', '**/*.avro')"
        ))
        .unwrap();
    assert_eq!(udf_batches[0].num_rows(), 1);
    let sch_col = udf_batches[0]
        .column_by_name("sch")
        .unwrap()
        .as_any()
        .downcast_ref::<StringArray>()
        .unwrap();
    let ext_col = udf_batches[0]
        .column_by_name("ext")
        .unwrap()
        .as_any()
        .downcast_ref::<StringArray>()
        .unwrap();
    assert_eq!(sch_col.value(0), "s3");
    assert_eq!(ext_col.value(0), "csv");

    // 5. Test `BaseTable::query_sql_batches` transparently accelerating DuckDB WINDOW SQL on `Table`!
    let win_on_table = orders_tbl
        .query_sql_batches(
            "SELECT order_id, SUM(amount) OVER (PARTITION BY region) AS reg_total FROM tbl ORDER BY order_id",
        )
        .await
        .unwrap();
    let reg_totals = win_on_table[0]
        .column_by_name("reg_total")
        .unwrap()
        .as_any()
        .downcast_ref::<Float64Array>()
        .unwrap();
    assert_eq!(reg_totals.value(0), 700.0); // eu: 250 + 450
}

#[tokio::test]
async fn test_external_arrow_sorter_spills_to_dram_and_merges_exact_order() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("group_key", DataType::Utf8, false),
        Field::new("score", DataType::Int64, false),
    ]));

    // Build 12 batches of 500 rows each (6,000 rows total) and force a tiny 8 KiB RAM budget
    // so `ExternalArrowSorter` MUST spill multiple LZ4-compressed sorted runs into `DramPool`!
    let mut batches = Vec::new();
    for b_idx in 0..12 {
        let keys: Vec<&str> = (0..500)
            .map(|i| if (i + b_idx) % 2 == 0 { "alpha" } else { "beta" })
            .collect();
        let scores: Vec<i64> = (0..500)
            .map(|i| ((b_idx * 500 + i) as i64 * 7919) % 100_000)
            .collect();
        batches.push(
            RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(StringArray::from(keys)),
                    Arc::new(Int64Array::from(scores)),
                ],
            )
            .unwrap(),
        );
    }

    let stream = Box::pin(futures_util::stream::iter(batches.into_iter().map(Ok)));
    let sorter = ExternalArrowSorter::with_memory_budget(8 * 1024, None, 1024);
    let orders = vec![
        SortOrder {
            expr: Expression::col("group_key"),
            ascending: true,
            nulls_first: false,
        },
        SortOrder {
            expr: Expression::col("score"),
            ascending: false,
            nulls_first: false,
        },
    ];

    let sorted_batches = sorter
        .sort_stream_to_batches(stream, &orders, Some(1500))
        .await
        .unwrap();
    let total_emitted: usize = sorted_batches.iter().map(|b| b.num_rows()).sum();
    assert_eq!(total_emitted, 1500);

    // Verify monotonic `(group_key ASC, score DESC)` across all merged batches!
    let mut prev: Option<(String, i64)> = None;
    for b in &sorted_batches {
        let gk = b
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        let sc = b.column(1).as_any().downcast_ref::<Int64Array>().unwrap();
        for r in 0..b.num_rows() {
            let cur = (gk.value(r).to_string(), sc.value(r));
            if let Some(ref p) = prev {
                assert!(
                    cur.0 > p.0 || (cur.0 == p.0 && cur.1 <= p.1),
                    "external merge order violation: prev={p:?}, cur={cur:?}"
                );
            }
            prev = Some(cur);
        }
    }
}

#[test]
fn test_zero_config_adaptive_autocast_and_gpu_cpu_cosine_similarity() {
    // 1. Messy currency / accounting / percent strings -> Float64 with `unit = percent` metadata
    let messy_prices: ArrayRef = Arc::new(StringArray::from(vec![
        Some("$1,234.50"),
        Some("($42.25)"),
        Some("N/A"),
        Some("€ 9_000"),
    ]));
    let casted_prices =
        cast_array_flexible_with_field(&messy_prices, &DataType::Float64, None, None).unwrap();
    let fa = casted_prices
        .as_any()
        .downcast_ref::<Float64Array>()
        .unwrap();
    assert_eq!(fa.value(0), 1234.5);
    assert_eq!(fa.value(1), -42.25);
    assert!(fa.is_null(2));
    assert_eq!(fa.value(3), 9000.0);

    let mut pct_field = Field::new("rate", DataType::Float64, true);
    pct_field.set_metadata(HashMap::from([("unit".to_string(), "percent".to_string())]));
    let pct_strs: ArrayRef = Arc::new(StringArray::from(vec![Some("85%"), Some("12.5%")]));
    let pct_vals = cast_array_flexible_with_field(
        &pct_strs,
        &DataType::Float64,
        Some(&pct_field),
        None,
    )
    .unwrap();
    let pfa = pct_vals.as_any().downcast_ref::<Float64Array>().unwrap();
    assert!((pfa.value(0) - 0.85).abs() < 1e-9);
    assert!((pfa.value(1) - 0.125).abs() < 1e-9);

    // 2. Flexible booleans (`"enabled"`, `"off"`, `"yes"`, `"0"`)
    let bool_strs: ArrayRef = Arc::new(StringArray::from(vec!["enabled", "off", "YES", "0"]));
    let bools =
        cast_array_flexible_with_field(&bool_strs, &DataType::Boolean, None, None).unwrap();
    let ba = bools.as_any().downcast_ref::<BooleanArray>().unwrap();
    assert!(ba.value(0));
    assert!(!ba.value(1));
    assert!(ba.value(2));
    assert!(!ba.value(3));

    // 3. JSON array strings -> `FixedSizeList<Float32, 4>` + adaptive `Candle` GPU/CPU cosine similarity!
    let item_field = Arc::new(Field::new("item", DataType::Float32, true));
    let emb_dt = DataType::FixedSizeList(Arc::clone(&item_field), 4);
    let emb_strs: ArrayRef = Arc::new(StringArray::from(vec![
        "[1.0, 0.0, 0.0, 0.0]",
        "[0.0, 1.0, 0.0, 0.0]",
        "0.6, 0.8, 0.0, 0.0",
    ]));
    let emb_arr = cast_array_flexible_with_field(&emb_strs, &emb_dt, None, None).unwrap();
    let fsl = emb_arr
        .as_any()
        .downcast_ref::<FixedSizeListArray>()
        .unwrap();

    let budget = AdaptiveComputeBudget::probe_live();
    let sims =
        compute_embedding_cosine_similarity_adaptive(fsl, &[1.0, 0.0, 0.0, 0.0], &budget).unwrap();
    assert!((sims.value(0) - 1.0).abs() < 1e-5);
    assert!(sims.value(1).abs() < 1e-5);
    assert!((sims.value(2) - 0.6).abs() < 1e-5);
}

#[tokio::test]
async fn test_generic_arrow_reader_display_a2a_ipc_and_agent_tool() {
    let batch = build_orders_batch();

    // 1. `ArrowDisplay` across Box, Markdown, Compact, Summary, JsonLines, Csv, Tsv
    for style in [
        DisplayStyle::Box,
        DisplayStyle::Markdown,
        DisplayStyle::Compact,
        DisplayStyle::Summary,
        DisplayStyle::JsonLines,
        DisplayStyle::Csv,
        DisplayStyle::Tsv,
    ] {
        let rendered = ArrowDisplay::render_batch(&batch, &DisplayOptions::default().with_style(style));
        assert!(!rendered.is_empty());
        if style == DisplayStyle::Box {
            assert!(rendered.contains("╭"));
            assert!(rendered.contains("ts_ns"));
            assert!(rendered.contains("variant"));
        }
    }

    // 2. `GenericArrowReader` sniffing raw Arrow IPC Stream bytes (compressed with ZSTD) with zero config!
    let zstd_ipc = AdaptiveArrowIpc::encode_ipc_stream_bytes(
        std::slice::from_ref(&batch),
        IpcWireCodec::Zstd,
    )
    .unwrap();
    let sniffed_batches =
        GenericArrowReader::read_bytes_batches(&zstd_ipc, None, &TableReadOptions::default())
            .unwrap();
    assert_eq!(sniffed_batches[0].num_rows(), 4);

    // 3. `@A2A` inter-agent tabular transport (both inline compressed & `DramPool` `URI` handle!)
    let msg_inline = A2AMessage::data_arrow_batches(
        "d1",
        "analyst",
        "planner",
        "analytics",
        std::slice::from_ref(&batch),
        &ArrowIpcWireOptions::inline_only(),
    )
    .await
    .unwrap();
    assert_eq!(msg_inline.op, A2AOp::Data);
    let wire_line = msg_inline.encode();
    let decoded_msg = A2AMessage::decode(&wire_line).unwrap();
    assert!(decoded_msg.has_arrow_batches());
    let (restored_batches, _, preview) = decoded_msg.decode_arrow_batches().await.unwrap();
    assert_eq!(restored_batches[0].num_rows(), 4);
    assert!(preview.contains("order_id"));

    // Force `DramUri` zero-copy handle by lowering `dram_offload_threshold_bytes` to `64` bytes
    let dram_opts = ArrowIpcWireOptions {
        dram_offload_threshold_bytes: 64,
        ..Default::default()
    };
    let msg_dram = A2AMessage::data_arrow_batches(
        "d2",
        "worker.sql",
        "root",
        "analytics",
        std::slice::from_ref(&batch),
        &dram_opts,
    )
    .await
    .unwrap();
    let (dram_batches, chosen_codec, _) =
        A2AMessage::decode(&msg_dram.encode())
            .unwrap()
            .decode_arrow_batches()
            .await
            .unwrap();
    assert_eq!(chosen_codec, IpcWireCodec::DramUri);
    assert_eq!(dram_batches[0].num_rows(), 4);

    // 4. `DataQueryTool` executing DuckDB SQL directly for an LLM Agent!
    let tool = DataQueryTool;
    let out = tool
        .execute(json!({
            "sql": "SELECT x, x * x AS sq FROM range(1, 5) t(x)",
            "max_rows": 10
        }))
        .await
        .unwrap();
    assert!(out.success, "tool error: {}", out.output);
    assert!(out.output.contains("sq"));
    assert!(out.output.contains("16"));
}

#[tokio::test]
async fn test_duckdb_high_volume_streaming_spilling_joins_sorts_uuid_and_missing_source() {
    use futures_util::StreamExt;
    use yggdryl::duckdb_ext::DuckDbEngineConfig;
    use yggdryl::uuid_ext::{arrow_uuid_field, uuid_v7_now, uuids_to_arrow_array};

    let dir = tempdir().unwrap();

    // 1. Write a multi-part folder table with `arrow.uuid` (`FixedSizeBinary(16)`) + 25,000 rows via bounded streaming!
    let folder_path = dir
        .path()
        .join("high_vol_events")
        .to_string_lossy()
        .replace('\\', "/");
    let folder_tbl = Table::open_folder(
        URI::parse(&format!("{folder_path}/")).unwrap(),
        yggdryl::table::TableFormat::Parquet,
    )
    .unwrap();

    let event_schema = Arc::new(Schema::new(vec![
        arrow_uuid_field("event_uuid", false),
        Field::new("user_id", DataType::Int64, false),
        Field::new("score", DataType::Int64, false),
        Field::new("payload", DataType::Utf8, false),
    ]));

    let total_rows = 25_000usize;
    let batch_rows = 2_500usize;
    let mut input_batches = Vec::new();
    for b in 0..(total_rows / batch_rows) {
        let uuids: Vec<Option<uuid::Uuid>> = (0..batch_rows).map(|_| Some(uuid_v7_now())).collect();
        let uids: Vec<i64> = (0..batch_rows)
            .map(|i| ((b * batch_rows + i) % 500) as i64)
            .collect();
        let scores: Vec<i64> = (0..batch_rows)
            .map(|i| (((b * batch_rows + i) * 37) % 10_000) as i64)
            .collect();
        let payloads: Vec<String> = (0..batch_rows)
            .map(|i| format!("payload_row_{}_{:06}", b, i))
            .collect();
        input_batches.push(
            RecordBatch::try_new(
                Arc::clone(&event_schema),
                vec![
                    Arc::new(uuids_to_arrow_array(&uuids)),
                    Arc::new(Int64Array::from(uids)),
                    Arc::new(Int64Array::from(scores)),
                    Arc::new(StringArray::from(payloads)),
                ],
            )
            .unwrap(),
        );
    }

    let write_opts = TableWriteOptions {
        target_chunk_rows: 5_000,
        ..Default::default()
    };
    let write_rep = folder_tbl
        .write_arrow_stream(
            Box::pin(futures_util::stream::iter(input_batches.into_iter().map(Ok))),
            &write_opts,
        )
        .await
        .unwrap();
    assert_eq!(write_rep.rows_written, total_rows as u64);
    assert_eq!(write_rep.files_written, 5);

    // 2. Configure `YggdrylDuckDb` with a tight 24 MiB RAM limit + explicit `temp_dir` for out-of-core spilling,
    //    execute a high-volume self-aggregate JOIN + ORDER BY + `yggdryl_media_type` + `yggdryl_uuid_v7`,
    //    and stream results directly into a compressed Parquet table via `stream_sql_to_table`!
    let spill_dir = dir.path().join("duckdb_spill_tmp");
    let db = YggdrylDuckDb::open_with_config(DuckDbEngineConfig {
        threads: 4,
        memory_limit_bytes: 24 * 1024 * 1024,
        temp_dir: spill_dir,
        max_temp_directory_size_bytes: 2 * 1024 * 1024 * 1024,
        preserve_insertion_order: false,
        collect_arrow_stats: true,
    })
    .unwrap();

    let out_pq_path = dir
        .path()
        .join("joined_ranked.parquet")
        .to_string_lossy()
        .replace('\\', "/");
    let out_tbl = Table::open(out_pq_path.as_str()).await.unwrap();

    let heavy_sql = format!(
        "WITH user_agg AS (
            SELECT user_id, COUNT(*) AS cnt, SUM(score) AS total_score
            FROM '{folder_path}/'
            GROUP BY user_id
        )
        SELECT
            e.event_uuid,
            e.user_id,
            e.score,
            a.total_score,
            yggdryl_media_type('archive.zip#events.jsonl.gz') AS sample_mt,
            yggdryl_uuid_v7() AS synth_uuid
        FROM '{folder_path}/' e
        JOIN user_agg a ON e.user_id = a.user_id
        ORDER BY a.total_score DESC, e.score DESC"
    );

    let stream_rep = db
        .stream_sql_to_table(&heavy_sql, &out_tbl, &TableWriteOptions::default())
        .await
        .unwrap();
    assert_eq!(stream_rep.rows_written, total_rows as u64);

    // 3. Also test early-exit `query_stream` (`LIMIT 5` pulls 1 chunk and cancels remaining scan work!)
    let mut qstream = db
        .query_stream(&format!("SELECT event_uuid, user_id FROM '{out_pq_path}' LIMIT 5"))
        .unwrap();
    let mut pulled = 0usize;
    while let Some(b) = qstream.next().await {
        let rb = b.unwrap();
        pulled += rb.num_rows();
    }
    assert_eq!(pulled, 5);

    // 4. Scanning a NON-EXISTENT URI or missing `.zip#entry` in DuckDB yields 0 rows without throwing NotFound!
    let missing_uri = dir
        .path()
        .join("missing_holder")
        .join("ghost.parquet")
        .to_string_lossy()
        .replace('\\', "/");
    let ghost_cnt = db
        .query_batches(&format!("SELECT COUNT(*) AS c FROM '{missing_uri}'"))
        .unwrap();
    assert_eq!(
        ghost_cnt[0]
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap()
            .value(0),
        0
    );
}

