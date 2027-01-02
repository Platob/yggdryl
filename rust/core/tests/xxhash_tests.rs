//! Isolated Domain Integration Test Suite for `yggdryl::xxhash`:
//! - One-shot SIMD-accelerated `xxh3_64`, `xxh3_64_seeded`, `xxh3_128`, `xxh3_128_seeded`,
//!   `xxh64`, `xxh3_64_hex`, and `xxh3_128_hex` across empty, short, mid-size, and large buffers.
//! - Incremental `Xxh3StreamHasher` chunk-boundary invariance, `Hasher` trait, and `reset()`.
//! - Async `hash_byte_stream_xxh3` over chunked `ByteStream`s and `URI::read_stream`.
//! - Vectorized `hash_arrow_array_xxh3` across primitives, floats (`-0.0 == +0.0` & canonical `NaN`),
//!   timestamps (cross-unit nanosecond normalization), dates, strings, binaries, `List`/`LargeList`/
//!   `FixedSizeList`, `Struct`, and `Decimal128` cast fallback.
//! - Composite `hash_record_batch_rows_xxh3` with 3-pass column resolution and null-slot tagging.

use std::hash::Hasher;
use std::sync::Arc;

use arrow_array::types::Int32Type;
use arrow_array::{
    Array, ArrayRef, BinaryArray, BooleanArray, Date32Array, Date64Array, Decimal128Array,
    FixedSizeBinaryArray, FixedSizeListArray, Float32Array, Float64Array, Int8Array, Int16Array,
    Int32Array, Int64Array, LargeBinaryArray, LargeListArray, LargeStringArray, ListArray,
    NullArray, RecordBatch, StringArray, StructArray, TimestampMicrosecondArray,
    TimestampMillisecondArray, TimestampNanosecondArray, TimestampSecondArray, UInt8Array,
    UInt16Array, UInt32Array, UInt64Array,
};
use arrow_schema::{DataType, Field, Schema, TimeUnit};
use bytes::Bytes;
use futures_util::stream;

use yggdryl::uri::{BaseURI, ByteStream, StreamBatchConfig, URI};
use yggdryl::xxhash::{
    Xxh3StreamHasher, hash_arrow_array_xxh3, hash_byte_stream_xxh3, hash_record_batch_rows_xxh3,
    xxh3_64, xxh3_64_hex, xxh3_64_seeded, xxh3_128, xxh3_128_hex, xxh3_128_seeded, xxh64,
};

#[test]
fn test_xxh3_and_xxh64_one_shot_and_hex_consistency() {
    // Empty, short (<=16B), mid (17..=240B), and long (>240B) payloads
    let sizes = [0usize, 1, 8, 16, 17, 64, 128, 129, 240, 241, 1024, 65_536];
    for len in sizes {
        let payload: Vec<u8> = (0..len).map(|i| (i.wrapping_mul(37) ^ 0x5A) as u8).collect();
        let h64 = xxh3_64(&payload);
        let h128 = xxh3_128(&payload);

        // Seed 0 must match unseeded XXH3
        assert_eq!(h64, xxh3_64_seeded(&payload, 0));
        assert_eq!(h128, xxh3_128_seeded(&payload, 0));

        // Distinct seeds must produce distinct digests
        let h64_s1 = xxh3_64_seeded(&payload, 42);
        let h64_s2 = xxh3_64_seeded(&payload, 99);
        assert_ne!(h64_s1, h64_s2);

        let h128_s1 = xxh3_128_seeded(&payload, 42);
        let h128_s2 = xxh3_128_seeded(&payload, 99);
        assert_ne!(h128_s1, h128_s2);

        // Hex helpers must be exact fixed-width lowercase hex
        let hex64 = xxh3_64_hex(&payload);
        let hex128 = xxh3_128_hex(&payload);
        assert_eq!(hex64.len(), 16);
        assert_eq!(hex128.len(), 32);
        assert_eq!(u64::from_str_radix(&hex64, 16).unwrap(), h64);
        assert_eq!(u128::from_str_radix(&hex128, 16).unwrap(), h128);
    }

    // Classic XXH64 sanity & official empty-input reference vector (seed 0 -> 0xef46db3751d8e999)
    assert_eq!(xxh64(b"", 0), 0xef46_db37_51d8_e999);
    assert_ne!(xxh64(b"yggdryl", 0), xxh64(b"yggdryl", 1));
}

