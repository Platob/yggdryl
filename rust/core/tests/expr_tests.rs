//! Isolated domain integration tests for `yggdryl::expr` (`BaseExpression`, `Expression`,
//! SQL & eval parser, constant-folding optimizer, three-valued `ChunkZoneStats` zone-map pruner,
//! Arrow `Schema`/`Field` metadata serialization, and streaming relational query execution).

use std::sync::Arc;

use arrow_array::{
    BinaryArray, BooleanArray, Float64Array, Int64Array, RecordBatch, StringArray,
    TimestampNanosecondArray, UInt8Array,
};
use arrow_schema::{DataType, Field, Schema, TimeUnit};
use futures_util::{StreamExt, stream};

use yggdryl::expr::{
    ARROW_EXPR_JSON_META_KEY, ARROW_EXPR_SQL_META_KEY, ARROW_FIELD_MAX_META_KEY,
    ARROW_FIELD_MIN_META_KEY, ARROW_FIELD_NON_NULL_COUNT_META_KEY, ARROW_FIELD_NULL_COUNT_META_KEY,
    ARROW_FIELD_SOURCE_EXPR_META_KEY, ARROW_STATS_BATCH_COUNT_META_KEY,
    ARROW_STATS_ROW_COUNT_META_KEY, BaseExpression, Expression, PruningVerdict,
};
use yggdryl::iceberg::compute_chunk_zone_stats;
use yggdryl::memory::{RecordBatchStream, VariantValue, variant_arrow_field};

fn sample_batch() -> (Arc<Schema>, RecordBatch) {
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Utf8, false),
        Field::new("category", DataType::UInt8, false),
        Field::new("score", DataType::Float64, false),
        Field::new("tokens", DataType::Int64, true),
        Field::new("active", DataType::Boolean, false),
        Field::new(
            "created_at_ns",
            DataType::Timestamp(TimeUnit::Nanosecond, Some("UTC".into())),
            false,
        ),
        variant_arrow_field("variant_meta", 7, true),
    ]));

    let v0 = VariantValue::object()
        .with("layer", "core")
        .with("priority", 10i64)
        .encode_binary();
    let v1 = VariantValue::object()
        .with("layer", "cli")
        .with("priority", 5i64)
        .encode_binary();
    let v2 = VariantValue::object()
        .with("layer", "core")
        .with("priority", 20i64)
        .encode_binary();
    let v3 = VariantValue::Null.encode_binary();

    let base_ns: i64 = 1_767_225_600_000_000_000; // 2026-01-01T00:00:00Z in 64-bit nanos
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(StringArray::from(vec!["r1", "r2", "r3", "r4"])),
            Arc::new(UInt8Array::from(vec![0, 1, 0, 2])), // 0=coding, 1=reasoning, 2=math
            Arc::new(Float64Array::from(vec![0.95, 0.70, 0.88, 0.40])),
            Arc::new(Int64Array::from(vec![Some(120), Some(80), Some(200), None])),
            Arc::new(BooleanArray::from(vec![true, true, false, true])),
            Arc::new(
                TimestampNanosecondArray::from(vec![
                    base_ns,
                    base_ns + 1_000_000_000,
                    base_ns + 2_000_000_000,
                    base_ns + 3_000_000_000,
                ])
                .with_timezone("UTC"),
            ),
            Arc::new(BinaryArray::from_vec(vec![&v0, &v1, &v2, &v3])),
        ],
    )
    .expect("sample batch");

    (schema, batch)
}

