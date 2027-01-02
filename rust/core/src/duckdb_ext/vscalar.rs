//! Vectorized Apache Arrow Scalar Functions (`VArrowScalar`) for the `yggdryl` DuckDB Extension:
//! - [`YggdrylUriCanonicalScalar`] (`yggdryl_uri_canonical(uri)`)
//! - [`YggdrylUriSchemeScalar`] (`yggdryl_uri_scheme(uri)`)
//! - [`YggdrylUriExtScalar`] (`yggdryl_uri_ext(uri)`)
//! - [`YggdrylVariantGetScalar`] (`yggdryl_variant_get(blob_or_json, path)`)
//! - [`YggdrylNowNsScalar`] (`yggdryl_now_ns()` -> 64-bit `TIMESTAMP_NS`).

use std::sync::Arc;

use arrow_array::{
    Array, BinaryArray, LargeStringArray, RecordBatch, StringArray, TimestampNanosecondArray,
};
use arrow_schema::DataType;
use duckdb::core::{DataChunkHandle, LogicalTypeHandle, LogicalTypeId};
use duckdb::vscalar::arrow::{ArrowFunctionSignature, VArrowScalar};
use duckdb::vscalar::{ScalarFunctionSignature, VScalar};
use duckdb::vtab::arrow::{WritableVector, write_arrow_array_to_vector};

use crate::compression::strip_compression_extension;
use crate::iceberg::monotonic_now_ns;
use crate::memory::VariantValue;
use crate::uri::{BaseURI, URI};

fn extract_utf8_at(col: &dyn Array, i: usize) -> Option<&str> {
    if col.is_null(i) {
        return None;
    }
    if let Some(s) = col.as_any().downcast_ref::<StringArray>() {
        Some(s.value(i))
    } else if let Some(ls) = col.as_any().downcast_ref::<LargeStringArray>() {
        Some(ls.value(i))
    } else {
        None
    }
}

/// `yggdryl_uri_canonical(uri)` -> canonically normalized Yggdryl `URI` string.
pub struct YggdrylUriCanonicalScalar;

impl VArrowScalar for YggdrylUriCanonicalScalar {
    type State = ();

    fn signatures() -> Vec<ArrowFunctionSignature> {
        vec![ArrowFunctionSignature::exact(
            vec![DataType::Utf8],
            DataType::Utf8,
        )]
    }

    fn invoke(
        _state: &Self::State,
        input: RecordBatch,
    ) -> Result<Arc<dyn Array>, Box<dyn std::error::Error>> {
        let col = input.column(0);
        let out: Vec<Option<String>> = (0..input.num_rows())
            .map(|i| {
                let raw = extract_utf8_at(col.as_ref(), i)?;
                Some(
                    URI::parse(raw)
                        .map(|u| u.to_string())
                        .unwrap_or_else(|_| raw.to_string()),
                )
            })
            .collect();
        Ok(Arc::new(StringArray::from(out)))
    }
}

/// `yggdryl_uri_scheme(uri)` -> canonical Yggdryl scheme string (`file`, `s3`, `mem`, `iceberg`, `https`, `hf`, ...).
pub struct YggdrylUriSchemeScalar;

impl VArrowScalar for YggdrylUriSchemeScalar {
    type State = ();

    fn signatures() -> Vec<ArrowFunctionSignature> {
        vec![ArrowFunctionSignature::exact(
            vec![DataType::Utf8],
            DataType::Utf8,
        )]
    }

    fn invoke(
        _state: &Self::State,
        input: RecordBatch,
    ) -> Result<Arc<dyn Array>, Box<dyn std::error::Error>> {
        let col = input.column(0);
        let out: Vec<Option<String>> = (0..input.num_rows())
            .map(|i| {
                let raw = extract_utf8_at(col.as_ref(), i)?;
                URI::parse(raw).ok().map(|u| u.scheme().to_string())
            })
            .collect();
        Ok(Arc::new(StringArray::from(out)))
    }
}

/// `yggdryl_uri_ext(uri)` -> effective inner format extension (stripping `.gz`/`.zst` and resolving `.zip#entry`!).
pub struct YggdrylUriExtScalar;

impl VArrowScalar for YggdrylUriExtScalar {
    type State = ();

    fn signatures() -> Vec<ArrowFunctionSignature> {
        vec![ArrowFunctionSignature::exact(
            vec![DataType::Utf8],
            DataType::Utf8,
        )]
    }

    fn invoke(
        _state: &Self::State,
        input: RecordBatch,
    ) -> Result<Arc<dyn Array>, Box<dyn std::error::Error>> {
        let col = input.column(0);
        let out: Vec<Option<String>> = (0..input.num_rows())
            .map(|i| {
                let raw = extract_utf8_at(col.as_ref(), i)?;
                let eff = URI::parse(raw)
                    .map(|u| u.effective_target_path())
                    .unwrap_or_else(|_| raw.to_string());
                let (stripped, _) = strip_compression_extension(&eff);
                let base = stripped.rsplit('/').next().unwrap_or(stripped);
                base.rsplit_once('.').map(|(_, ext)| ext.to_ascii_lowercase())
            })
            .collect();
        Ok(Arc::new(StringArray::from(out)))
    }
}

/// `yggdryl_variant_get(blob_or_varchar, dot_path)` -> extracts field from `YVAR\x01` `VariantValue` `BLOB` or JSON `VARCHAR`!
pub struct YggdrylVariantGetScalar;

impl VArrowScalar for YggdrylVariantGetScalar {
    type State = ();

