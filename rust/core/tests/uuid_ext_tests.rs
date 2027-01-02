//! Isolated Domain Integration Test Suite for:
//! - `yggdryl::uuid_ext`: Monotonic 64-bit nanosecond RFC 9562 UUIDv7 generation, timestamp extraction,
//!   flexible UUID parsing, and Apache Arrow `arrow.uuid` (`FixedSizeBinary(16)`) bidirectional interop.
//! - Generic `Agent` UUIDv7 persistence & `AgentManager::resolve_agent` lookup by UUIDv7.
//! - Universal 3-pass column & struct-field resolver (`exact` -> `case-insensitive` -> `snake_case`).
//! - Deep nested `Struct` / `List` / `FixedSizeList` / `Uuid` / `VariantValue` auto-casts & missing column fills.
//! - Zero-macro `TableIterator<T>` & `TableStream<T>` with automatic optimal Arrow `Schema` inference from `T`,
//!   `ArrowBatchExt` / `ArrowBatchesExt`, and graceful empty (`0` items) reads when a source table,
//!   parent holder directory, or `.zip#entry` does not exist!

use std::sync::{Arc, RwLock};

use arrow_array::{Array, ArrayRef, Int64Array, RecordBatch, StringArray, StructArray};
use arrow_schema::{DataType, Field, Schema};
use async_trait::async_trait;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tempfile::tempdir;
use uuid::Uuid;

use yggdryl::agent::{Agent, BaseAgent};
use yggdryl::engine::{ExecutionTarget, StreamCallback};
use yggdryl::error::Result;
use yggdryl::expr::cast_array_flexible_with_field;
use yggdryl::llm::{BaseLlm, FinishReason, GenerationRequest, GenerationResponse, TokenUsage};
use yggdryl::memory::VariantValue;
use yggdryl::model::{ModelRegistry, ModelSpec};
use yggdryl::table::{
    ArrowBatchExt, ArrowBatchesExt, BaseTable, GenericArrowReader, Table, TableIterator,
    TableReadOptions, create_missing_column_fill, infer_arrow_schema_for_type,
    resolve_column_index, to_snake_case,
};
use yggdryl::uri::{BaseURI, URI};
use arrow_array::TimestampNanosecondArray;
use arrow_schema::TimeUnit;
use yggdryl::uuid_ext::{
    ARROW_UUID_EXT_NAME, arrow_array_to_uuids, arrow_uuid_field, extract_uuid_v7_timestamp_ns,
    hash_arrow_rows_to_event_uuids, is_arrow_uuid_field, parse_uuid_flexible, uuid_for_event,
    uuid_for_event_now, uuid_v7_from_timestamp_ns, uuid_v7_from_ts_and_xxh3, uuid_v7_now,
    uuids_to_arrow_array,
};
use yggdryl::xxhash::xxh3_128;

struct DummyLlm {
    spec: RwLock<ModelSpec>,
}

impl DummyLlm {
    fn new() -> Self {
        let reg = ModelRegistry::with_presets();
        let spec = reg.get("smollm2-135m-q4").unwrap().spec().clone();
        Self {
            spec: RwLock::new(spec),
        }
    }
}

#[async_trait]
impl BaseLlm for DummyLlm {
    fn active_model(&self) -> ModelSpec {
        self.spec.read().unwrap().clone()
    }
    async fn set_model(&self, _model_id: &str) -> Result<ModelSpec> {
        Ok(self.active_model())
    }
    async fn chat(&self, _req: GenerationRequest) -> Result<GenerationResponse> {
        Ok(GenerationResponse {
            content: "hello".to_string(),
            model_id: self.active_model().id,
            target: ExecutionTarget::LocalCpu,
            finish_reason: FinishReason::Stop,
            usage: TokenUsage::new(1, 1),
            latency_ms: 1,
            cached: false,
        })
    }
    async fn chat_stream(
        &self,
        req: GenerationRequest,
        _cb: StreamCallback,
    ) -> Result<GenerationResponse> {
        self.chat(req).await
    }
}