#[test]
fn test_xxh3_stream_hasher_chunk_invariance_and_reset() {
    let data: Vec<u8> = (0..10_000).map(|i| (i * 131 + 17) as u8).collect();

    for seed in [0u64, 1, 0xCAFE_BABE_DEAD_BEEF] {
        let expected_64 = xxh3_64_seeded(&data, seed);
        let expected_128 = xxh3_128_seeded(&data, seed);

        for chunk_size in [1usize, 7, 31, 64, 240, 241, 513, 4096] {
            let mut stream_hasher = if seed == 0 {
                Xxh3StreamHasher::default()
            } else {
                Xxh3StreamHasher::with_seed(seed)
            };
            assert_eq!(stream_hasher.seed(), seed);

            for chunk in data.chunks(chunk_size) {
                stream_hasher.update(&[]); // empty updates must be no-ops
                stream_hasher.update(chunk);
            }

            assert_eq!(stream_hasher.bytes_hashed(), data.len() as u64);
            assert_eq!(stream_hasher.finish_64(), expected_64);
            assert_eq!(stream_hasher.finish_128(), expected_128);

            // Standard `std::hash::Hasher` trait compatibility
            assert_eq!(Hasher::finish(&stream_hasher), expected_64);

            // Clone + reset preserves seed and restarts cleanly
            let cloned = stream_hasher.clone();
            assert_eq!(cloned.finish_128(), expected_128);
            assert!(format!("{cloned:?}").contains("Xxh3StreamHasher"));

            stream_hasher.reset();
            assert_eq!(stream_hasher.bytes_hashed(), 0);
            assert_eq!(stream_hasher.finish_64(), xxh3_64_seeded(b"", seed));
        }
    }
}

#[tokio::test]
async fn test_hash_byte_stream_xxh3_incremental_and_uri_stream() {
    let payload: Vec<u8> = (0..32_768).map(|i| (i ^ (i >> 5)) as u8).collect();
    let seed = 0x1234_5678_9ABC_DEF0;

    let chunks: Vec<yggdryl::error::Result<Bytes>> = payload
        .chunks(1117)
        .map(|c| Ok(Bytes::copy_from_slice(c)))
        .collect();
    let byte_stream: ByteStream = Box::pin(stream::iter(chunks));

    let (h64, h128, total) = hash_byte_stream_xxh3(byte_stream, seed).await.unwrap();
    assert_eq!(total, payload.len() as u64);
    assert_eq!(h64, xxh3_64_seeded(&payload, seed));
    assert_eq!(h128, xxh3_128_seeded(&payload, seed));

    // Also stream directly from an in-memory `mem://` URI
    let mem_uri: URI = "mem://xxhash-test-bucket/stream_blob.bin".parse().unwrap();
    mem_uri.write_bytes(&payload).await.unwrap();
    let uri_stream = mem_uri
        .read_stream(&StreamBatchConfig::small().with_batch_bytes(4096))
        .await
        .unwrap();
    let (uh64, uh128, utotal) = hash_byte_stream_xxh3(uri_stream, 0).await.unwrap();
    assert_eq!(utotal, payload.len() as u64);
    assert_eq!(uh64, xxh3_64(&payload));
    assert_eq!(uh128, xxh3_128(&payload));
    let _ = mem_uri.delete().await;
}