    fn signatures() -> Vec<ArrowFunctionSignature> {
        vec![
            ArrowFunctionSignature::exact(vec![DataType::Binary, DataType::Utf8], DataType::Utf8),
            ArrowFunctionSignature::exact(vec![DataType::Utf8, DataType::Utf8], DataType::Utf8),
        ]
    }

    fn invoke(
        _state: &Self::State,
        input: RecordBatch,
    ) -> Result<Arc<dyn Array>, Box<dyn std::error::Error>> {
        let val_col = input.column(0);
        let path_col = input.column(1);
        let nrows = input.num_rows();

        let mut out: Vec<Option<String>> = Vec::with_capacity(nrows);
        for i in 0..nrows {
            let Some(raw_path) = extract_utf8_at(path_col.as_ref(), i) else {
                out.push(None);
                continue;
            };
            let clean_path = raw_path.trim().trim_start_matches("$.");
            if val_col.is_null(i) {
                out.push(None);
                continue;
            }

            let json_root: Option<serde_json::Value> =
                if let Some(ba) = val_col.as_any().downcast_ref::<BinaryArray>() {
                    let bytes = ba.value(i);
                    if bytes.starts_with(b"YVAR\x01") {
                        Some(VariantValue::decode_binary(bytes).to_json())
                    } else {
                        serde_json::from_slice(bytes).ok()
                    }
                } else if let Some(s) = extract_utf8_at(val_col.as_ref(), i) {
                    serde_json::from_str(s).ok()
                } else {
                    None
                };

            let extracted = json_root.and_then(|root| resolve_json_dot_path(&root, clean_path));
            out.push(extracted);
        }

        Ok(Arc::new(StringArray::from(out)))
    }
}

fn resolve_json_dot_path(root: &serde_json::Value, path: &str) -> Option<String> {
    let mut cur = root;
    if !path.is_empty() {
        for seg in path.split('.') {
            if seg.is_empty() {
                continue;
            }
            cur = match cur {
                serde_json::Value::Object(map) => map.get(seg)?,
                serde_json::Value::Array(arr) => {
                    let idx = seg.parse::<usize>().ok()?;
                    arr.get(idx)?
                }
                _ => return None,
            };
        }
    }
    match cur {
        serde_json::Value::Null => None,
        serde_json::Value::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    }
}

/// `yggdryl_now_ns()` -> monotonic 64-bit UTC nanosecond `TIMESTAMP_NS`.
///
/// Implemented directly against [`VScalar`] (rather than `VArrowScalar`) because 0-argument
/// scalar functions receive a 0-column `DataChunkHandle` where `input.len()` carries the batch
/// row count without requiring a dummy input column, while also honoring `volatile() -> true`!
pub struct YggdrylNowNsScalar;

impl VScalar for YggdrylNowNsScalar {
    type State = ();

    fn volatile() -> bool {
        true
    }

    fn signatures() -> Vec<ScalarFunctionSignature> {
        vec![ScalarFunctionSignature::exact(
            Vec::new(),
            LogicalTypeHandle::from(LogicalTypeId::TimestampNs),
        )]
    }

    fn invoke(
        _state: &Self::State,
        input: &mut DataChunkHandle,
        output: &mut dyn WritableVector,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let nrows = input.len();
        let vals: Vec<i64> = (0..nrows).map(|_| monotonic_now_ns()).collect();
        let arr: Arc<dyn Array> = Arc::new(TimestampNanosecondArray::from(vals));
        write_arrow_array_to_vector(&arr, output)
    }
}

/// `yggdryl_media_type(uri)` -> canonical `MediaType<MimeType, MimeType>` string
/// (e.g. `"application/x-ndjson+gzip"`, `"application/vnd.apache.parquet"`, `"text/csv+zstd"`).
pub struct YggdrylMediaTypeScalar;

impl VArrowScalar for YggdrylMediaTypeScalar {
    type State = ();

    fn signatures() -> Vec<ArrowFunctionSignature> {
        vec![ArrowFunctionSignature::exact(
            vec![DataType::Utf8],
            DataType::Utf8,
        )]
    }

    fn invoke(
        _state: &Self::State,
        input: RecordBatch,
    ) -> Result<Arc<dyn Array>, Box<dyn std::error::Error>> {
        let col = input.column(0);
        let out: Vec<Option<String>> = (0..input.num_rows())
            .map(|i| {
                let raw = extract_utf8_at(col.as_ref(), i)?;
                let mt = URI::parse(raw)
                    .map(|u| u.media_type())
                    .unwrap_or_else(|_| crate::media::MediaType::from_path(raw));
                Some(mt.to_string())
            })
            .collect();
        Ok(Arc::new(StringArray::from(out)))
    }
}

/// `yggdryl_uuid_v7()` -> monotonic 64-bit nanosecond time-ordered RFC 9562 UUIDv7 `VARCHAR`.
pub struct YggdrylUuidV7Scalar;

impl VScalar for YggdrylUuidV7Scalar {
    type State = ();

    fn volatile() -> bool {
        true
    }

    fn signatures() -> Vec<ScalarFunctionSignature> {
        vec![ScalarFunctionSignature::exact(
            Vec::new(),
            LogicalTypeHandle::from(LogicalTypeId::Varchar),
        )]
    }

    fn invoke(
        _state: &Self::State,
        input: &mut DataChunkHandle,
        output: &mut dyn WritableVector,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let nrows = input.len();
        let vals: Vec<String> = (0..nrows)
            .map(|_| crate::uuid_ext::uuid_v7_now().to_string())
            .collect();
        let arr: Arc<dyn Array> = Arc::new(StringArray::from(vals));
        write_arrow_array_to_vector(&arr, output)
    }
}