#[test]
fn sql_and_eval_parsing_simplification_and_arrow_metadata_roundtrip() {
    // 1. C-style eval expression + constant folding
    let eval_expr = Expression::parse(
        "(score >= 0.5 + 0.35 && category == 'coding') && !(FALSE || 10 < 5)",
    )
    .expect("parse eval");
    let simplified = eval_expr.simplify();
    let sql = simplified.to_sql();
    assert!(sql.contains("0.85"), "constant-folded SQL: {sql}");
    assert!(!sql.contains("FALSE"), "absorbed boolean tautology: {sql}");

    // 2. Full relational VIEW + SELECT + GROUP BY + HAVING + ORDER BY + LIMIT + OFFSET
    let view_expr = Expression::parse_sql(
        "CREATE MATERIALIZED VIEW top_cats AS \
         SELECT category, COUNT(*) AS cnt, ROUND(AVG(score), 3) AS avg_score \
         FROM memory@exp FOR VERSION AS OF 42 \
         WHERE active AND tokens IS NOT NULL \
         GROUP BY category \
         HAVING cnt >= 1 \
         ORDER BY avg_score DESC \
         LIMIT 5 OFFSET 0",
    )
    .expect("parse view sql");
    assert_eq!(view_expr.expr_kind(), "view");

    // 3. Centralized Arrow Schema & Field metadata round-trip
    let (schema, _) = sample_batch();
    let annotated = view_expr.attach_to_schema(&schema);
    assert!(annotated.metadata().contains_key(ARROW_EXPR_SQL_META_KEY));
    assert!(annotated.metadata().contains_key(ARROW_EXPR_JSON_META_KEY));

    let restored = Expression::from_arrow_schema(&annotated)
        .expect("restore from schema")
        .expect("present");
    assert_eq!(restored, view_expr);

    let field_annotated = simplified.attach_to_field(schema.field(2));
    assert_eq!(
        field_annotated
            .metadata()
            .get(ARROW_FIELD_SOURCE_EXPR_META_KEY)
            .map(String::as_str),
        Some(sql.as_str())
    );
}

#[test]
fn three_valued_zone_map_pruner_verdicts_are_sound() {
    let (schema, batch) = sample_batch();
    let stats = compute_chunk_zone_stats(&batch, "created_at_ns");

    // `score > 0.99` -> max is 0.95 -> `AlwaysFalse` (skip chunk with zero I/O!)
    let impossible = Expression::parse_filter("score > 0.99").unwrap();
    assert_eq!(
        impossible.prune_chunk(&stats, &schema),
        PruningVerdict::AlwaysFalse
    );

    // `category = 'system_ops'` (code 3) -> chunk only has codes {0, 1, 2} -> `AlwaysFalse`!
    let missing_cat = Expression::parse_filter("category = 'system_ops'").unwrap();
    assert_eq!(
        missing_cat.prune_chunk(&stats, &schema),
        PruningVerdict::AlwaysFalse
    );

    // `score >= 0.40 AND id IS NOT NULL` -> min score is 0.40 and `id` has 0 nulls -> `AlwaysTrue`!
    let tautology = Expression::parse_filter("score >= 0.40 AND id IS NOT NULL").unwrap();
    assert_eq!(
        tautology.prune_chunk(&stats, &schema),
        PruningVerdict::AlwaysTrue
    );

    // `id LIKE 'zz%'` -> max id is `'r4'` < `'zz'` -> `AlwaysFalse` via string prefix zone-map!
    let prefix_miss = Expression::parse_filter("id LIKE 'zz%'").unwrap();
    assert_eq!(
        prefix_miss.prune_chunk(&stats, &schema),
        PruningVerdict::AlwaysFalse
    );

    // `score >= 0.85` -> overlaps [0.40, 0.95] -> `Maybe`
    let partial = Expression::parse_filter("score >= 0.85").unwrap();
    assert_eq!(partial.prune_chunk(&stats, &schema), PruningVerdict::Maybe);
}