#[test]
fn test_hash_arrow_array_xxh3_primitives_floats_timestamps_nested_and_fallback() {
    let seed = 777u64;

    // 1. Null array preserves full nullability
    let null_arr = NullArray::new(3);
    let h_null = hash_arrow_array_xxh3(&null_arr, seed).unwrap();
    assert_eq!(h_null.len(), 3);
    assert_eq!(h_null.null_count(), 3);

    // 2. Boolean & integer arrays (non-null and nullable)
    let bools = BooleanArray::from(vec![Some(true), None, Some(false), Some(true)]);
    let h_bools = hash_arrow_array_xxh3(&bools, seed).unwrap();
    assert_eq!(h_bools.null_count(), 1);
    assert!(h_bools.is_null(1));
    assert_eq!(h_bools.value(0), h_bools.value(3));
    assert_ne!(h_bools.value(0), h_bools.value(2));

    let i8_arr = Int8Array::from(vec![1i8, -2, 3]);
    let i16_arr = Int16Array::from(vec![Some(10i16), None, Some(10)]);
    let i32_arr = Int32Array::from(vec![100i32, 200, 100]);
    let i64_arr = Int64Array::from(vec![Some(42i64), None, Some(42)]);
    let u8_arr = UInt8Array::from(vec![1u8, 2, 1]);
    let u16_arr = UInt16Array::from(vec![7u16, 8, 7]);
    let u32_arr = UInt32Array::from(vec![99u32, 100, 99]);
    let u64_arr = UInt64Array::from(vec![1_000u64, 2_000, 1_000]);

    assert_eq!(
        hash_arrow_array_xxh3(&i32_arr, seed).unwrap().value(0),
        hash_arrow_array_xxh3(&i32_arr, seed).unwrap().value(2)
    );
    let h_i64 = hash_arrow_array_xxh3(&i64_arr, seed).unwrap();
    assert!(h_i64.is_null(1));
    assert_eq!(h_i64.value(0), h_i64.value(2));
    assert_eq!(hash_arrow_array_xxh3(&i8_arr, seed).unwrap().len(), 3);
    assert_eq!(hash_arrow_array_xxh3(&i16_arr, seed).unwrap().null_count(), 1);
    assert_eq!(
        hash_arrow_array_xxh3(&u8_arr, seed).unwrap().value(0),
        hash_arrow_array_xxh3(&u8_arr, seed).unwrap().value(2)
    );
    assert_eq!(
        hash_arrow_array_xxh3(&u16_arr, seed).unwrap().value(0),
        hash_arrow_array_xxh3(&u16_arr, seed).unwrap().value(2)
    );
    assert_eq!(
        hash_arrow_array_xxh3(&u32_arr, seed).unwrap().value(0),
        hash_arrow_array_xxh3(&u32_arr, seed).unwrap().value(2)
    );
    assert_eq!(
        hash_arrow_array_xxh3(&u64_arr, seed).unwrap().value(0),
        hash_arrow_array_xxh3(&u64_arr, seed).unwrap().value(2)
    );

    // 3. Float32 & Float64 canonicalization: `-0.0 == +0.0` and distinct `NaN` bit patterns match!
    let custom_nan_f64 = f64::from_bits(0x7FF8_0000_0000_BEEF);
    let f64_arr = Float64Array::from(vec![
        Some(0.0),
        Some(-0.0),
        Some(f64::NAN),
        Some(-f64::NAN),
        Some(custom_nan_f64),
        None,
    ]);
    let h_f64 = hash_arrow_array_xxh3(&f64_arr, seed).unwrap();
    assert_eq!(h_f64.value(0), h_f64.value(1), "-0.0 and +0.0 must hash identically");
    assert_eq!(h_f64.value(2), h_f64.value(3), "NaN and -NaN must hash identically");
    assert_eq!(
        h_f64.value(2),
        h_f64.value(4),
        "distinct NaN payloads must canonicalize identically"
    );
    assert!(h_f64.is_null(5));

    let f32_arr = Float32Array::from(vec![0.0f32, -0.0f32, f32::NAN, -f32::NAN]);
    let h_f32 = hash_arrow_array_xxh3(&f32_arr, seed).unwrap();
    assert_eq!(h_f32.value(0), h_f32.value(1));
    assert_eq!(h_f32.value(2), h_f32.value(3));

    // 4. Timestamps across Second / Millisecond / Microsecond / Nanosecond normalize to 64-bit ns
    let ts_sec = TimestampSecondArray::from(vec![1_700_000_000i64]);
    let ts_ms = TimestampMillisecondArray::from(vec![1_700_000_000_000i64]);
    let ts_us = TimestampMicrosecondArray::from(vec![1_700_000_000_000_000i64]);
    let ts_ns = TimestampNanosecondArray::from(vec![1_700_000_000_000_000_000i64]);
    let expected_ts_hash = hash_arrow_array_xxh3(&ts_ns, seed).unwrap().value(0);
    assert_eq!(hash_arrow_array_xxh3(&ts_sec, seed).unwrap().value(0), expected_ts_hash);
    assert_eq!(hash_arrow_array_xxh3(&ts_ms, seed).unwrap().value(0), expected_ts_hash);
    assert_eq!(hash_arrow_array_xxh3(&ts_us, seed).unwrap().value(0), expected_ts_hash);

    // 5. Date32, Date64, Utf8, LargeUtf8, Binary, LargeBinary, FixedSizeBinary
    let d32 = Date32Array::from(vec![19_723, 19_724, 19_723]);
    let d64 = Date64Array::from(vec![1_704_067_200_000i64, 0]);
    assert_eq!(
        hash_arrow_array_xxh3(&d32, seed).unwrap().value(0),
        hash_arrow_array_xxh3(&d32, seed).unwrap().value(2)
    );
    assert_ne!(
        hash_arrow_array_xxh3(&d64, seed).unwrap().value(0),
        hash_arrow_array_xxh3(&d64, seed).unwrap().value(1)
    );

    let s_arr = StringArray::from(vec![Some("alpha"), None, Some("alpha")]);
    let ls_arr = LargeStringArray::from(vec![Some("alpha"), None, Some("beta")]);
    let hs = hash_arrow_array_xxh3(&s_arr, seed).unwrap();
    let hls = hash_arrow_array_xxh3(&ls_arr, seed).unwrap();
    assert_eq!(hs.value(0), hs.value(2));
    assert_eq!(hs.value(0), hls.value(0));
    assert_ne!(hls.value(0), hls.value(2));

    let b_arr = BinaryArray::from(vec![Some(b"xyz".as_slice()), None, Some(b"xyz".as_slice())]);
    let lb_arr = LargeBinaryArray::from(vec![b"xyz".as_slice(), b"abc".as_slice()]);
    let fsb_arr =
        FixedSizeBinaryArray::try_from_iter([[1u8, 2, 3, 4], [1u8, 2, 3, 4]].into_iter())
            .unwrap();
    assert_eq!(
        hash_arrow_array_xxh3(&b_arr, seed).unwrap().value(0),
        hash_arrow_array_xxh3(&lb_arr, seed).unwrap().value(0)
    );
    assert_eq!(
        hash_arrow_array_xxh3(&fsb_arr, seed).unwrap().value(0),
        hash_arrow_array_xxh3(&fsb_arr, seed).unwrap().value(1)
    );

    // 6. Nested List, LargeList, FixedSizeList, and Struct
    let list_arr = ListArray::from_iter_primitive::<Int32Type, _, _>(vec![
        Some(vec![Some(1), None, Some(3)]),
        Some(vec![Some(1), Some(0), Some(3)]),
        None,
        Some(vec![Some(1), None, Some(3)]),
    ]);
    let h_list = hash_arrow_array_xxh3(&list_arr, seed).unwrap();
    assert_eq!(h_list.value(0), h_list.value(3));
    assert_ne!(h_list.value(0), h_list.value(1), "[1, NULL, 3] != [1, 0, 3]");
    assert!(h_list.is_null(2));

    let large_list = LargeListArray::from_iter_primitive::<Int32Type, _, _>(vec![
        Some(vec![Some(9), Some(8)]),
        Some(vec![Some(9), Some(8)]),
    ]);
    let h_ll = hash_arrow_array_xxh3(&large_list, seed).unwrap();
    assert_eq!(h_ll.value(0), h_ll.value(1));

    let fsl = FixedSizeListArray::from_iter_primitive::<Int32Type, _, _>(
        vec![
            Some(vec![Some(4), Some(5)]),
            None,
            Some(vec![Some(4), Some(5)]),
        ],
        2,
    );
    let h_fsl = hash_arrow_array_xxh3(&fsl, seed).unwrap();
    assert!(h_fsl.is_null(1));
    assert_eq!(h_fsl.value(0), h_fsl.value(2));

    let struct_arr = StructArray::from(vec![
        (
            Arc::new(Field::new("k", DataType::Utf8, true)),
            Arc::new(StringArray::from(vec![Some("a"), None, Some("a")])) as ArrayRef,
        ),
        (
            Arc::new(Field::new("v", DataType::Int64, true)),
            Arc::new(Int64Array::from(vec![Some(10), Some(10), Some(10)])) as ArrayRef,
        ),
    ]);
    let h_struct = hash_arrow_array_xxh3(&struct_arr, seed).unwrap();
    assert_eq!(h_struct.value(0), h_struct.value(2));
    assert_ne!(h_struct.value(0), h_struct.value(1));

    // 7. Fallback cast to Utf8 (`Decimal128`)
    let dec = Decimal128Array::from(vec![Some(12_345i128), None, Some(12_345i128)])
        .with_precision_and_scale(10, 2)
        .unwrap();
    let h_dec = hash_arrow_array_xxh3(&dec, seed).unwrap();
    assert!(h_dec.is_null(1));
    assert_eq!(h_dec.value(0), h_dec.value(2));
}

