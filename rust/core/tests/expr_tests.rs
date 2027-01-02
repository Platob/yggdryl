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
