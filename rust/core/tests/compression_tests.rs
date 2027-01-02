//! Dedicated Integration Test Suite for `yggdryl::compression`, Generic `URI` Compression/Streaming,
//! `.zip#entry` & `.zip?entry=...` Random-Access Virtual Archives, and Compressed Text Tables
//! (`.csv.gz`, `.tsv.gz`, `.jsonl.gz`, `.json.gz`, `.jsonl.zst`, and Tables Inside `.zip` Archives).

use std::sync::Arc;

use arrow_array::{Array, Float64Array, Int64Array, RecordBatch, StringArray};
use arrow_schema::{DataType, Field, Schema};
use futures_util::StreamExt;
use tempfile::tempdir;

use yggdryl::compression::{
    BaseCompressor, CompressionCodec, CompressionLevel, CompressionOptions, compress_gzip,
    compress_gzip_parallel, compress_with_report, decompress_gzip, gzip_decode_stream,
    gzip_encode_stream, is_gzip_magic, select_adaptive_codec,
};
use yggdryl::expr::Expression;
use yggdryl::table::{
    BaseTable, FormatWriteOptions, Table, TableCompression, TableFormat, TableReadOptions,
    TableWriteOptions, WriteMode,
};
use yggdryl::uri::{BaseURI, StreamBatchConfig, URI, collect_stream, stream_from_bytes};

fn sample_sales_batch(offset: i64, rows: usize) -> RecordBatch {
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("region", DataType::Utf8, false),
        Field::new("amount", DataType::Float64, false),
    ]));
    let regions = ["eu-west", "us-east", "ap-south", "eu-central"];
    let ids: Vec<i64> = (0..rows).map(|i| offset + i as i64).collect();
    let regs: Vec<&str> = (0..rows).map(|i| regions[i % regions.len()]).collect();
    let amts: Vec<f64> = (0..rows).map(|i| (i as f64) * 12.5 + 10.0).collect();

    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from(ids)),
            Arc::new(StringArray::from(regs)),
            Arc::new(Float64Array::from(amts)),
        ],
    )
    .expect("valid sample sales batch")
}

#[test]
fn test_simd_gzip_single_and_parallel_multimember_roundtrip() {
    let mut payload = Vec::with_capacity(900 * 1024);
    for i in 0..12_000 {
        payload.extend_from_slice(
            format!("{{\"id\":{i},\"agent\":\"yggdryl\",\"msg\":\"parallel-simd-gzip-line-{i}\"}}\n")
                .as_bytes(),
        );
    }

    let single = compress_gzip(&payload, &CompressionOptions::gzip(CompressionLevel::Default)).unwrap();
    assert!(is_gzip_magic(&single));
    assert!(single.len() < payload.len() / 4);
    assert_eq!(decompress_gzip(&single).unwrap(), payload);

    // Parallel multi-member RFC-1952 Gzip across small 128 KiB member chunks
    let parallel =
        compress_gzip_parallel(&payload, CompressionLevel::Fastest, 128 * 1024, 4).unwrap();
    assert!(is_gzip_magic(&parallel));
    assert!(parallel.len() < payload.len() / 3);
    let restored = decompress_gzip(&parallel).unwrap();
    assert_eq!(restored, payload);
}

#[tokio::test]
async fn test_true_streaming_gzip_encode_decode_tiny_chunks() {
    let mut payload = Vec::with_capacity(256 * 1024);
    for i in 0..4000 {
        payload.extend_from_slice(format!("row-{i:05}\talpha\tbeta\tgamma\n").as_bytes());
    }

    // Use tiny 1 KiB stream batches to stress multi-boundary incremental streaming Gzip!
    let tiny_cfg = StreamBatchConfig {
        batch_bytes: 1024,
        max_memory_bytes: Some(16 * 1024 * 1024),
        flush_every_batches: 2,
        use_mmap: false,
        ..Default::default()
    };

    let raw_in = stream_from_bytes(payload.clone(), &tiny_cfg);
    let gz_stream = gzip_encode_stream(raw_in, CompressionLevel::Default, 4096);
    let gz_bytes = collect_stream(gz_stream, Some(16 * 1024 * 1024)).await.unwrap();
    assert!(is_gzip_magic(&gz_bytes));

    // Concatenate TWO independent gzip streams to verify multi-member streaming CRC32 verification!
    let mut two_members = gz_bytes.clone();
    two_members.extend_from_slice(&gz_bytes);

    let member_in = stream_from_bytes(two_members, &tiny_cfg);
    let decoded_stream = gzip_decode_stream(member_in, 4096);
    let decoded = collect_stream(decoded_stream, Some(16 * 1024 * 1024))
        .await
        .unwrap();

    let mut expected = payload.clone();
    expected.extend_from_slice(&payload);
    assert_eq!(decoded, expected);
}