#[test]
fn test_hash_record_batch_rows_xxh3_three_pass_columns_and_null_disambiguation() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("UserId", DataType::Utf8, true),
        Field::new("partner_code", DataType::Utf8, true),
        Field::new(
            "event_ts",
            DataType::Timestamp(TimeUnit::Nanosecond, Some("UTC".into())),
            false,
        ),
    ]));

    // Rows designed to test NULL vs non-NULL slot disambiguation and duplicate equivalence:
    // row 0: ("alice", NULL,    100)
    // row 1: (NULL,    "alice", 100)
    // row 2: ("alice", "",      100)
    // row 3: (NULL,    NULL,    100)
    // row 4: ("alice", NULL,    100) -> identical to row 0!
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(StringArray::from(vec![
                Some("alice"),
                None,
                Some("alice"),
                None,
                Some("alice"),
            ])),
            Arc::new(StringArray::from(vec![
                None,
                Some("alice"),
                Some(""),
                None,
                None,
            ])),
            Arc::new(
                TimestampNanosecondArray::from(vec![100i64, 100, 100, 100, 999])
                    .with_timezone("UTC"),
            ),
        ],
    )
    .unwrap();

    // All columns (`None`): row 4 differs in `event_ts` (999 vs 100)
    let all_hashes = hash_record_batch_rows_xxh3(&batch, None, 0).unwrap();
    assert_eq!(all_hashes.len(), 5);
    assert_eq!(all_hashes.null_count(), 0, "composite row digests must never be null");
    assert_ne!(all_hashes.value(0), all_hashes.value(1));
    assert_ne!(all_hashes.value(0), all_hashes.value(2));
    assert_ne!(all_hashes.value(0), all_hashes.value(3));
    assert_ne!(all_hashes.value(0), all_hashes.value(4));

    // Projected via 3-pass resolver (`user_id` -> `UserId`, `PARTNER-CODE` -> `partner_code`):
    // row 0 and row 4 now match on the projected key columns!
    let cols = ["user_id".to_string(), "PARTNER-CODE".to_string()];
    let key_hashes = hash_record_batch_rows_xxh3(&batch, Some(&cols), 42).unwrap();
    assert_eq!(key_hashes.null_count(), 0);
    assert_eq!(key_hashes.value(0), key_hashes.value(4));
    assert_ne!(key_hashes.value(0), key_hashes.value(1));
    assert_ne!(key_hashes.value(0), key_hashes.value(2));
    assert_ne!(key_hashes.value(1), key_hashes.value(3));

    // Reversing column order produces distinct composite row digests
    let reversed_cols = ["partner_code".to_string(), "UserId".to_string()];
    let rev_hashes = hash_record_batch_rows_xxh3(&batch, Some(&reversed_cols), 42).unwrap();
    assert_ne!(key_hashes.value(0), rev_hashes.value(0));

    // Unknown column yields `Error::Config`
    let bad_cols = ["does_not_exist".to_string()];
    assert!(hash_record_batch_rows_xxh3(&batch, Some(&bad_cols), 0).is_err());

    // Empty batch returns 0-length UInt64Array
    let empty_batch = RecordBatch::new_empty(schema);
    let empty_hashes = hash_record_batch_rows_xxh3(&empty_batch, None, 0).unwrap();
    assert_eq!(empty_hashes.len(), 0);
}