#[tokio::test]
async fn streaming_select_group_by_top_k_variant_paths_and_arrow_stats_metadata() {
    let (schema, batch) = sample_batch();

    // 1. Variant dot-path filtering + scalar functions + Top-K ORDER BY ... LIMIT
    let q1 = Expression::parse_sql(
        "SELECT UPPER(id) AS uid, variant_meta.layer AS layer, variant_meta.priority AS prio, score \
         FROM sample \
         WHERE variant_meta.layer = 'core' AND score >= 0.85 \
         ORDER BY prio DESC \
         LIMIT 2",
    )
    .unwrap();

    let input1: RecordBatchStream = Box::pin(stream::iter(vec![Ok(batch.clone())]));
    let mut out1_stream = q1.execute_stream(input1, Arc::clone(&schema)).unwrap();
    let res1 = out1_stream.next().await.unwrap().unwrap();
    assert!(out1_stream.next().await.is_none());
    assert_eq!(res1.num_rows(), 2);

    let uids = res1
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .unwrap();
    assert_eq!(uids.value(0), "R3"); // prio 20
    assert_eq!(uids.value(1), "R1"); // prio 10

    // Verify Arrow Schema & Field stats metadata were populated during streaming!
    let out_smeta = res1.schema();
    assert_eq!(
        out_smeta
            .metadata()
            .get(ARROW_STATS_ROW_COUNT_META_KEY)
            .map(String::as_str),
        Some("2")
    );
    assert_eq!(
        out_smeta
            .metadata()
            .get(ARROW_STATS_BATCH_COUNT_META_KEY)
            .map(String::as_str),
        Some("1")
    );
    let score_fmeta = out_smeta.field(3).metadata();
    assert_eq!(
        score_fmeta.get(ARROW_FIELD_NULL_COUNT_META_KEY).map(String::as_str),
        Some("0")
    );
    assert_eq!(
        score_fmeta
            .get(ARROW_FIELD_NON_NULL_COUNT_META_KEY)
            .map(String::as_str),
        Some("2")
    );
    assert!(score_fmeta.contains_key(ARROW_FIELD_MIN_META_KEY));
    assert!(score_fmeta.contains_key(ARROW_FIELD_MAX_META_KEY));

    // 2. Streaming Hash Aggregation (`GROUP BY` + `COUNT` + `SUM` + `ROUND(AVG(...), 3)` + `HAVING` + `ORDER BY`)
    let q2 = Expression::parse_sql(
        "SELECT CATEGORY_NAME(category) AS cat_name, COUNT(*) AS n, SUM(tokens) AS tok_sum, ROUND(AVG(score), 3) AS avg_s \
         FROM sample \
         GROUP BY CATEGORY_NAME(category) \
         HAVING n >= 1 \
         ORDER BY n DESC, cat_name ASC",
    )
    .unwrap();
    let input2: RecordBatchStream = Box::pin(stream::iter(vec![Ok(batch)]));
    let batches2: Vec<RecordBatch> = q2
        .execute_stream(input2, schema)
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
        .await;
    assert_eq!(batches2.len(), 1);
    let agg = &batches2[0];
    assert_eq!(agg.num_rows(), 3); // coding (2), math (1), reasoning (1)

    let cats = agg.column(0).as_any().downcast_ref::<StringArray>().unwrap();
    let counts = agg.column(1).as_any().downcast_ref::<Int64Array>().unwrap();
    let sums = agg.column(2).as_any().downcast_ref::<Int64Array>().unwrap();
    assert_eq!(cats.value(0), "coding");
    assert_eq!(counts.value(0), 2);
    assert_eq!(sums.value(0), 320); // 120 + 200
}