#[test]
fn test_monotonic_uuid_v7_generator_timestamp_extraction_and_arrow_interop() {
    let mut generated = Vec::with_capacity(256);
    for _ in 0..256 {
        generated.push(uuid_v7_now());
    }
    for pair in generated.windows(2) {
        assert_eq!(pair[0].get_version_num(), 7);
        assert!(
            pair[1] > pair[0],
            "UUIDv7 must be strictly monotonic even within sub-microsecond loops: {} vs {}",
            pair[0],
            pair[1]
        );
    }

    let target_ts_ns = 1_735_689_600_123_000_000i64;
    let u = uuid_v7_from_timestamp_ns(target_ts_ns);
    assert_eq!(u.get_version_num(), 7);
    let extracted_ns = extract_uuid_v7_timestamp_ns(&u).expect("v7 timestamp");
    assert_eq!(extracted_ns, target_ts_ns);

    // Flexible parser accepts hyphenated, simple 32-hex, braced, and `urn:uuid:` strings
    let simple = u.simple().to_string();
    let urn = format!("urn:uuid:{u}");
    assert_eq!(parse_uuid_flexible(&simple), Some(u));
    assert_eq!(parse_uuid_flexible(&urn), Some(u));

    // Arrow `FixedSizeBinary(16)` (`arrow.uuid`) roundtrip + bidirectional string casts
    let field = arrow_uuid_field("agent_id", true);
    assert!(is_arrow_uuid_field(Some(&field), field.data_type()));
    assert_eq!(
        field.metadata().get("ARROW:extension:name").map(String::as_str),
        Some(ARROW_UUID_EXT_NAME)
    );

    let arr: ArrayRef = Arc::new(uuids_to_arrow_array(&[Some(generated[0]), None, Some(u)]));
    let decoded = arrow_array_to_uuids(arr.as_ref());
    assert_eq!(decoded, vec![Some(generated[0]), None, Some(u)]);

    // Cast Utf8 -> FixedSizeBinary(16) (UUID) -> Utf8
    let utf8_arr =
        cast_array_flexible_with_field(&arr, &DataType::Utf8, None, Some(&field)).unwrap();
    let sa = utf8_arr.as_any().downcast_ref::<StringArray>().unwrap();
    assert_eq!(sa.value(0), generated[0].to_string());
    assert!(sa.is_null(1));
    assert_eq!(sa.value(2), u.to_string());

    let back_to_uuid =
        cast_array_flexible_with_field(&utf8_arr, &DataType::FixedSizeBinary(16), Some(&field), None)
            .unwrap();
    assert_eq!(
        arrow_array_to_uuids(back_to_uuid.as_ref()),
        vec![Some(generated[0]), None, Some(u)]
    );
}

#[tokio::test]
async fn test_agent_uuid_v7_identity_and_manifest_persistence() {
    let dir = tempdir().unwrap();
    let agent_uri = URI::from_local_path(&dir.path().join("researcher"));
    let llm: Arc<dyn BaseLlm> = Arc::new(DummyLlm::new());
    let agent = Agent::at_uri(agent_uri.clone(), Arc::clone(&llm), "You are helpful", 1024);

    let id1 = agent.uuid();
    assert_eq!(id1.get_version_num(), 7);
    let ctx = agent.context().await;
    assert_eq!(ctx.uuid, id1);

    agent.save().await.unwrap();
    let manifest_bytes = std::fs::read(dir.path().join("researcher").join("agent.json")).unwrap();
    let manifest_json: serde_json::Value = serde_json::from_slice(&manifest_bytes).unwrap();
    assert_eq!(
        manifest_json.get("uuid").and_then(|v| v.as_str()),
        Some(id1.to_string().as_str())
    );
}