#[test]
fn test_adaptive_codec_selection_and_zstd_lz4_roundtrip() {
    let text_payload = "id,name,score\n1,alice,99.5\n2,bob,88.0\n".repeat(100);
    let opts = CompressionOptions::default();
    assert_eq!(
        select_adaptive_codec(text_payload.as_bytes(), &opts),
        CompressionCodec::Gzip
    );

    let low_lat = CompressionOptions::default().with_low_latency(true);
    assert_eq!(
        select_adaptive_codec(text_payload.as_bytes(), &low_lat),
        CompressionCodec::Lz4
    );

    for codec in [
        CompressionCodec::Gzip,
        CompressionCodec::Deflate,
        CompressionCodec::Zstd,
        CompressionCodec::Lz4,
        CompressionCodec::Auto,
    ] {
        let c_opts = CompressionOptions {
            codec,
            ..Default::default()
        };
        let (compressed, rep) = compress_with_report(text_payload.as_bytes(), &c_opts).unwrap();
        assert!(rep.ratio() > 2.0, "expected >2x ratio for {codec}");
        let restored = rep.codec.decompress(&compressed).unwrap();
        assert_eq!(restored, text_payload.as_bytes());
    }
}

#[tokio::test]
async fn test_uri_generic_compressed_bytes_and_streams() {
    let dir = tempdir().unwrap();
    let gz_path = dir.path().join("events.log.gz");
    let uri = URI::from_local_path(&gz_path);

    let text = b"hello compressed world\n".repeat(500);
    uri.write_bytes_with_compression(&text, &CompressionOptions::default())
        .await
        .unwrap();

    // Verify underlying disk file is genuinely Gzip-compressed
    let raw_on_disk = uri.read_bytes().await.unwrap();
    assert!(is_gzip_magic(&raw_on_disk));
    assert!(raw_on_disk.len() < text.len() / 5);

    // Transparent decoded read (both bytes & bounded stream)
    let decoded = uri.read_decoded_bytes().await.unwrap();
    assert_eq!(decoded, text);

    let cfg = StreamBatchConfig {
        batch_bytes: 2048,
        ..Default::default()
    };
    let decoded_st = uri.read_decoded_stream(&cfg).await.unwrap();
    let streamed_out = collect_stream(decoded_st, Some(8 * 1024 * 1024))
        .await
        .unwrap();
    assert_eq!(streamed_out, text);
}

#[tokio::test]
async fn test_compressed_text_tables_csv_tsv_json_jsonl() {
    let dir = tempdir().unwrap();
    let batch1 = sample_sales_batch(1, 120);
    let batch2 = sample_sales_batch(121, 80);

    for filename in [
        "sales.csv.gz",
        "sales.tsv.gz",
        "sales.jsonl.gz",
        "sales.json.gz",
        "sales.jsonl.zst",
    ] {
        let fpath = dir.path().join(filename);
        let uri = URI::from_local_path(&fpath);
        let tbl = Table::open(uri.clone()).await.unwrap();

        let rep1 = tbl
            .write_batches(vec![batch1.clone()], &TableWriteOptions::default())
            .await
            .unwrap();
        assert_eq!(rep1.rows_written, 120);

        // Append second batch onto compressed text table!
        let rep2 = tbl
            .write_batches(vec![batch2.clone()], &TableWriteOptions::default())
            .await
            .unwrap();
        assert_eq!(rep2.rows_written, 80);

        // Verify raw file on disk is compressed (not plaintext)
        let raw = uri.read_bytes().await.unwrap();
        if filename.ends_with(".gz") {
            assert!(is_gzip_magic(&raw), "{filename} must have Gzip header");
        }

        // Run SQL filter + aggregation over compressed text table
        let expr = Expression::parse_sql(
            "SELECT region, COUNT(*) AS cnt FROM tbl WHERE id >= 50 GROUP BY region ORDER BY region ASC",
        )
        .unwrap();
        let res = tbl.query_batches(&expr).await.unwrap();
        let total_grouped: i64 = res
            .iter()
            .map(|b| {
                let c = b.column_by_name("cnt").unwrap();
                let ia = c.as_any().downcast_ref::<Int64Array>().unwrap();
                (0..ia.len()).map(|i| ia.value(i)).sum::<i64>()
            })
            .sum();
        assert_eq!(total_grouped, 151); // ids 50..=200 -> 151 rows
    }

    // Multi-part Gzip-compressed JSONL folder table!
    let folder_uri = URI::from_local_path(&dir.path().join("compressed_jsonl_folder"));
    let folder_tbl = Table::open_folder(folder_uri.clone(), TableFormat::JsonLines).unwrap();
    let wopts = TableWriteOptions {
        target_chunk_rows: 60,
        format: FormatWriteOptions {
            compression: TableCompression::Gzip,
            ..Default::default()
        },
        ..Default::default()
    };
    let frep = folder_tbl
        .write_batches(vec![batch1, batch2], &wopts)
        .await
        .unwrap();
    assert_eq!(frep.rows_written, 200);
    assert!(frep.files_written >= 3);

    let read_back = folder_tbl
        .read_batches(&TableReadOptions::default())
        .await
        .unwrap();
    let total_rows: usize = read_back.iter().map(|b| b.num_rows()).sum();
    assert_eq!(total_rows, 200);
}

