//! Isolated Domain Integration Test Suite for `yggdryl::media`
//! (`MimeType`, `BaseMediaType`, `MediaType<E, C>`, multi-part chained extension parsing,
//! `.zip#entry` & `?entry=...` archive awareness, HTTP headers, magic-byte sniffing, and `BaseURI` accessors).

use std::str::FromStr;

use yggdryl::compression::{CompressionCodec, compress_gzip};
use yggdryl::media::{BaseMediaType, MediaType, MimeType};
use yggdryl::table::TableFormat;
use yggdryl::uri::{BaseURI, URI};

#[test]
fn test_mime_type_variants_extensions_and_custom_roundtrip() {
    assert_eq!(MimeType::ApplicationVndApacheParquet.as_str(), "application/vnd.apache.parquet");
    assert_eq!(MimeType::ApplicationXNdjson.as_str(), "application/x-ndjson");
    assert_eq!(MimeType::TextCsv.as_str(), "text/csv");
    assert_eq!(MimeType::ApplicationGzip.as_str(), "application/gzip");
    assert!(MimeType::ApplicationGzip.is_compression());
    assert!(MimeType::ApplicationZstd.is_compression());
    assert!(MimeType::ApplicationXLz4.is_compression());
    assert!(MimeType::ApplicationVndApacheParquet.is_tabular());
    assert!(MimeType::TextCsv.is_text());

    assert_eq!(
        MimeType::from_extension("parquet"),
        Some(MimeType::ApplicationVndApacheParquet)
    );
    assert_eq!(
        MimeType::from_extension(".NDJSON"),
        Some(MimeType::ApplicationXNdjson)
    );
    assert_eq!(
        MimeType::from_extension("gguf"),
        Some(MimeType::ApplicationXGguf)
    );

    let custom = MimeType::from_str("application/vnd.custom-proto+json; charset=utf-8").unwrap();
    assert_eq!(
        custom,
        MimeType::Custom("application/vnd.custom-proto+json".to_string())
    );
}

#[test]
fn test_generic_media_type_multi_extension_zip_entry_and_parameterized_mapping() {
    // 1. Multi-layer chained extensions: `.jsonl.gz`, `.csv.zst`, `.tar.gz`, `.tgz`
    let mt_jsonl_gz = MediaType::from_path("warehouse/2027/events.jsonl.gz");
    assert_eq!(*mt_jsonl_gz.encoding(), MimeType::ApplicationXNdjson);
    assert_eq!(mt_jsonl_gz.compressions(), &[MimeType::ApplicationGzip]);
    assert!(mt_jsonl_gz.is_compressed());
    assert_eq!(mt_jsonl_gz.to_table_format(), Some(TableFormat::JsonLines));
    assert_eq!(mt_jsonl_gz.inner_stream_codec(), Some(CompressionCodec::Gzip));

    // Strongly-typed parameterized projection `MediaType<TableFormat, CompressionCodec>`
    let typed_table_mt: MediaType<TableFormat, CompressionCodec> =
        mt_jsonl_gz.to_table_media().expect("tabular media");
    assert_eq!(*typed_table_mt.encoding(), TableFormat::JsonLines);
    assert_eq!(typed_table_mt.compressions(), &[CompressionCodec::Gzip]);

    // Custom generic `map_encoding` & `map_compressions`
    let mapped = mt_jsonl_gz
        .clone()
        .map_encoding(|e| e.as_str().to_string())
        .map_compressions(|c| c.as_str().to_string());
    assert_eq!(mapped.encoding(), "application/x-ndjson");
    assert_eq!(mapped.compressions(), &["application/gzip".to_string()]);

    let mt_tgz = MediaType::from_path("release.tgz");
    assert_eq!(*mt_tgz.encoding(), MimeType::ApplicationXTar);
    assert_eq!(mt_tgz.compressions(), &[MimeType::ApplicationGzip]);

    // 2. Virtual `.zip#entry` & `?entry=` archive media resolution
    let mt_zip_frag = MediaType::from_path("lake.zip#fact/orders.csv.zst");
    assert_eq!(*mt_zip_frag.encoding(), MimeType::TextCsv);
    assert_eq!(
        mt_zip_frag.compressions(),
        &[MimeType::ApplicationZip, MimeType::ApplicationZstd]
    );
    assert_eq!(
        mt_zip_frag.params().get("entry").map(String::as_str),
        Some("fact/orders.csv.zst")
    );

    let mt_zip_query = MediaType::from_path("lake.zip?entry=dim/users.parquet");
    assert_eq!(
        *mt_zip_query.encoding(),
        MimeType::ApplicationVndApacheParquet
    );
    assert_eq!(mt_zip_query.compressions(), &[MimeType::ApplicationZip]);

    // 3. `extract_extensions` handles hidden dotfiles and compound suffixes properly
    assert_eq!(
        MediaType::extract_extensions("s3://bucket/dir/report.v2.csv.gz?x=1"),
        vec!["v2", "csv", "gz"]
    );
    assert!(MediaType::extract_extensions(".gitignore").is_empty());
}

#[test]
fn test_http_headers_magic_byte_sniffing_and_base_uri_accessors() {
    // 1. HTTP `Content-Type` + `Content-Encoding` header roundtrips
    let parsed_hdr = MediaType::from_headers(
        "text/csv; charset=utf-8; header=present",
        Some("gzip"),
    );
    assert_eq!(*parsed_hdr.encoding(), MimeType::TextCsv);
    assert_eq!(parsed_hdr.charset(), Some("utf-8"));
    assert_eq!(parsed_hdr.compressions(), &[MimeType::ApplicationGzip]);
    assert_eq!(
        parsed_hdr.to_content_type_header(),
        "text/csv; charset=utf-8; header=present"
    );
    assert_eq!(
        parsed_hdr.to_content_encoding_header().as_deref(),
        Some("gzip")
    );

    // 2. Magic-byte sniffing through outer Gzip compression!
    let fake_parquet_header = b"PAR1\x00\x01\x02\x03PAR1";
    let gz_parquet = compress_gzip(
        fake_parquet_header,
        &yggdryl::compression::CompressionOptions::default(),
    )
    .unwrap();
    let sniffed = MediaType::sniff(&gz_parquet, None);
    assert_eq!(
        *sniffed.encoding(),
        MimeType::ApplicationVndApacheParquet
    );
    assert_eq!(sniffed.compressions(), &[MimeType::ApplicationGzip]);

    // 3. `BaseURI` media accessors across `s3://`, `file://`, `iceberg://`, `mem://`, and `.zip#entry`
    let s3_uri = URI::parse("s3://analytics-lake/raw/clicks.jsonl.gz").unwrap();
    assert_eq!(s3_uri.mime_type(), MimeType::ApplicationXNdjson);
    assert_eq!(
        s3_uri.compression_mime_types(),
        vec![MimeType::ApplicationGzip]
    );
    assert_eq!(s3_uri.full_extensions(), vec!["jsonl", "gz"]);

    let ice_uri = URI::parse("iceberg://main/events").unwrap();
    assert_eq!(ice_uri.mime_type(), MimeType::ApplicationVndApacheIceberg);
    assert_eq!(
        ice_uri.media_type().params().get("version").map(String::as_str),
        Some("3")
    );

    let zip_uri = URI::parse("file:///tmp/bundle.zip#nested/metrics.arrow.lz4").unwrap();
    assert_eq!(zip_uri.mime_type(), MimeType::ApplicationVndApacheArrowFile);
    assert_eq!(
        zip_uri.compression_mime_types(),
        vec![MimeType::ApplicationZip, MimeType::ApplicationXLz4]
    );
}