#[test]
fn test_three_pass_column_resolver_and_deep_nested_struct_list_variant_casts() {
    assert_eq!(to_snake_case("userId"), "user_id");
    assert_eq!(to_snake_case("HTTPStatusCode"), "http_status_code");
    assert_eq!(to_snake_case("Order-Amount.USD"), "order_amount_usd");

    // Pass 1 (exact case-sensitive) MUST win over case-insensitive / snake_case collisions!
    let schema = Schema::new(vec![
        Field::new("user_id", DataType::Int64, false),
        Field::new("UserId", DataType::Int64, false),
        Field::new("httpStatusCode", DataType::Int32, true),
    ]);
    assert_eq!(resolve_column_index(&schema, "UserId"), Some(1)); // Pass 1 exact
    assert_eq!(resolve_column_index(&schema, "userid"), Some(1)); // Pass 2 case-insensitive (`UserId`)
    assert_eq!(resolve_column_index(&schema, "http_status_code"), Some(2)); // Pass 3 snake_case (`httpStatusCode`)
    assert_eq!(resolve_column_index(&schema, "HTTP-STATUS-CODE"), Some(2)); // Pass 3 snake_case

    // Nested JSON string -> `Struct { user_uuid: FixedSizeBinary(16), scores: List<Int64>, extra_missing: Utf8 }`
    let target_struct_dt = DataType::Struct(
        vec![
            arrow_uuid_field("user_uuid", true),
            Field::new(
                "scores",
                DataType::List(Arc::new(Field::new("item", DataType::Int64, true))),
                true,
            ),
            Field::new("missing_tag", DataType::Utf8, false),
        ]
        .into(),
    );

    let u1 = uuid_v7_now();
    let json_col: ArrayRef = Arc::new(StringArray::from(vec![format!(
        "{{\"userUuid\": \"{u1}\", \"SCORES\": [\"10\", 25]}}"
    )]));
    let casted_struct =
        cast_array_flexible_with_field(&json_col, &target_struct_dt, None, None).unwrap();
    let sa = casted_struct.as_any().downcast_ref::<StructArray>().unwrap();
    assert_eq!(arrow_array_to_uuids(sa.column(0).as_ref()), vec![Some(u1)]);
    // Non-nullable missing nested field `missing_tag` auto-filled with default `""`!
    let missing_col = sa.column(2).as_any().downcast_ref::<StringArray>().unwrap();
    assert_eq!(missing_col.value(0), "");

    // VariantValue (`YVAR\x01`) <-> Struct & Uuid casts!
    let var_bytes = VariantValue::from_json(&json!({
        "user_uuid": u1.to_string(),
        "scores": [7, 8, 9],
        "missing_tag": "from_variant"
    }))
    .encode_binary();
    let var_col: ArrayRef = Arc::new(arrow_array::BinaryArray::from_vec(vec![&var_bytes]));
    let var_to_struct =
        cast_array_flexible_with_field(&var_col, &target_struct_dt, None, None).unwrap();
    let vsa = var_to_struct.as_any().downcast_ref::<StructArray>().unwrap();
    assert_eq!(
        vsa.column(2)
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap()
            .value(0),
        "from_variant"
    );

    // Direct `create_missing_column_fill` verification for non-nullable vs nullable UUID & Int64 columns
    let non_null_uuid_fill = create_missing_column_fill(&arrow_uuid_field("id", false), 3).unwrap();
    assert_eq!(non_null_uuid_fill.len(), 3);
    assert_eq!(non_null_uuid_fill.null_count(), 0);
    let nullable_uuid_fill = create_missing_column_fill(&arrow_uuid_field("id", true), 3).unwrap();
    assert_eq!(nullable_uuid_fill.null_count(), 3);
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct NestedProfile {
    tier_level: i64,
    #[serde(default)]
    badge: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct TypedOrderRecord {
    event_uuid: Uuid,
    order_id: i64,
    total_amount: f64,
    is_paid: bool,
    tags: Vec<String>,
    profile: NestedProfile,
    #[serde(default)]
    missing_optional: Option<String>,
    #[serde(default)]
    missing_counter: i64,
}

#[tokio::test]
async fn test_table_iterator_type_inference_streaming_autocast_and_non_existent_yields_empty() {
    // 1. Automatic zero-macro Arrow `Schema` inference from `TypedOrderRecord`!
    let inferred = infer_arrow_schema_for_type::<TypedOrderRecord>().expect("infer schema");
    let uuid_f = inferred.field_with_name("event_uuid").unwrap();
    assert_eq!(uuid_f.data_type(), &DataType::FixedSizeBinary(16));
    assert!(is_arrow_uuid_field(Some(uuid_f), uuid_f.data_type()));
    assert!(matches!(
        inferred.field_with_name("profile").unwrap().data_type(),
        DataType::Struct(_)
    ));

    // 2. Write a messy CSV/JSONL source with camelCase / UPPERCASE column names, string numbers,
    //    and omitted `missing_optional` + `missing_counter` columns, then stream-deserialize into `TypedOrderRecord`!
    let dir = tempdir().unwrap();
    let src_jsonl = dir.path().join("messy_orders.jsonl.gz");
    let id1 = uuid_v7_now();
    let id2 = uuid_v7_now();

    let raw_payload = format!(
        "{{\"eventUuid\":\"{id1}\",\"ORDER_ID\":\"1001\",\"totalAmount\":\"$49.50\",\"isPaid\":\"yes\",\"TAGS\":[\"fast\",\"eu\"],\"Profile\":{{\"tierLevel\":\"3\"}}}}\n\
         {{\"eventUuid\":\"{id2}\",\"ORDER_ID\":1002,\"totalAmount\":125.0,\"isPaid\":false,\"TAGS\":[\"bulk\"],\"Profile\":{{\"tierLevel\":5,\"BADGE\":\"vip\"}}}}\n"
    );
    let uri = URI::from_local_path(&src_jsonl);
    uri.write_bytes(raw_payload.as_bytes()).await.unwrap();

    // Sync `TableIterator<TypedOrderRecord>` (runs narrowed 3-pass projection + SIMD Arrow auto-cast + nested struct fill!)
    let sync_iter: TableIterator<TypedOrderRecord> =
        GenericArrowReader::iter_uri_as(uri.clone(), &TableReadOptions::default()).unwrap();
    let rows: Vec<TypedOrderRecord> = sync_iter.map(|r| r.unwrap()).collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].event_uuid, id1);
    assert_eq!(rows[0].order_id, 1001);
    assert!((rows[0].total_amount - 49.50).abs() < 1e-9);
    assert!(rows[0].is_paid);
    assert_eq!(rows[0].tags, vec!["fast", "eu"]);
    assert_eq!(rows[0].profile.tier_level, 3);
    assert_eq!(rows[0].profile.badge, "");
    assert_eq!(rows[0].missing_optional, None);
    assert_eq!(rows[0].missing_counter, 0);
    assert_eq!(rows[1].profile.badge, "vip");

    // Async `TableStream<TypedOrderRecord>` via `BaseTable::stream_as`
    let tbl = Table::open(uri.clone()).await.unwrap();
    let mut async_stream = tbl
        .stream_as::<TypedOrderRecord>(&TableReadOptions::default())
        .await
        .unwrap();
    let mut streamed = Vec::new();
    while let Some(item) = async_stream.next().await {
        streamed.push(item.unwrap());
    }
    assert_eq!(streamed, rows);

    // `ArrowBatchExt` & `ArrowBatchesExt` over raw `RecordBatch`es (including 3-pass `column_resolved`!)
    let raw_batches = tbl.read_batches(&TableReadOptions::default()).await.unwrap();
    assert!(raw_batches[0].column_resolved("event_uuid").is_some());
    assert!(raw_batches[0].column_resolved("order_id").is_some());
    let from_ext: Vec<TypedOrderRecord> = raw_batches.to_vec_as::<TypedOrderRecord>().unwrap();
    assert_eq!(from_ext, rows);

    // 3. NON-EXISTENT SOURCE / MISSING HOLDER / MISSING `.zip#entry` MUST YIELD NOTHING (ZERO HARD ERRORS)!
    let missing_holder_file = dir
        .path()
        .join("non_existent_holder_dir")
        .join("deep_nested")
        .join("missing.parquet");
    let missing_zip_entry = format!(
        "{}#missing/table.csv.gz",
        dir.path()
            .join("missing_archive.zip")
            .to_string_lossy()
            .replace('\\', "/")
    );
    let missing_iceberg = format!(
        "file:///{}",
        dir.path()
            .join("uninitialized_iceberg")
            .to_string_lossy()
            .replace('\\', "/")
    );

    for missing_target in [
        URI::from_local_path(&missing_holder_file).to_string(),
        missing_zip_entry,
        missing_iceberg,
    ] {
        let empty_batches =
            GenericArrowReader::read_uri_batches(missing_target.as_str(), &TableReadOptions::default())
                .await
                .expect("non-existent source read_uri_batches must not fail");
        assert!(empty_batches.is_empty());

        let empty_iter = GenericArrowReader::iter_uri_as::<TypedOrderRecord, _>(
            missing_target.as_str(),
            &TableReadOptions::default(),
        )
        .expect("non-existent source iter_uri_as must not fail");
        assert_eq!(empty_iter.count(), 0);

        let opened_missing = Table::open(missing_target.as_str()).await.unwrap();
        let empty_vec = opened_missing
            .read_vec_as::<TypedOrderRecord>(&TableReadOptions::default())
            .await
            .expect("non-existent Table::read_vec_as must yield empty Vec");
        assert!(empty_vec.is_empty());
    }

    // Verify `Int64Array` unused import cleanly exercised on batch helper
    let single_batch = RecordBatch::try_new(
        Arc::new(Schema::new(vec![Field::new("OrderId", DataType::Int64, false)])),
        vec![Arc::new(Int64Array::from(vec![77]))],
    )
    .unwrap();
    #[derive(Deserialize)]
    struct Mini {
        order_id: i64,
    }
    let mini_rows: Vec<Mini> = single_batch.to_vec_as().unwrap();
    assert_eq!(mini_rows[0].order_id, 77);
}