#[tokio::test]
async fn test_zip_uri_fragment_and_query_bytes_ls_glob_and_tables() {
    let dir = tempdir().unwrap();
    let zip_base = dir.path().join("warehouse.zip").to_string_lossy().to_string();

    // 1. Optimistic auto-create `.zip` by writing internal bytes via `#fragment` and `?entry=...`!
    let readme_uri = URI::parse(&format!("{zip_base}#docs/readme.txt")).unwrap();
    readme_uri
        .write_bytes(b"Yggdryl ZIP virtual archive!")
        .await
        .unwrap();
    assert!(readme_uri.exists().await.unwrap());
    assert_eq!(
        readme_uri.read_bytes().await.unwrap(),
        b"Yggdryl ZIP virtual archive!"
    );

    let cfg_uri = URI::parse(&format!(
        "{zip_base}?entry=config/settings.json&compression=zstd&level=3"
    ))
    .unwrap();
    cfg_uri.write_bytes(b"{\"threads\":8}").await.unwrap();
    assert_eq!(cfg_uri.read_bytes().await.unwrap(), b"{\"threads\":8}");

    // 2. Write a Parquet table, a CSV.GZ table, AND a multi-part JSONL.GZ folder table INSIDE the same `.zip`!
    let batch1 = sample_sales_batch(1, 50);
    let batch2 = sample_sales_batch(51, 50);

    let pq_in_zip = URI::parse(&format!("{zip_base}#tables/sales.parquet")).unwrap();
    let pq_tbl = Table::open(pq_in_zip.clone()).await.unwrap();
    pq_tbl
        .write_batches(vec![batch1.clone()], &TableWriteOptions::default())
        .await
        .unwrap();

    let csv_gz_in_zip = URI::parse(&format!("{zip_base}?entry=tables/sales.csv.gz")).unwrap();
    let csv_tbl = Table::open(csv_gz_in_zip.clone()).await.unwrap();
    csv_tbl
        .write_batches(vec![batch1.clone(), batch2.clone()], &TableWriteOptions::default())
        .await
        .unwrap();

    let folder_in_zip = URI::parse(&format!("{zip_base}#warehouse/events/")).unwrap();
    let folder_tbl = Table::open_folder(folder_in_zip.clone(), TableFormat::JsonLines).unwrap();
    let mut folder_wopts = TableWriteOptions {
        mode: WriteMode::Append,
        target_chunk_rows: 30,
        ..Default::default()
    };
    folder_wopts.format.compression = TableCompression::Gzip;
    folder_tbl
        .write_batches(vec![batch1, batch2], &folder_wopts)
        .await
        .unwrap();

    // 3. Query tables directly inside `.zip` without extracting untouched entries!
    assert_eq!(pq_tbl.count_rows().await.unwrap(), 50);
    assert_eq!(csv_tbl.count_rows().await.unwrap(), 100);
    assert_eq!(folder_tbl.count_rows().await.unwrap(), 100);

    // Ensure earlier entries were preserved intact via `ZipWriter::raw_copy_file`!
    assert_eq!(
        readme_uri.read_bytes().await.unwrap(),
        b"Yggdryl ZIP virtual archive!"
    );

    // 4. Test `ls(false)`, `ls(true)`, and `glob("**/*.gz")` directly on the `.zip#` root!
    let zip_root = URI::parse(&format!("{zip_base}#")).unwrap();
    let mut top_level = Vec::new();
    let mut st = zip_root.ls(false).await.unwrap();
    while let Some(u) = st.next().await {
        top_level.push(u.unwrap().effective_target_path());
    }
    assert!(top_level.contains(&"docs/".to_string()));
    assert!(top_level.contains(&"config/".to_string()));
    assert!(top_level.contains(&"tables/".to_string()));
    assert!(top_level.contains(&"warehouse/".to_string()));

    let mut gz_matches = Vec::new();
    let mut gst = zip_root.glob("**/*.gz").await.unwrap();
    while let Some(u) = gst.next().await {
        gz_matches.push(u.unwrap().effective_target_path());
    }
    assert!(gz_matches.contains(&"tables/sales.csv.gz".to_string()));
    assert!(
        gz_matches
            .iter()
            .any(|p| p.starts_with("warehouse/events/part-") && p.ends_with(".jsonl.gz"))
    );

    // 5. Delete an internal entry inside `.zip` and confirm removal
    assert!(cfg_uri.delete().await.unwrap());
    assert!(!cfg_uri.exists().await.unwrap());
}