#[tokio::test]
async fn xxhash_and_uuid_event_scalar_functions_match_across_expression_and_duckdb() {
    use arrow_array::{Array, UInt64Array};
    use yggdryl::duckdb_ext::YggdrylDuckDb;

    let (schema, batch) = sample_batch();
    let sql = "SELECT \
                 id, \
                 xxh3_64(id) AS h64, \
                 xxh3_64(id, tokens) AS h_comp, \
                 xxh3_128(id) AS h128, \
                 xxh64(id, 42) AS h_classic, \
                 uuid_v7() AS uv7, \
                 uuid_event(created_at_ns, id) AS uev, \
                 uuid_ts_ns(uuid_event(created_at_ns, id)) AS uev_ts \
               FROM sample";

    let expr = Expression::parse_sql(sql).expect("parse xxhash/uuid SQL");
    let in_stream: RecordBatchStream = Box::pin(stream::iter(vec![Ok(batch.clone())]));
    let out_batches: Vec<RecordBatch> = expr
        .execute_stream(in_stream, schema)
        .expect("execute_stream")
        .map(|r| r.unwrap())
        .collect()
        .await;
    assert_eq!(out_batches.len(), 1);
    let rb = &out_batches[0];
    assert_eq!(rb.num_rows(), 4);

    let h64 = rb.column(1).as_any().downcast_ref::<UInt64Array>().unwrap();
    let h_comp = rb.column(2).as_any().downcast_ref::<UInt64Array>().unwrap();
    let h128 = rb.column(3).as_any().downcast_ref::<StringArray>().unwrap();
    let h_classic = rb.column(4).as_any().downcast_ref::<UInt64Array>().unwrap();
    let uv7 = rb.column(5).as_any().downcast_ref::<StringArray>().unwrap();
    let uev = rb.column(6).as_any().downcast_ref::<StringArray>().unwrap();
    let uev_ts = rb.column(7).as_any().downcast_ref::<Int64Array>().unwrap();

    assert_eq!(h64.value(0), yggdryl::xxhash::xxh3_64(b"r1"));
    assert_ne!(h_comp.value(0), h64.value(0));
    assert_eq!(h128.value(0).len(), 32);
    assert_eq!(h128.value(0), yggdryl::xxhash::xxh3_128_hex(b"r1"));
    assert_eq!(h_classic.value(0), yggdryl::xxhash::xxh64(b"r1", 42));
    assert_eq!(uv7.value(0).len(), 36);
    assert_eq!(
        uev.value(0),
        yggdryl::uuid_ext::uuid_for_event(1_767_225_600_000_000_000, "event", b"r1").to_string()
    );
    // Roundtrip timestamp extracted from UUIDv7 matches 2026-01-01T00:00:00Z!
    assert_eq!(uev_ts.value(0), 1_767_225_600_000_000_000);
    assert!( !uev.is_null(3) );

    // Cross-verify against DuckDB vectorized `VArrowScalar` registration (both `yggdryl_*` and short aliases)!
    let duck = YggdrylDuckDb::global().expect("global YggdrylDuckDb");
    let duck_batches = duck
        .query_with_registered_batches(
            "SELECT \
               xxh3_64(id) AS h64, \
               yggdryl_xxh3_128(id) AS h128, \
               xxh64(id, 42) AS h_classic, \
               uuid_event(created_at_ns, id) AS uev, \
               uuid_ts_ns(yggdryl_uuid_event(created_at_ns, id)) AS uev_ts, \
               uuid_v7() AS uv7 \
             FROM sample",
            &[("sample", std::slice::from_ref(&batch))],
        )
        .expect("DuckDB xxhash/uuid query");
    let db = &duck_batches[0];
    let d_h64 = db.column(0).as_any().downcast_ref::<UInt64Array>().unwrap();
    let d_h128 = db.column(1).as_any().downcast_ref::<StringArray>().unwrap();
    let d_hclassic = db.column(2).as_any().downcast_ref::<UInt64Array>().unwrap();
    let d_uev = db.column(3).as_any().downcast_ref::<StringArray>().unwrap();
    let d_uev_ts = db.column(4).as_any().downcast_ref::<Int64Array>().unwrap();
    let d_uv7 = db.column(5).as_any().downcast_ref::<StringArray>().unwrap();

    for r in 0..4 {
        assert_eq!(d_h64.value(r), h64.value(r));
        assert_eq!(d_h128.value(r), h128.value(r));
        assert_eq!(d_hclassic.value(r), h_classic.value(r));
        assert_eq!(d_uev.value(r), uev.value(r));
        assert_eq!(d_uev_ts.value(r), uev_ts.value(r));
        assert_eq!(d_uv7.value(r).len(), 36);
    }
}