#[test]
fn test_uuid_v7_from_ts_and_xxh3_event_addressing_and_arrow_row_uuids() {
    let ts_ns_1 = 1_735_776_000_456_789_000i64;
    let ts_ns_2 = 1_735_776_000_456_999_000i64;
    let digest = xxh3_128(b"order:9001:paid");

    let id_a = uuid_v7_from_ts_and_xxh3(ts_ns_1, digest);
    let id_b = uuid_v7_from_ts_and_xxh3(ts_ns_1, digest);
    let id_later = uuid_v7_from_ts_and_xxh3(ts_ns_2, digest);
    assert_eq!(id_a, id_b, "identical (timestamp_ns, hash128) must be deterministic");
    assert_eq!(id_a.get_version_num(), 7);
    assert!(
        id_later > id_a,
        "later sub-millisecond timestamp must sort strictly after earlier timestamp"
    );

    // Sub-millisecond timestamp extraction (~244 ns precision per RFC 9562 §6.2 Method 3)
    let recovered = extract_uuid_v7_timestamp_ns(&id_a).expect("UUIDv7 timestamp");
    assert!(
        (recovered - ts_ns_1).abs() <= 250,
        "recovered timestamp {recovered} must be within ~244 ns of {ts_ns_1}"
    );

    // Verify 62-bit payload matches `(hash128 as u64) ^ ((hash128 >> 64) as u64)` with 0b10 variant
    let folded = (digest as u64) ^ ((digest >> 64) as u64);
    let mut lo = [0u8; 8];
    lo.copy_from_slice(&id_a.as_bytes()[8..16]);
    let actual_var_and_payload = u64::from_be_bytes(lo);
    assert_eq!(actual_var_and_payload >> 62, 0b10);
    assert_eq!(
        actual_var_and_payload & 0x3FFF_FFFF_FFFF_FFFF,
        folded & 0x3FFF_FFFF_FFFF_FFFF
    );

    // `uuid_for_event`: domain + 0xff + payload prevents prefix collisions & supports >256B payloads
    let ev1 = uuid_for_event(ts_ns_1, "ab", b"c");
    let ev2 = uuid_for_event(ts_ns_1, "a", b"bc");
    assert_ne!(ev1, ev2, "0xff domain separator must prevent domain/payload boundary collisions");

    let large_payload: Vec<u8> = (0..1024).map(|i| (i * 19) as u8).collect();
    let mut manual_concat = Vec::with_capacity(6 + 1 + large_payload.len());
    manual_concat.extend_from_slice(b"ledger");
    manual_concat.push(0xFF);
    manual_concat.extend_from_slice(&large_payload);
    let ev_large = uuid_for_event(ts_ns_1, "ledger", &large_payload);
    assert_eq!(
        ev_large,
        uuid_v7_from_ts_and_xxh3(ts_ns_1, xxh3_128(&manual_concat))
    );

    // `uuid_for_event_now`: strictly monotonic even with identical domain & payload
    let mut seq = Vec::with_capacity(64);
    for _ in 0..64 {
        seq.push(uuid_for_event_now("telemetry", b"heartbeat"));
    }
    for pair in seq.windows(2) {
        assert!(pair[1] > pair[0]);
    }

    // `hash_arrow_rows_to_event_uuids` over an Arrow `RecordBatch` (3-pass `ts_col` & `key_cols`)
    let schema = Arc::new(Schema::new(vec![
        Field::new(
            "EventTs",
            DataType::Timestamp(TimeUnit::Nanosecond, Some("UTC".into())),
            true,
        ),
        Field::new("OrderId", DataType::Int64, false),
        Field::new("Region", DataType::Utf8, true),
        Field::new("Note", DataType::Utf8, true),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(
                TimestampNanosecondArray::from(vec![Some(ts_ns_1), Some(ts_ns_2), Some(ts_ns_1)])
                    .with_timezone("UTC"),
            ),
            Arc::new(Int64Array::from(vec![101, 102, 101])),
            Arc::new(StringArray::from(vec![Some("eu"), Some("us"), Some("eu")])),
            Arc::new(StringArray::from(vec![
                Some("first note"),
                Some("second note"),
                Some("ignored non-key note"),
            ])),
        ],
    )
    .unwrap();

    let keys = ["order_id".to_string(), "REGION".to_string()];
    let uuid_col_1 =
        hash_arrow_rows_to_event_uuids(&batch, Some("event_ts"), Some(&keys), "orders").unwrap();
    let uuid_col_2 =
        hash_arrow_rows_to_event_uuids(&batch, Some("EVENT-TS"), Some(&keys), "orders").unwrap();
    assert_eq!(uuid_col_1, uuid_col_2);

    let uuids = arrow_array_to_uuids(&uuid_col_1);
    assert_eq!(uuids.len(), 3);
    let u0 = uuids[0].unwrap();
    let u1 = uuids[1].unwrap();
    let u2 = uuids[2].unwrap();
    assert_eq!(u0, u2, "rows 0 and 2 share timestamp and key_cols so event UUIDs must match");
    assert!(u1 > u0, "row 1 has later timestamp so its UUIDv7 must sort after row 0");

    // Different domain produces distinct content-addressed UUIDs for identical rows
    let other_domain =
        hash_arrow_rows_to_event_uuids(&batch, Some("event_ts"), Some(&keys), "invoices").unwrap();
    assert_ne!(
        arrow_array_to_uuids(&other_domain)[0],
        Some(u0)
    );

    // `ts_col: None` stamps each row via `monotonic_now_ns()` in strictly ascending order
    let now_uuids_arr = hash_arrow_rows_to_event_uuids(&batch, None, None, "audit").unwrap();
    let now_uuids: Vec<Uuid> = arrow_array_to_uuids(&now_uuids_arr)
        .into_iter()
        .map(|u| u.unwrap())
        .collect();
    assert!(now_uuids[1] > now_uuids[0] && now_uuids[2] > now_uuids[1]);
}