#[tokio::test]
async fn uri_native_sql_multi_format_join_write_into_and_merge_into_end_to_end() {
    use tempfile::TempDir;
    use yggdryl::duckdb_ext::YggdrylDuckDb;
    use yggdryl::expr::execute_uri_sql;
    use yggdryl::table::{BaseTable, Table, TableWriteOptions};
    use yggdryl::uri::{Lrl, URI};

    let tmp = TempDir::new().expect("tempdir");

    // 1. Seed `./dim_users.arrow` (Apache Arrow IPC)
    let users_path = tmp.path().join("dim_users.arrow");
    let users_uri = URI::from(Lrl::from_path(&users_path)).to_string();
    let users_schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("name", DataType::Utf8, false),
    ]));
    let users_batch = RecordBatch::try_new(
        users_schema,
        vec![
            Arc::new(Int64Array::from(vec![1, 2, 3])),
            Arc::new(StringArray::from(vec!["Alice", "Bob", "Carol"])),
        ],
    )
    .unwrap();
    Table::open(users_uri.as_str())
        .await
        .unwrap()
        .write_batches(vec![users_batch], &TableWriteOptions::overwrite())
        .await
        .unwrap();

    // 2. Seed `./fact_events.jsonl.zst` (Zstd-compressed JSON Lines)
    let events_path = tmp.path().join("fact_events.jsonl.zst");
    let events_uri = URI::from(Lrl::from_path(&events_path)).to_string();
    let events_schema = Arc::new(Schema::new(vec![
        Field::new("event_id", DataType::Utf8, false),
        Field::new("user_id", DataType::Int64, false),
        Field::new("revenue", DataType::Int64, false),
    ]));
    let events_batch = RecordBatch::try_new(
        events_schema,
        vec![
            Arc::new(StringArray::from(vec!["e1", "e2", "e3"])),
            Arc::new(Int64Array::from(vec![1, 1, 2])),
            Arc::new(Int64Array::from(vec![100, 150, 80])),
        ],
    )
    .unwrap();
    Table::open(events_uri.as_str())
        .await
        .unwrap()
        .write_batches(vec![events_batch], &TableWriteOptions::overwrite())
        .await
        .unwrap();

    // 3. Seed `./targets.xlsx#Targets` (Excel worksheet) to verify multi-format `.arrow` + `.jsonl.zst` + `.xlsx#Sheet` SQL joins!
    let xlsx_path = tmp.path().join("targets.xlsx");
    let xlsx_sheet_uri = format!("{}#Targets", URI::from(Lrl::from_path(&xlsx_path)));
    let targets_schema = Arc::new(Schema::new(vec![
        Field::new("user_id", DataType::Int64, false),
        Field::new("tier", DataType::Utf8, false),
    ]));
    let targets_batch = RecordBatch::try_new(
        targets_schema,
        vec![
            Arc::new(Int64Array::from(vec![1, 2, 3])),
            Arc::new(StringArray::from(vec!["gold", "silver", "bronze"])),
        ],
    )
    .unwrap();
    Table::open(xlsx_sheet_uri.as_str())
        .await
        .unwrap()
        .write_batches(vec![targets_batch], &TableWriteOptions::overwrite())
        .await
        .unwrap();

    // 4. URI-native `SELECT ... FROM '<arrow>' u LEFT JOIN "<jsonl.zst>" e ...` (testing BOTH single-quoted & double-quoted URIs!)
    let join_sql = format!(
        "SELECT u.id, u.name, COUNT(e.event_id) AS events \
         FROM '{users_uri}' u \
         LEFT JOIN \"{events_uri}\" e ON u.id = e.user_id \
         GROUP BY u.id, u.name \
         ORDER BY u.id ASC"
    );

    // 4a. Portable pure-Rust `execute_uri_sql`
    let portable_res = execute_uri_sql(&join_sql).await.expect("portable URI JOIN");
    assert_eq!(portable_res.total_rows(), 3);
    let pb = &portable_res.batches[0];
    assert_eq!(pb.schema().field(0).name(), "id");
    assert_eq!(pb.schema().field(1).name(), "name");
    assert_eq!(pb.schema().field(2).name(), "events");
    let p_events = pb.column(2).as_any().downcast_ref::<Int64Array>().unwrap();
    assert_eq!(p_events.values(), &[2, 1, 0]); // Alice=2, Bob=1, Carol=0

    // 4b. DuckDB 2.0 `execute_sql_smart` (joining `.arrow` + `.jsonl.zst` + `.xlsx#Targets`!)
    let duck = YggdrylDuckDb::global().expect("global DuckDB");
    let three_way_sql = format!(
        "SELECT u.id, u.name, t.tier, COUNT(e.event_id) AS events, COALESCE(SUM(e.revenue), 0)::BIGINT AS revenue \
         FROM '{users_uri}' u \
         INNER JOIN \"{xlsx_sheet_uri}\" t ON u.id = t.user_id \
         LEFT JOIN \"{events_uri}\" e ON u.id = e.user_id \
         GROUP BY u.id, u.name, t.tier \
         ORDER BY u.id ASC"
    );
    let duck_res = duck
        .execute_sql_smart(&three_way_sql)
        .await
        .expect("DuckDB 3-format URI JOIN");
    assert_eq!(duck_res.total_rows(), 3);
    let db = &duck_res.batches[0];
    let d_tiers = db.column(2).as_any().downcast_ref::<StringArray>().unwrap();
    let d_revs = db.column(4).as_any().downcast_ref::<Int64Array>().unwrap();
    assert_eq!(d_tiers.value(0), "gold");
    assert_eq!(d_revs.values(), &[250, 80, 0]);

    // 5. `WRITE INTO '<mart_revenue.parquet>' MODE OVERWRITE SELECT ...`
    let mart_path = tmp.path().join("mart_revenue.parquet");
    let mart_uri = URI::from(Lrl::from_path(&mart_path)).to_string();
    let write_sql = format!(
        "WRITE INTO '{mart_uri}' MODE OVERWRITE {three_way_sql}"
    );
    let write_out = duck.execute_sql_smart(&write_sql).await.expect("WRITE INTO");
    assert_eq!(write_out.write_report.as_ref().unwrap().rows_written, 3);

    // 6. `WRITE INTO '<mart_revenue.parquet>' MODE MERGE BY (id) SELECT ...`
    let delta_path = tmp.path().join("delta_batch1.json");
    let delta_uri = URI::from(Lrl::from_path(&delta_path)).to_string();
    std::fs::write(
        &delta_path,
        r#"[{"id":2,"name":"Bob","tier":"gold","events":3,"revenue":290},{"id":4,"name":"Dave","tier":"silver","events":1,"revenue":60}]"#,
    )
    .unwrap();
    let write_merge_sql = format!(
        "WRITE INTO '{mart_uri}' MODE MERGE BY (id) \
         SELECT id, name, tier, events, revenue FROM '{delta_uri}'"
    );
    let wm_out = execute_uri_sql(&write_merge_sql)
        .await
        .expect("WRITE INTO MODE MERGE BY");
    let wm_rep = wm_out.write_report.unwrap();
    assert_eq!(wm_rep.rows_updated, 1); // id=2
    assert_eq!(wm_rep.rows_inserted, 1); // id=4

    // 7. Full `MERGE INTO '<mart_revenue.parquet>' AS t USING (SELECT ...) AS s ON t.id = s.id ...`
    //    7a. Fast-path standard upsert (`WHEN MATCHED THEN UPDATE SET * WHEN NOT MATCHED THEN INSERT *`)
    let delta2_path = tmp.path().join("delta_batch2.csv");
    let delta2_uri = URI::from(Lrl::from_path(&delta2_path)).to_string();
    std::fs::write(
        &delta2_path,
        "id,name,tier,events,revenue\n3,Carol,silver,2,140\n5,Eve,gold,4,500\n",
    )
    .unwrap();
    let merge_fast_sql = format!(
        "MERGE INTO '{mart_uri}' AS t \
         USING (SELECT id, name, tier, events, revenue FROM '{delta2_uri}') AS s \
         ON t.id = s.id \
         WHEN MATCHED THEN UPDATE SET * \
         WHEN NOT MATCHED THEN INSERT *"
    );
    let mf_out = duck
        .execute_sql_smart(&merge_fast_sql)
        .await
        .expect("MERGE INTO fast upsert");
    let mf_rep = mf_out.write_report.unwrap();
    assert_eq!(mf_rep.rows_updated, 1); // id=3
    assert_eq!(mf_rep.rows_inserted, 1); // id=5

    //    7b. Conditional multi-clause `MERGE INTO` (`DELETE` + incremental `UPDATE SET revenue = t.revenue + s.delta` + `INSERT (cols) VALUES (...)`)!
    let cdc_path = tmp.path().join("cdc_events.jsonl");
    let cdc_uri = URI::from(Lrl::from_path(&cdc_path)).to_string();
    std::fs::write(
        &cdc_path,
        "{\"id\":4,\"name\":\"Dave\",\"tier\":\"silver\",\"op\":\"D\",\"delta\":0}\n\
         {\"id\":1,\"name\":\"Alice\",\"tier\":\"platinum\",\"op\":\"U\",\"delta\":50}\n\
         {\"id\":6,\"name\":\"Frank\",\"tier\":\"bronze\",\"op\":\"I\",\"delta\":75}\n",
    )
    .unwrap();
    let merge_cdc_sql = format!(
        "MERGE INTO '{mart_uri}' AS t \
         USING (SELECT id, name, tier, op, delta FROM '{cdc_uri}') AS s \
         ON t.id = s.id \
         WHEN MATCHED AND s.op = 'D' THEN DELETE \
         WHEN MATCHED THEN UPDATE SET tier = s.tier, revenue = t.revenue + s.delta \
         WHEN NOT MATCHED THEN INSERT (id, name, tier, events, revenue) VALUES (s.id, s.name, s.tier, 1, s.delta)"
    );
    let cdc_out = execute_uri_sql(&merge_cdc_sql)
        .await
        .expect("MERGE INTO conditional CDC");
    assert_eq!(cdc_out.rows_deleted, 1); // id=4 deleted
    let cdc_rep = cdc_out.write_report.unwrap();
    assert_eq!(cdc_rep.rows_updated, 1); // id=1 Alice 250 + 50 = 300
    assert_eq!(cdc_rep.rows_inserted, 1); // id=6 Frank = 75

    // Verify final `mart_revenue.parquet` state: ids [1, 2, 3, 5, 6] with expected revenues [300, 290, 140, 500, 75]!
    let final_mart = Table::open(mart_uri.as_str())
        .await
        .unwrap()
        .query_sql_batches("SELECT id, tier, revenue FROM tbl ORDER BY id ASC")
        .await
        .unwrap();
    let fm = concat_all(&final_mart);
    assert_eq!(fm.num_rows(), 5);
    let f_ids = fm.column(0).as_any().downcast_ref::<Int64Array>().unwrap();
    let f_tiers = fm.column(1).as_any().downcast_ref::<StringArray>().unwrap();
    let f_revs = fm.column(2).as_any().downcast_ref::<Int64Array>().unwrap();
    assert_eq!(f_ids.values(), &[1, 2, 3, 5, 6]);
    assert_eq!(f_tiers.value(0), "platinum");
    assert_eq!(f_revs.values(), &[300, 290, 140, 500, 75]);
}

fn concat_all(batches: &[RecordBatch]) -> RecordBatch {
    arrow_select::concat::concat_batches(&batches[0].schema(), batches).unwrap()
}

