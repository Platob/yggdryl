//! Pure-Rust OOXML Microsoft Excel (`.xlsx` / `.xlsm`) Columnar Reader & Writer.
//!
//! Operates identically on both native targets and `wasm32-wasip1` using `zip::ZipArchive` and
//! `zip::ZipWriter` (`CompressionMethod::Deflated`) with zero external C/XML dependencies:
//! - Multi-sheet workbook discovery ([`list_excel_sheets`]), reading, and non-destructive per-sheet
//!   updates via `FormatReadOptions.excel_sheet` / `FormatWriteOptions.excel_sheet`, `#SheetName`
//!   URI fragments, or `?sheet=SheetName` URI query parameters.
//! - Full OOXML reader (`xl/workbook.xml`, `xl/_rels/workbook.xml.rels`, `xl/sharedStrings.xml`
//!   plain & rich-text `<r><t>` runs, `xl/styles.xml` built-in & custom date/time `numFmts`/`cellXfs`,
//!   sparse cell references `A1`, `C1`, `AA1` -> `NULL`, `t="s"`, `t="inlineStr"`, `t="str"`,
//!   `t="b"`, `Int64`, `Float64`, and Excel 1900 serial dates -> 64-bit `Timestamp(Nanosecond, "UTC")`).
//! - Lossless `< 65 KB` embedded Apache Arrow `Schema` & `Field` metadata round-tripping via
//!   `docProps/yggdryl_arrow_schema.json` inside the `.xlsx` ZIP package!

use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::{Cursor, Read, Write};
use std::sync::Arc;

use arrow_array::builder::{
    BooleanBuilder, Float64Builder, Int64Builder, StringBuilder, TimestampNanosecondBuilder,
};
use arrow_array::{
    Array, ArrayRef, BinaryArray, BooleanArray, FixedSizeBinaryArray, FixedSizeListArray,
    Float32Array, Float64Array, Int8Array, Int16Array, Int32Array, Int64Array, LargeBinaryArray,
    LargeStringArray, ListArray, RecordBatch, RecordBatchOptions, StringArray, StructArray,
    TimestampMicrosecondArray, TimestampMillisecondArray, TimestampNanosecondArray,
    TimestampSecondArray, UInt8Array, UInt16Array, UInt32Array, UInt64Array,
};
use arrow_schema::{DataType, Field, Schema, TimeUnit};
use serde_json::{Value as JsonValue, json};
use uuid::Uuid;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use crate::compression::ZipUriSpec;
use crate::error::{Error, Result};
use crate::memory::{VariantValue, chunk_record_batch};
use crate::table::schema_ops::{
    align_existing_batch_to_schema, compact_schema_metadata_65kb,
    compact_schema_metadata_with_budget, deserialize_arrow_schema_json,
    serialize_arrow_schema_json, upgrade_schema_timestamps_to_ns,
};
use crate::uri::{BaseURI, URI};

/// Embedded `< 65 KB` Apache Arrow `Schema` JSON entry path inside Yggdryl-written `.xlsx` packages.
pub const EXCEL_EMBEDDED_ARROW_SCHEMA_PATH: &str = "docProps/yggdryl_arrow_schema.json";

/// Exact nanoseconds per 24-hour UTC day (`86_400 * 1_000_000_000`).
const NANOS_PER_DAY_I128: i128 = 86_400_000_000_000;
const NANOS_PER_DAY_F64: f64 = 86_400_000_000_000.0;

// =============================================================================
// URI Sheet Resolution & Storage URI Normalization
// =============================================================================

/// Resolves the target Excel worksheet name from explicit options, `#SheetName` URI fragment,
/// or `?sheet=SheetName` / `?worksheet=SheetName` URI query parameters.
pub fn resolve_excel_sheet_from_uri(uri: &URI, explicit_sheet: Option<&str>) -> Option<String> {
    if let Some(s) = explicit_sheet.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(s.to_string());
    }
    if !ZipUriSpec::is_zip_container_path(uri.path()) {
        if let Some(frag) = uri.fragment().map(str::trim).filter(|s| !s.is_empty()) {
            return Some(frag.to_string());
        }
    }
    for (k, v) in uri.query() {
        if matches!(k.to_ascii_lowercase().as_str(), "sheet" | "worksheet") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// Strips `#SheetName` fragments and `?sheet=...` query parameters from a physical `.xlsx` URI
/// (leaving `.zip#entry.xlsx` archive entry locators intact) so underlying storage backends
/// (`file://`, `mem://`, `s3://`, `http://`) address the `.xlsx` container file cleanly.
pub fn clean_excel_storage_uri(uri: &URI) -> URI {
    if ZipUriSpec::is_zip_container_path(uri.path()) {
        let mut cloned = uri.clone();
        let filtered_q: Vec<(String, String)> = cloned
            .query()
            .iter()
            .filter(|(k, _)| !matches!(k.to_ascii_lowercase().as_str(), "sheet" | "worksheet"))
            .cloned()
            .collect();
        if filtered_q.len() != cloned.query().len() {
            let _ = cloned.set_query(filtered_q);
        }
        return cloned;
    }

    let mut cloned = uri.clone();
    if cloned.fragment().is_some() {
        let _ = cloned.set_fragment(None);
    }
    let filtered_q: Vec<(String, String)> = cloned
        .query()
        .iter()
        .filter(|(k, _)| !matches!(k.to_ascii_lowercase().as_str(), "sheet" | "worksheet"))
        .cloned()
        .collect();
    if filtered_q.len() != cloned.query().len() {
        let _ = cloned.set_query(filtered_q);
    }
    cloned
}

// =============================================================================
// Excel 1900 Serial Date <-> 64-Bit UTC Nanosecond Timestamp Conversion
// =============================================================================

/// Converts an Excel 1900-system serial date (`days since 1899-12-30`, accounting for Excel's
/// historic 1900-02-29 leap-year bug at `serial == 60`) into 64-bit UTC nanoseconds.
pub fn excel_serial_to_timestamp_ns(serial: f64) -> Option<i64> {
    if !serial.is_finite() {
        return None;
    }
    let whole_serial = serial.floor();
    let frac = (serial - whole_serial).clamp(0.0, 1.0);
    let whole_days_unix: i128 = if whole_serial >= 61.0 {
        (whole_serial as i128) - 25_569
    } else if whole_serial >= 60.0 {
        // Serial 60 is Excel's synthetic 1900-02-29 -> map onto 1900-02-28 (`-25509` days from 1970-01-01)
        -25_509
    } else {
        (whole_serial as i128) - 25_568
    };

    // Snap IEEE-754 f64 mantissa ULP noise (~314 ns at year 2026) to nearest microsecond (1_000 ns)
    let raw_rem_ns = (frac * NANOS_PER_DAY_F64).round() as i128;
    let mut snapped_rem_ns = ((raw_rem_ns + 500) / 1_000) * 1_000;
    let mut adj_days = whole_days_unix;
    if snapped_rem_ns >= NANOS_PER_DAY_I128 {
        adj_days += 1;
        snapped_rem_ns -= NANOS_PER_DAY_I128;
    }

    let total_ns = adj_days
        .saturating_mul(NANOS_PER_DAY_I128)
        .saturating_add(snapped_rem_ns);
    i64::try_from(total_ns).ok()
}

/// Converts a 64-bit UTC nanosecond timestamp into an Excel 1900-system serial date (`f64`).
pub fn timestamp_ns_to_excel_serial(ns: i64) -> f64 {
    let whole_days_unix = (ns as i128).div_euclid(NANOS_PER_DAY_I128);
    let rem_ns = (ns as i128).rem_euclid(NANOS_PER_DAY_I128);
    let base_serial = if whole_days_unix >= -25_508 {
        whole_days_unix + 25_569
    } else {
        whole_days_unix + 25_568
    };
    (base_serial as f64) + (rem_ns as f64) / NANOS_PER_DAY_F64
}

// =============================================================================
// Public Reader & Writer Entrypoints
// =============================================================================

#[derive(Debug, Clone)]
struct WorkbookSheetEntry {
    name: String,
    zip_path: String,
}

/// Lists all worksheet names in workbook order from an `.xlsx` / `.xlsm` byte buffer.
pub fn list_excel_sheets(bytes: &[u8]) -> Result<Vec<String>> {
    let mut archive = open_excel_zip(bytes)?;
    let sheets = parse_workbook_sheets(&mut archive)?;
    Ok(sheets.into_iter().map(|s| s.name).collect())
}

/// Infers or recovers the full Apache Arrow `Schema` (including `< 65 KB` embedded `Schema` & `Field`
/// metadata from `docProps/yggdryl_arrow_schema.json` when present) for `sheet_name` (defaulting to
/// the first worksheet).
pub fn read_excel_schema(bytes: &[u8], sheet_name: Option<&str>) -> Result<Arc<Schema>> {
    let mut archive = open_excel_zip(bytes)?;
    let sheets = parse_workbook_sheets(&mut archive)?;
    let target = resolve_sheet_entry(&sheets, sheet_name)?;

    if let Some(embedded) =
        read_embedded_arrow_schema(&mut archive, &target.name, sheets.len() == 1)?
    {
        return Ok(Arc::new(upgrade_schema_timestamps_to_ns(&embedded)));
    }

    let shared_strings = parse_shared_strings(&mut archive)?;
    let date_xfs = parse_styles_date_xfs(&mut archive)?;
    let sheet_xml = read_zip_entry_utf8(&mut archive, &target.zip_path)?;
    let parsed = parse_worksheet_grid(&sheet_xml, &shared_strings, &date_xfs);
    Ok(Arc::new(infer_schema_from_grid(&parsed)))
}

/// Convenience reader decoding all batches from `sheet_name` (or the first worksheet when `None`).
pub fn decode_excel_batches(bytes: &[u8], sheet_name: Option<&str>) -> Result<Vec<RecordBatch>> {
    decode_excel_bytes_to_batches(bytes, sheet_name, 4096, None)
}

/// Decodes an `.xlsx` / `.xlsm` worksheet into Apache Arrow `RecordBatch`es with optional column
/// `projection` and `batch_size` chunking.
pub fn decode_excel_bytes_to_batches(
    bytes: &[u8],
    sheet_name: Option<&str>,
    batch_size: usize,
    projection: Option<&[usize]>,
) -> Result<Vec<RecordBatch>> {
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    let mut archive = open_excel_zip(bytes)?;
    let sheets = parse_workbook_sheets(&mut archive)?;
    let target = resolve_sheet_entry(&sheets, sheet_name)?;

    let embedded_schema_opt =
        read_embedded_arrow_schema(&mut archive, &target.name, sheets.len() == 1)?
            .map(|s| Arc::new(upgrade_schema_timestamps_to_ns(&s)));

    let shared_strings = parse_shared_strings(&mut archive)?;
    let date_xfs = parse_styles_date_xfs(&mut archive)?;
    let sheet_xml = read_zip_entry_utf8(&mut archive, &target.zip_path)?;
    let grid = parse_worksheet_grid(&sheet_xml, &shared_strings, &date_xfs);

    let inferred_schema = Arc::new(infer_schema_from_grid(&grid));
    if grid.headers.is_empty() && grid.rows.is_empty() {
        if let Some(emb) = embedded_schema_opt {
            let out_sch = match projection {
                Some(proj) => Arc::new(
                    emb.project(proj)
                        .map_err(|e| Error::Cache(format!("Excel projection failed: {e}")))?,
                ),
                None => emb,
            };
            return Ok(vec![RecordBatch::new_empty(out_sch)]);
        }
        return Ok(Vec::new());
    }

    let raw_batch = build_batch_from_grid(&grid, &inferred_schema)?;
    let full_batch = if let Some(ref emb_sch) = embedded_schema_opt {
        align_existing_batch_to_schema(&raw_batch, emb_sch)?
    } else {
        raw_batch
    };

    let projected_batch = if let Some(proj) = projection {
        if proj.iter().any(|&i| i >= full_batch.num_columns()) {
            return Err(Error::Config(
                "Excel projection index out of bounds".to_string(),
            ));
        }
        full_batch
            .project(proj)
            .map_err(|e| Error::Cache(format!("Excel RecordBatch projection failed: {e}")))?
    } else {
        full_batch
    };

    if projected_batch.num_rows() == 0 {
        return Ok(vec![projected_batch]);
    }
    Ok(chunk_record_batch(&projected_batch, batch_size.max(1)))
}

/// Convenience writer encoding `batches` into a single-sheet `.xlsx` workbook in memory.
pub fn encode_excel_batches(
    batches: &[RecordBatch],
    sheet_name: Option<&str>,
) -> Result<Vec<u8>> {
    let schema = batches
        .first()
        .map(|b| b.schema())
        .unwrap_or_else(|| Arc::new(Schema::empty()));
    encode_batches_to_excel_bytes(schema.as_ref(), batches, sheet_name, None, true)
}

struct SheetWritePayload {
    name: String,
    schema: Schema,
    batches: Vec<RecordBatch>,
}

/// Encodes Arrow `RecordBatch`es into a spec-compliant `.xlsx` OpenXML workbook:
/// - Writes `[Content_Types].xml`, `_rels/.rels`, `xl/workbook.xml`, `xl/_rels/workbook.xml.rels`,
///   `xl/styles.xml` (bold header + ISO datetime `yyyy-mm-dd hh:mm:ss.000`), `xl/sharedStrings.xml`,
///   `xl/worksheets/sheet1.xml..sheetN.xml`, and `< 65 KB` compacted `docProps/yggdryl_arrow_schema.json`.
/// - When `existing_workbook_bytes` is provided, preserves all other worksheets in the workbook while
///   replacing or appending the targeted `sheet_name`!
pub fn encode_batches_to_excel_bytes(
    schema: &Schema,
    batches: &[RecordBatch],
    sheet_name: Option<&str>,
    existing_workbook_bytes: Option<&[u8]>,
    preserve_arrow_metadata: bool,
) -> Result<Vec<u8>> {
    let target_sheet_name = sanitize_excel_sheet_name(sheet_name.unwrap_or("Sheet1"));
    let compacted_target_schema = compact_schema_metadata_65kb(schema);

    let mut all_sheets: Vec<SheetWritePayload> = Vec::new();
    let mut replaced_existing = false;

    if let Some(existing_bytes) = existing_workbook_bytes.filter(|b| !b.is_empty()) {
        if let Ok(existing_names) = list_excel_sheets(existing_bytes) {
            for ex_name in existing_names {
                if ex_name.eq_ignore_ascii_case(&target_sheet_name) {
                    all_sheets.push(SheetWritePayload {
                        name: target_sheet_name.clone(),
                        schema: compacted_target_schema.clone(),
                        batches: batches.to_vec(),
                    });
                    replaced_existing = true;
                } else {
                    let ex_sch = read_excel_schema(existing_bytes, Some(&ex_name))
                        .map(|s| compact_schema_metadata_65kb(s.as_ref()))
                        .unwrap_or_else(|_| Schema::empty());
                    let ex_batches =
                        decode_excel_bytes_to_batches(existing_bytes, Some(&ex_name), 4096, None)
                            .unwrap_or_default();
                    all_sheets.push(SheetWritePayload {
                        name: ex_name,
                        schema: ex_sch,
                        batches: ex_batches,
                    });
                }
            }
        }
    }

    if !replaced_existing {
        all_sheets.push(SheetWritePayload {
            name: target_sheet_name.clone(),
            schema: compacted_target_schema.clone(),
            batches: batches.to_vec(),
        });
    }

    let mut shared_strings = SharedStringTable::default();
    let mut worksheet_xmls: Vec<String> = Vec::with_capacity(all_sheets.len());
    for sheet in &all_sheets {
        worksheet_xmls.push(build_worksheet_xml(
            &sheet.schema,
            &sheet.batches,
            &mut shared_strings,
        ));
    }

    let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    let mut cursor = Cursor::new(Vec::with_capacity(8192));
    {
        let mut zip = ZipWriter::new(&mut cursor);

        write_zip_text(
            &mut zip,
            "[Content_Types].xml",
            &build_content_types_xml(all_sheets.len()),
            opts,
        )?;
        write_zip_text(&mut zip, "_rels/.rels", ROOT_RELS_XML, opts)?;
        write_zip_text(
            &mut zip,
            "xl/workbook.xml",
            &build_workbook_xml(&all_sheets),
            opts,
        )?;
        write_zip_text(
            &mut zip,
            "xl/_rels/workbook.xml.rels",
            &build_workbook_rels_xml(all_sheets.len()),
            opts,
        )?;
        write_zip_text(&mut zip, "xl/styles.xml", STYLES_XML, opts)?;
        write_zip_text(
            &mut zip,
            "xl/sharedStrings.xml",
            &shared_strings.to_xml(),
            opts,
        )?;

        for (idx, ws_xml) in worksheet_xmls.iter().enumerate() {
            let path = format!("xl/worksheets/sheet{}.xml", idx + 1);
            write_zip_text(&mut zip, &path, ws_xml, opts)?;
        }

        if preserve_arrow_metadata {
            let embedded_bytes =
                encode_embedded_arrow_schemas_65kb(&all_sheets, &compacted_target_schema)?;
            zip.start_file(EXCEL_EMBEDDED_ARROW_SCHEMA_PATH, opts)
                .map_err(|e| {
                    Error::Io(std::io::Error::other(format!(
                        "Excel schema start_file failed: {e}"
                    )))
                })?;
            zip.write_all(&embedded_bytes)?;
        }

        zip.finish().map_err(|e| {
            Error::Io(std::io::Error::other(format!("Excel ZIP finish failed: {e}")))
        })?;
    }

    Ok(cursor.into_inner())
}

// =============================================================================
// Embedded `< 65 KB` Arrow Schema Sidecar Inside `docProps/yggdryl_arrow_schema.json`
// =============================================================================

fn encode_embedded_arrow_schemas_65kb(
    all_sheets: &[SheetWritePayload],
    primary_schema: &Schema,
) -> Result<Vec<u8>> {
    let max_bytes = crate::http::MAX_METADATA_BYTES;
    if all_sheets.len() <= 1 {
        return serialize_arrow_schema_json(primary_schema);
    }

    let per_sheet_budget = (max_bytes / (all_sheets.len() + 1).max(2)).max(2048);
    let primary_compacted = compact_schema_metadata_with_budget(primary_schema, per_sheet_budget);
    let primary_bytes = serialize_arrow_schema_json(&primary_compacted)?;
    let mut root_val: JsonValue = serde_json::from_slice(&primary_bytes)?;

    let mut sheets_map = serde_json::Map::with_capacity(all_sheets.len());
    for s in all_sheets {
        let comp = compact_schema_metadata_with_budget(&s.schema, per_sheet_budget);
        let sb = serialize_arrow_schema_json(&comp)?;
        let sv: JsonValue = serde_json::from_slice(&sb)?;
        sheets_map.insert(s.name.clone(), sv);
    }
    if let Some(obj) = root_val.as_object_mut() {
        obj.insert("sheets".to_string(), JsonValue::Object(sheets_map));
    }

    let mut out = serde_json::to_vec(&root_val)?;
    if out.len() > max_bytes {
        // Tighten per-sheet metadata further to strictly enforce `< 65 KB` total!
        let tight_budget = (max_bytes / ((all_sheets.len() + 1) * 3).max(4)).max(1024);
        let p_tight = compact_schema_metadata_with_budget(primary_schema, tight_budget);
        let mut tight_root: JsonValue =
            serde_json::from_slice(&serialize_arrow_schema_json(&p_tight)?)?;
        let mut tight_map = serde_json::Map::with_capacity(all_sheets.len());
        for s in all_sheets {
            let c = compact_schema_metadata_with_budget(&s.schema, tight_budget);
            let sv: JsonValue = serde_json::from_slice(&serialize_arrow_schema_json(&c)?)?;
            tight_map.insert(s.name.clone(), sv);
        }
        if let Some(obj) = tight_root.as_object_mut() {
            obj.insert("sheets".to_string(), JsonValue::Object(tight_map));
        }
        out = serde_json::to_vec(&tight_root)?;
    }
    Ok(out)
}

fn read_embedded_arrow_schema(
    archive: &mut ZipArchive<Cursor<&[u8]>>,
    target_sheet_name: &str,
    is_single_sheet_workbook: bool,
) -> Result<Option<Schema>> {
    let Ok(mut zf) = archive.by_name(EXCEL_EMBEDDED_ARROW_SCHEMA_PATH) else {
        return Ok(None);
    };
    let mut raw = Vec::with_capacity(zf.size().min(128 * 1024) as usize);
    zf.read_to_end(&mut raw)?;
    drop(zf);
    if raw.is_empty() {
        return Ok(None);
    }

    if let Ok(val) = serde_json::from_slice::<JsonValue>(&raw) {
        if let Some(sheets_obj) = val.get("sheets").and_then(JsonValue::as_object) {
            if let Some(exact) = sheets_obj.get(target_sheet_name) {
                let bytes = serde_json::to_vec(exact)?;
                return deserialize_arrow_schema_json(&bytes).map(Some);
            }
            for (k, v) in sheets_obj {
                if k.eq_ignore_ascii_case(target_sheet_name) {
                    let bytes = serde_json::to_vec(v)?;
                    return deserialize_arrow_schema_json(&bytes).map(Some);
                }
            }
            return Ok(None);
        }
    }

    if is_single_sheet_workbook {
        return Ok(deserialize_arrow_schema_json(&raw).ok());
    }
    Ok(None)
}

// =============================================================================
// OOXML ZIP Package & XML Writers
// =============================================================================

const ROOT_RELS_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#;

const STYLES_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <numFmts count="1">
    <numFmt numFmtId="164" formatCode="yyyy-mm-dd hh:mm:ss.000"/>
  </numFmts>
  <fonts count="2">
    <font><sz val="11"/><name val="Calibri"/></font>
    <font><b/><sz val="11"/><name val="Calibri"/></font>
  </fonts>
  <fills count="2">
    <fill><patternFill patternType="none"/></fill>
    <fill><patternFill patternType="gray125"/></fill>
  </fills>
  <borders count="1">
    <border><left/><right/><top/><bottom/><diagonal/></border>
  </borders>
  <cellStyleXfs count="1">
    <xf numFmtId="0" fontId="0" fillId="0" borderId="0"/>
  </cellStyleXfs>
  <cellXfs count="3">
    <xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/>
    <xf numFmtId="0" fontId="1" fillId="0" borderId="0" xfId="0" applyFont="1"/>
    <xf numFmtId="164" fontId="0" fillId="0" borderId="0" xfId="0" applyNumberFormat="1"/>
  </cellXfs>
</styleSheet>"#;

#[derive(Default)]
struct SharedStringTable {
    strings: Vec<String>,
    index: HashMap<String, usize>,
    total_refs: usize,
}

impl SharedStringTable {
    fn intern(&mut self, s: &str) -> usize {
        self.total_refs += 1;
        if let Some(&idx) = self.index.get(s) {
            return idx;
        }
        let idx = self.strings.len();
        let owned = s.to_string();
        self.strings.push(owned.clone());
        self.index.insert(owned, idx);
        idx
    }

    fn to_xml(&self) -> String {
        let mut out = String::with_capacity(256 + self.strings.len() * 32);
        let _ = write!(
            out,
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="{}" uniqueCount="{}">"#,
            self.total_refs,
            self.strings.len()
        );
        for s in &self.strings {
            let preserve = s.starts_with(char::is_whitespace)
                || s.ends_with(char::is_whitespace)
                || s.contains(['\n', '\r', '\t']);
            if preserve {
                out.push_str("<si><t xml:space=\"preserve\">");
            } else {
                out.push_str("<si><t>");
            }
            push_xml_escaped(&mut out, s);
            out.push_str("</t></si>");
        }
        out.push_str("</sst>");
        out
    }
}

fn sanitize_excel_sheet_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "Sheet1".to_string();
    }
    let cleaned: String = trimmed
        .chars()
        .map(|c| {
            if matches!(c, '\\' | '/' | '?' | '*' | '[' | ']' | ':') {
                '_'
            } else {
                c
            }
        })
        .take(31)
        .collect();
    if cleaned.is_empty() {
        "Sheet1".to_string()
    } else {
        cleaned
    }
}

fn build_content_types_xml(num_sheets: usize) -> String {
    let mut out = String::from(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Default Extension="json" ContentType="application/json"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/>
  <Override PartName="/xl/sharedStrings.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sharedStrings+xml"/>"#,
    );
    for i in 1..=num_sheets {
        let _ = write!(
            out,
            "\n  <Override PartName=\"/xl/worksheets/sheet{i}.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml\"/>"
        );
    }
    out.push_str("\n</Types>");
    out
}

fn build_workbook_xml(sheets: &[SheetWritePayload]) -> String {
    let mut out = String::from(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets>"#,
    );
    for (idx, sheet) in sheets.iter().enumerate() {
        let sheet_id = idx + 1;
        out.push_str("\n    <sheet name=\"");
        push_xml_escaped(&mut out, &sheet.name);
        let _ = write!(out, "\" sheetId=\"{sheet_id}\" r:id=\"rId{sheet_id}\"/>");
    }
    out.push_str("\n  </sheets>\n</workbook>");
    out
}

fn build_workbook_rels_xml(num_sheets: usize) -> String {
    let mut out = String::from(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">"#,
    );
    for i in 1..=num_sheets {
        let _ = write!(
            out,
            "\n  <Relationship Id=\"rId{i}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet\" Target=\"worksheets/sheet{i}.xml\"/>"
        );
    }
    out.push_str(
        r#"
  <Relationship Id="rIdStyles" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>
  <Relationship Id="rIdSharedStrings" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings" Target="sharedStrings.xml"/>
</Relationships>"#,
    );
    out
}

fn col_index_to_letters(mut col_idx: usize) -> String {
    let mut chars = Vec::with_capacity(3);
    loop {
        let rem = col_idx % 26;
        chars.push((b'A' + rem as u8) as char);
        if col_idx < 26 {
            break;
        }
        col_idx = (col_idx / 26) - 1;
    }
    chars.reverse();
    chars.into_iter().collect()
}

fn col_letters_to_index(cell_ref: &str) -> Option<usize> {
    let mut acc: usize = 0;
    let mut saw_letter = false;
    for b in cell_ref.bytes() {
        if b.is_ascii_alphabetic() {
            saw_letter = true;
            let digit = (b.to_ascii_uppercase() - b'A') as usize + 1;
            acc = acc.saturating_mul(26).saturating_add(digit);
        } else {
            break;
        }
    }
    saw_letter.then(|| acc.saturating_sub(1))
}

fn build_worksheet_xml(
    schema: &Schema,
    batches: &[RecordBatch],
    sst: &mut SharedStringTable,
) -> String {
    let ncols = schema.fields().len();
    let total_data_rows: usize = batches.iter().map(RecordBatch::num_rows).sum();
    let col_letters: Vec<String> = (0..ncols).map(col_index_to_letters).collect();

    let mut out = String::with_capacity(512 + (total_data_rows + 1) * ncols.max(1) * 28);
    out.push_str(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>"#,
    );

    // Row 1: Bold header cells (`s="1"`)
    if ncols > 0 {
        out.push_str("\n    <row r=\"1\">");
        for (c_idx, field) in schema.fields().iter().enumerate() {
            let s_idx = sst.intern(field.name());
            let _ = write!(
                out,
                "<c r=\"{}1\" t=\"s\" s=\"1\"><v>{s_idx}</v></c>",
                col_letters[c_idx]
            );
        }
        out.push_str("</row>");
    }

    // Data rows `2..`
    let mut excel_row_num: usize = 2;
    for batch in batches {
        let nrows = batch.num_rows();
        let bcols = batch.num_columns().min(ncols);
        for r in 0..nrows {
            let _ = write!(out, "\n    <row r=\"{excel_row_num}\">");
            for (c_idx, col_let) in col_letters.iter().enumerate().take(bcols) {
                let col = batch.column(c_idx);
                if col.is_null(r) {
                    // Omit NULL cell -> sparse OOXML cell reference!
                    continue;
                }
                write_arrow_cell_xml(&mut out, col.as_ref(), r, col_let, excel_row_num, sst);
            }
            out.push_str("</row>");
            excel_row_num += 1;
        }
    }

    out.push_str("\n  </sheetData>\n</worksheet>");
    out
}

fn write_arrow_cell_xml(
    out: &mut String,
    col: &dyn Array,
    r: usize,
    col_let: &str,
    row_num: usize,
    sst: &mut SharedStringTable,
) {
    match col.data_type() {
        DataType::Boolean => {
            if let Some(a) = col.as_any().downcast_ref::<BooleanArray>() {
                let bit = u8::from(a.value(r));
                let _ = write!(out, "<c r=\"{col_let}{row_num}\" t=\"b\"><v>{bit}</v></c>");
            }
        }
        DataType::Int8 => {
            if let Some(a) = col.as_any().downcast_ref::<Int8Array>() {
                let _ = write!(out, "<c r=\"{col_let}{row_num}\"><v>{}</v></c>", a.value(r));
            }
        }
        DataType::Int16 => {
            if let Some(a) = col.as_any().downcast_ref::<Int16Array>() {
                let _ = write!(out, "<c r=\"{col_let}{row_num}\"><v>{}</v></c>", a.value(r));
            }
        }
        DataType::Int32 => {
            if let Some(a) = col.as_any().downcast_ref::<Int32Array>() {
                let _ = write!(out, "<c r=\"{col_let}{row_num}\"><v>{}</v></c>", a.value(r));
            }
        }
        DataType::Int64 => {
            if let Some(a) = col.as_any().downcast_ref::<Int64Array>() {
                let _ = write!(out, "<c r=\"{col_let}{row_num}\"><v>{}</v></c>", a.value(r));
            }
        }
        DataType::UInt8 => {
            if let Some(a) = col.as_any().downcast_ref::<UInt8Array>() {
                let _ = write!(out, "<c r=\"{col_let}{row_num}\"><v>{}</v></c>", a.value(r));
            }
        }
        DataType::UInt16 => {
            if let Some(a) = col.as_any().downcast_ref::<UInt16Array>() {
                let _ = write!(out, "<c r=\"{col_let}{row_num}\"><v>{}</v></c>", a.value(r));
            }
        }
        DataType::UInt32 => {
            if let Some(a) = col.as_any().downcast_ref::<UInt32Array>() {
                let _ = write!(out, "<c r=\"{col_let}{row_num}\"><v>{}</v></c>", a.value(r));
            }
        }
        DataType::UInt64 => {
            if let Some(a) = col.as_any().downcast_ref::<UInt64Array>() {
                let _ = write!(out, "<c r=\"{col_let}{row_num}\"><v>{}</v></c>", a.value(r));
            }
        }
        DataType::Float32 => {
            if let Some(a) = col.as_any().downcast_ref::<Float32Array>() {
                let v = a.value(r);
                if v.is_finite() {
                    let _ = write!(out, "<c r=\"{col_let}{row_num}\"><v>{v}</v></c>");
                }
            }
        }
        DataType::Float64 => {
            if let Some(a) = col.as_any().downcast_ref::<Float64Array>() {
                let v = a.value(r);
                if v.is_finite() {
                    let _ = write!(out, "<c r=\"{col_let}{row_num}\"><v>{v}</v></c>");
                }
            }
        }
        DataType::Timestamp(TimeUnit::Nanosecond, _) => {
            if let Some(a) = col.as_any().downcast_ref::<TimestampNanosecondArray>() {
                let serial = timestamp_ns_to_excel_serial(a.value(r));
                let _ = write!(out, "<c r=\"{col_let}{row_num}\" s=\"2\"><v>{serial}</v></c>");
            }
        }
        DataType::Timestamp(TimeUnit::Microsecond, _) => {
            if let Some(a) = col.as_any().downcast_ref::<TimestampMicrosecondArray>() {
                let serial = timestamp_ns_to_excel_serial(a.value(r).saturating_mul(1_000));
                let _ = write!(out, "<c r=\"{col_let}{row_num}\" s=\"2\"><v>{serial}</v></c>");
            }
        }
        DataType::Timestamp(TimeUnit::Millisecond, _) => {
            if let Some(a) = col.as_any().downcast_ref::<TimestampMillisecondArray>() {
                let serial = timestamp_ns_to_excel_serial(a.value(r).saturating_mul(1_000_000));
                let _ = write!(out, "<c r=\"{col_let}{row_num}\" s=\"2\"><v>{serial}</v></c>");
            }
        }
        DataType::Timestamp(TimeUnit::Second, _) => {
            if let Some(a) = col.as_any().downcast_ref::<TimestampSecondArray>() {
                let serial =
                    timestamp_ns_to_excel_serial(a.value(r).saturating_mul(1_000_000_000));
                let _ = write!(out, "<c r=\"{col_let}{row_num}\" s=\"2\"><v>{serial}</v></c>");
            }
        }
        DataType::Utf8 => {
            if let Some(a) = col.as_any().downcast_ref::<StringArray>() {
                let s_idx = sst.intern(a.value(r));
                let _ = write!(out, "<c r=\"{col_let}{row_num}\" t=\"s\"><v>{s_idx}</v></c>");
            }
        }
        DataType::LargeUtf8 => {
            if let Some(a) = col.as_any().downcast_ref::<LargeStringArray>() {
                let s_idx = sst.intern(a.value(r));
                let _ = write!(out, "<c r=\"{col_let}{row_num}\" t=\"s\"><v>{s_idx}</v></c>");
            }
        }
        _ => {
            let formatted = complex_arrow_cell_to_string(col, r);
            let s_idx = sst.intern(&formatted);
            let _ = write!(out, "<c r=\"{col_let}{row_num}\" t=\"s\"><v>{s_idx}</v></c>");
        }
    }
}

fn complex_arrow_cell_to_string(col: &dyn Array, r: usize) -> String {
    match array_cell_to_json(col, r) {
        JsonValue::String(s) => s,
        other => other.to_string(),
    }
}

fn array_cell_to_json(col: &dyn Array, r: usize) -> JsonValue {
    if col.is_null(r) {
        return JsonValue::Null;
    }
    match col.data_type() {
        DataType::Boolean => col
            .as_any()
            .downcast_ref::<BooleanArray>()
            .map_or(JsonValue::Null, |a| json!(a.value(r))),
        DataType::Int8 => col
            .as_any()
            .downcast_ref::<Int8Array>()
            .map_or(JsonValue::Null, |a| json!(a.value(r))),
        DataType::Int16 => col
            .as_any()
            .downcast_ref::<Int16Array>()
            .map_or(JsonValue::Null, |a| json!(a.value(r))),
        DataType::Int32 => col
            .as_any()
            .downcast_ref::<Int32Array>()
            .map_or(JsonValue::Null, |a| json!(a.value(r))),
        DataType::Int64 => col
            .as_any()
            .downcast_ref::<Int64Array>()
            .map_or(JsonValue::Null, |a| json!(a.value(r))),
        DataType::UInt8 => col
            .as_any()
            .downcast_ref::<UInt8Array>()
            .map_or(JsonValue::Null, |a| json!(a.value(r))),
        DataType::UInt16 => col
            .as_any()
            .downcast_ref::<UInt16Array>()
            .map_or(JsonValue::Null, |a| json!(a.value(r))),
        DataType::UInt32 => col
            .as_any()
            .downcast_ref::<UInt32Array>()
            .map_or(JsonValue::Null, |a| json!(a.value(r))),
        DataType::UInt64 => col
            .as_any()
            .downcast_ref::<UInt64Array>()
            .map_or(JsonValue::Null, |a| json!(a.value(r))),
        DataType::Float32 => col
            .as_any()
            .downcast_ref::<Float32Array>()
            .map_or(JsonValue::Null, |a| json!(a.value(r))),
        DataType::Float64 => col
            .as_any()
            .downcast_ref::<Float64Array>()
            .map_or(JsonValue::Null, |a| json!(a.value(r))),
        DataType::Utf8 => col
            .as_any()
            .downcast_ref::<StringArray>()
            .map_or(JsonValue::Null, |a| json!(a.value(r))),
        DataType::LargeUtf8 => col
            .as_any()
            .downcast_ref::<LargeStringArray>()
            .map_or(JsonValue::Null, |a| json!(a.value(r))),
        DataType::FixedSizeBinary(16) => col
            .as_any()
            .downcast_ref::<FixedSizeBinaryArray>()
            .map_or(JsonValue::Null, |a| {
                Uuid::from_slice(a.value(r))
                    .map(|u| json!(u.to_string()))
                    .unwrap_or_else(|_| json!(format!("hex:{}", hex::encode(a.value(r)))))
            }),
        DataType::FixedSizeBinary(_) => col
            .as_any()
            .downcast_ref::<FixedSizeBinaryArray>()
            .map_or(JsonValue::Null, |a| {
                json!(format!("hex:{}", hex::encode(a.value(r))))
            }),
        DataType::Binary => col.as_any().downcast_ref::<BinaryArray>().map_or(
            JsonValue::Null,
            |a| {
                let raw = a.value(r);
                if raw.starts_with(b"YVAR\x01") {
                    VariantValue::decode_binary(raw).to_json()
                } else {
                    json!(format!("hex:{}", hex::encode(raw)))
                }
            },
        ),
        DataType::LargeBinary => col
            .as_any()
            .downcast_ref::<LargeBinaryArray>()
            .map_or(JsonValue::Null, |a| {
                json!(format!("hex:{}", hex::encode(a.value(r))))
            }),
        DataType::Struct(sub_fields) => col
            .as_any()
            .downcast_ref::<StructArray>()
            .map_or(JsonValue::Null, |sa| {
                let mut map = serde_json::Map::with_capacity(sub_fields.len());
                for (i, sf) in sub_fields.iter().enumerate() {
                    map.insert(sf.name().clone(), array_cell_to_json(sa.column(i).as_ref(), r));
                }
                JsonValue::Object(map)
            }),
        DataType::List(_) => col
            .as_any()
            .downcast_ref::<ListArray>()
            .map_or(JsonValue::Null, |a| {
                let sub = a.value(r);
                JsonValue::Array((0..sub.len()).map(|i| array_cell_to_json(sub.as_ref(), i)).collect())
            }),
        DataType::FixedSizeList(_, _) => col
            .as_any()
            .downcast_ref::<FixedSizeListArray>()
            .map_or(JsonValue::Null, |a| {
                let sub = a.value(r);
                JsonValue::Array((0..sub.len()).map(|i| array_cell_to_json(sub.as_ref(), i)).collect())
            }),
        _ => JsonValue::Null,
    }
}

fn write_zip_text<W: Write + std::io::Seek>(
    zip: &mut ZipWriter<W>,
    path: &str,
    xml: &str,
    opts: SimpleFileOptions,
) -> Result<()> {
    zip.start_file(path, opts).map_err(|e| {
        Error::Io(std::io::Error::other(format!(
            "Excel ZIP start_file('{path}') failed: {e}"
        )))
    })?;
    zip.write_all(xml.as_bytes())?;
    Ok(())
}

fn push_xml_escaped(out: &mut String, s: &str) {
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c if (c as u32) < 0x20 && !matches!(c, '\t' | '\n' | '\r') => {}
            c => out.push(c),
        }
    }
}

// =============================================================================
// Pure-Rust Zero-Dependency OOXML Reader & Lightweight XML Scanner
// =============================================================================

fn open_excel_zip(bytes: &[u8]) -> Result<ZipArchive<Cursor<&[u8]>>> {
    ZipArchive::new(Cursor::new(bytes)).map_err(|e| {
        Error::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("invalid Excel .xlsx ZIP archive: {e}"),
        ))
    })
}

fn read_zip_entry_utf8(archive: &mut ZipArchive<Cursor<&[u8]>>, entry_path: &str) -> Result<String> {
    let clean = entry_path.trim_start_matches('/');
    if let Ok(mut zf) = archive.by_name(clean) {
        let mut raw = Vec::with_capacity(zf.size().min(64 * 1024 * 1024) as usize);
        zf.read_to_end(&mut raw)?;
        return Ok(crate::media::decode_bytes_to_utf8_string(raw, Some("utf-8")));
    }
    for i in 0..archive.len() {
        let mut zf = archive.by_index(i).map_err(|e| {
            Error::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("Excel ZIP entry read error at {i}: {e}"),
            ))
        })?;
        if zf
            .name()
            .trim_start_matches('/')
            .eq_ignore_ascii_case(clean)
        {
            let mut raw = Vec::with_capacity(zf.size().min(64 * 1024 * 1024) as usize);
            zf.read_to_end(&mut raw)?;
            return Ok(crate::media::decode_bytes_to_utf8_string(raw, Some("utf-8")));
        }
    }
    Err(Error::Io(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        format!("OOXML entry '{clean}' not found in Excel archive"),
    )))
}

#[derive(Debug)]
enum XmlEvent<'a> {
    Open {
        local_name: &'a str,
        attrs_raw: &'a str,
        self_closing: bool,
    },
    Close {
        local_name: &'a str,
    },
    Text(&'a str),
}

struct XmlScanner<'a> {
    src: &'a str,
    pos: usize,
}

impl<'a> XmlScanner<'a> {
    fn new(src: &'a str) -> Self {
        let stripped = src.strip_prefix('\u{FEFF}').unwrap_or(src);
        Self {
            src: stripped,
            pos: 0,
        }
    }

    fn next_event(&mut self) -> Option<XmlEvent<'a>> {
        let bytes = self.src.as_bytes();
        let len = bytes.len();
        while self.pos < len {
            if bytes[self.pos] == b'<' {
                let rest = &self.src[self.pos..];
                if rest.starts_with("<!--") {
                    if let Some(end) = rest.find("-->") {
                        self.pos += end + 3;
                        continue;
                    }
                    self.pos = len;
                    return None;
                }
                if let Some(body) = rest.strip_prefix("<![CDATA[") {
                    if let Some(end) = body.find("]]>") {
                        let text = &body[..end];
                        self.pos += 9 + end + 3;
                        return Some(XmlEvent::Text(text));
                    }
                    self.pos = len;
                    return None;
                }
                if rest.starts_with("<?") || rest.starts_with("<!") {
                    if let Some(end) = find_tag_close_gt(rest) {
                        self.pos += end + 1;
                        continue;
                    }
                    self.pos = len;
                    return None;
                }

                let close_gt = find_tag_close_gt(rest)?;
                let inside = rest[1..close_gt].trim();
                self.pos += close_gt + 1;

                if let Some(after_slash) = inside.strip_prefix('/') {
                    let tag = after_slash.trim();
                    let local = strip_xml_ns(tag);
                    return Some(XmlEvent::Close { local_name: local });
                }

                let self_closing = inside.ends_with('/');
                let core = if self_closing {
                    inside[..inside.len() - 1].trim_end()
                } else {
                    inside
                };
                let split_idx = core
                    .find(char::is_whitespace)
                    .unwrap_or(core.len());
                let raw_tag = &core[..split_idx];
                let attrs_raw = core[split_idx..].trim();
                return Some(XmlEvent::Open {
                    local_name: strip_xml_ns(raw_tag),
                    attrs_raw,
                    self_closing,
                });
            } else {
                let start = self.pos;
                if let Some(rel_lt) = self.src[start..].find('<') {
                    self.pos = start + rel_lt;
                } else {
                    self.pos = len;
                }
                return Some(XmlEvent::Text(&self.src[start..self.pos]));
            }
        }
        None
    }
}

fn find_tag_close_gt(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut in_quote: Option<u8> = None;
    for (i, &b) in bytes.iter().enumerate().skip(1) {
        if let Some(q) = in_quote {
            if b == q {
                in_quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            in_quote = Some(b);
        } else if b == b'>' {
            return Some(i);
        }
    }
    None
}

#[inline]
fn strip_xml_ns(tag: &str) -> &str {
    tag.rsplit_once(':').map_or(tag, |(_, local)| local)
}

fn extract_xml_attr(attrs_raw: &str, want_key: &str) -> Option<String> {
    let bytes = attrs_raw.as_bytes();
    let n = bytes.len();
    let mut i = 0usize;
    while i < n {
        while i < n && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= n {
            break;
        }
        let k_start = i;
        while i < n && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' {
            i += 1;
        }
        let raw_key = &attrs_raw[k_start..i];
        while i < n && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= n || bytes[i] != b'=' {
            continue;
        }
        i += 1;
        while i < n && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= n {
            break;
        }
        let quote = bytes[i];
        let val = if quote == b'"' || quote == b'\'' {
            i += 1;
            let v_start = i;
            while i < n && bytes[i] != quote {
                i += 1;
            }
            let slice = &attrs_raw[v_start..i];
            if i < n {
                i += 1;
            }
            slice
        } else {
            let v_start = i;
            while i < n && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            &attrs_raw[v_start..i]
        };

        let local_key = strip_xml_ns(raw_key);
        if raw_key.eq_ignore_ascii_case(want_key) || local_key.eq_ignore_ascii_case(want_key) {
            return Some(unescape_xml(val));
        }
    }
    None
}

fn unescape_xml(raw: &str) -> String {
    if !raw.contains('&') {
        return raw.to_string();
    }
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(amp_idx) = rest.find('&') {
        out.push_str(&rest[..amp_idx]);
        let after_amp = &rest[amp_idx + 1..];
        if let Some(semi_idx) = after_amp.find(';') {
            let entity = &after_amp[..semi_idx];
            match entity {
                "amp" => out.push('&'),
                "lt" => out.push('<'),
                "gt" => out.push('>'),
                "quot" => out.push('"'),
                "apos" => out.push('\''),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    if let Ok(code) = u32::from_str_radix(&entity[2..], 16) {
                        if let Some(ch) = char::from_u32(code) {
                            out.push(ch);
                        }
                    }
                }
                _ if entity.starts_with('#') => {
                    if let Ok(code) = entity[1..].parse::<u32>() {
                        if let Some(ch) = char::from_u32(code) {
                            out.push(ch);
                        }
                    }
                }
                other => {
                    out.push('&');
                    out.push_str(other);
                    out.push(';');
                }
            }
            rest = &after_amp[semi_idx + 1..];
        } else {
            out.push('&');
            rest = after_amp;
        }
    }
    out.push_str(rest);
    out
}

fn normalize_ooxml_rel_target(raw_target: &str) -> String {
    let forward = raw_target.trim().replace('\\', "/");
    if let Some(abs) = forward.strip_prefix('/') {
        return abs.to_string();
    }
    let mut stack = vec!["xl"];
    for seg in forward.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                let _ = stack.pop();
            }
            other => stack.push(other),
        }
    }
    stack.join("/")
}

fn parse_workbook_sheets(
    archive: &mut ZipArchive<Cursor<&[u8]>>,
) -> Result<Vec<WorkbookSheetEntry>> {
    let mut rel_map: HashMap<String, String> = HashMap::new();
    if let Ok(rels_xml) = read_zip_entry_utf8(archive, "xl/_rels/workbook.xml.rels") {
        let mut scanner = XmlScanner::new(&rels_xml);
        while let Some(ev) = scanner.next_event() {
            if let XmlEvent::Open {
                local_name,
                attrs_raw,
                ..
            } = ev
            {
                if local_name.eq_ignore_ascii_case("Relationship") {
                    if let (Some(id), Some(target)) = (
                        extract_xml_attr(attrs_raw, "Id"),
                        extract_xml_attr(attrs_raw, "Target"),
                    ) {
                        rel_map.insert(id, normalize_ooxml_rel_target(&target));
                    }
                }
            }
        }
    }

    let wb_xml = read_zip_entry_utf8(archive, "xl/workbook.xml")?;
    let mut sheets = Vec::new();
    let mut scanner = XmlScanner::new(&wb_xml);
    while let Some(ev) = scanner.next_event() {
        if let XmlEvent::Open {
            local_name,
            attrs_raw,
            ..
        } = ev
        {
            if local_name.eq_ignore_ascii_case("sheet") {
                let idx_1 = sheets.len() + 1;
                let name = extract_xml_attr(attrs_raw, "name")
                    .unwrap_or_else(|| format!("Sheet{idx_1}"));
                let rid = extract_xml_attr(attrs_raw, "r:id")
                    .or_else(|| extract_xml_attr(attrs_raw, "id"));
                let zip_path = rid
                    .and_then(|r| rel_map.get(&r).cloned())
                    .unwrap_or_else(|| format!("xl/worksheets/sheet{idx_1}.xml"));
                sheets.push(WorkbookSheetEntry { name, zip_path });
            }
        }
    }

    if sheets.is_empty() {
        return Err(Error::Config(
            "Excel workbook contains zero worksheets".to_string(),
        ));
    }
    Ok(sheets)
}

fn resolve_sheet_entry<'a>(
    sheets: &'a [WorkbookSheetEntry],
    requested: Option<&str>,
) -> Result<&'a WorkbookSheetEntry> {
    let Some(want) = requested.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(&sheets[0]);
    };
    if let Some(exact) = sheets.iter().find(|s| s.name == want) {
        return Ok(exact);
    }
    if let Some(ci) = sheets.iter().find(|s| s.name.eq_ignore_ascii_case(want)) {
        return Ok(ci);
    }
    Err(Error::Io(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        format!(
            "worksheet '{want}' not found in Excel workbook (available: [{}])",
            sheets
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    )))
}

fn parse_shared_strings(archive: &mut ZipArchive<Cursor<&[u8]>>) -> Result<Vec<String>> {
    let Ok(sst_xml) = read_zip_entry_utf8(archive, "xl/sharedStrings.xml") else {
        return Ok(Vec::new());
    };
    let mut strings = Vec::new();
    let mut scanner = XmlScanner::new(&sst_xml);
    let mut in_si = false;
    let mut in_t = false;
    let mut rph_depth: usize = 0;
    let mut cur_buf = String::new();

    while let Some(ev) = scanner.next_event() {
        match ev {
            XmlEvent::Open {
                local_name,
                self_closing,
                ..
            } => {
                if local_name == "si" {
                    cur_buf.clear();
                    if self_closing {
                        strings.push(String::new());
                    } else {
                        in_si = true;
                    }
                } else if in_si && (local_name == "rPh" || local_name == "phoneticPr") {
                    if !self_closing {
                        rph_depth += 1;
                    }
                } else if in_si && rph_depth == 0 && local_name == "t" && !self_closing {
                    in_t = true;
                }
            }
            XmlEvent::Text(txt) => {
                if in_si && in_t && rph_depth == 0 {
                    cur_buf.push_str(&unescape_xml(txt));
                }
            }
            XmlEvent::Close { local_name } => {
                if local_name == "t" {
                    in_t = false;
                } else if in_si && (local_name == "rPh" || local_name == "phoneticPr") {
                    rph_depth = rph_depth.saturating_sub(1);
                } else if local_name == "si" && in_si {
                    strings.push(std::mem::take(&mut cur_buf));
                    in_si = false;
                    in_t = false;
                    rph_depth = 0;
                }
            }
        }
    }
    Ok(strings)
}

fn is_builtin_excel_date_numfmt(id: u32) -> bool {
    matches!(id, 14..=22 | 27..=36 | 45..=47 | 50..=58)
}

fn is_custom_excel_date_format_code(raw_code: &str) -> bool {
    // Strip quoted literals `"..."`, `\x` escapes, and locale/color bracket prefixes `[$...]`, `[Red]`
    let mut cleaned = String::with_capacity(raw_code.len());
    let chars: Vec<char> = raw_code.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        match chars[i] {
            '"' => {
                i += 1;
                while i < chars.len() && chars[i] != '"' {
                    i += 1;
                }
                i += 1;
            }
            '\\' => {
                i += 2;
            }
            '[' => {
                let start = i + 1;
                i += 1;
                while i < chars.len() && chars[i] != ']' {
                    i += 1;
                }
                let inner = chars[start..i.min(chars.len())]
                    .iter()
                    .collect::<String>()
                    .to_ascii_lowercase();
                // Keep elapsed-time tokens `[h]`, `[hh]`, `[m]`, `[mm]`, `[s]`, `[ss]`
                if matches!(inner.as_str(), "h" | "hh" | "m" | "mm" | "s" | "ss") {
                    cleaned.push_str(&inner);
                }
                i += 1;
            }
            c => {
                cleaned.push(c.to_ascii_lowercase());
                i += 1;
            }
        }
    }

    // Take primary positive format section before `;`
    let primary = cleaned.split(';').next().unwrap_or(&cleaned);
    // Strip fractional-second placeholders (`ss.0`, `ss.00`, `ss.000`, `s.000`) before checking `#`/`0`!
    let mut without_subsec = String::with_capacity(primary.len());
    let pbytes = primary.as_bytes();
    let mut p = 0usize;
    while p < pbytes.len() {
        if p >= 1
            && pbytes[p - 1] == b's'
            && pbytes[p] == b'.'
            && p + 1 < pbytes.len()
            && pbytes[p + 1] == b'0'
        {
            p += 1;
            while p < pbytes.len() && pbytes[p] == b'0' {
                p += 1;
            }
            continue;
        }
        without_subsec.push(pbytes[p] as char);
        p += 1;
    }

    if without_subsec.contains('#') || without_subsec.contains('0') {
        return false;
    }

    without_subsec.contains("yy")
        || without_subsec.contains("mm")
        || without_subsec.contains("dd")
        || without_subsec.contains("hh")
        || without_subsec.contains("ss")
        || without_subsec.contains("am/pm")
        || (without_subsec.contains('y') && without_subsec.contains('d'))
}

fn parse_styles_date_xfs(archive: &mut ZipArchive<Cursor<&[u8]>>) -> Result<Vec<bool>> {
    let Ok(styles_xml) = read_zip_entry_utf8(archive, "xl/styles.xml") else {
        return Ok(Vec::new());
    };

    let mut custom_date_fmts: HashMap<u32, bool> = HashMap::new();
    let mut xf_is_date: Vec<bool> = Vec::new();
    let mut in_cell_xfs = false;

    let mut scanner = XmlScanner::new(&styles_xml);
    while let Some(ev) = scanner.next_event() {
        match ev {
            XmlEvent::Open {
                local_name,
                attrs_raw,
                self_closing,
            } => {
                if local_name == "numFmt" {
                    if let (Some(id_str), Some(code)) = (
                        extract_xml_attr(attrs_raw, "numFmtId"),
                        extract_xml_attr(attrs_raw, "formatCode"),
                    ) {
                        if let Ok(id) = id_str.parse::<u32>() {
                            custom_date_fmts.insert(id, is_custom_excel_date_format_code(&code));
                        }
                    }
                } else if local_name == "cellXfs" && !self_closing {
                    in_cell_xfs = true;
                } else if in_cell_xfs && local_name == "xf" {
                    let fmt_id = extract_xml_attr(attrs_raw, "numFmtId")
                        .and_then(|s| s.parse::<u32>().ok())
                        .unwrap_or(0);
                    let is_date = is_builtin_excel_date_numfmt(fmt_id)
                        || custom_date_fmts.get(&fmt_id).copied().unwrap_or(false);
                    xf_is_date.push(is_date);
                }
            }
            XmlEvent::Close { local_name } => {
                if local_name == "cellXfs" {
                    in_cell_xfs = false;
                }
            }
            XmlEvent::Text(_) => {}
        }
    }
    Ok(xf_is_date)
}

#[derive(Debug, Clone)]
enum ParsedCell {
    Empty,
    Bool(bool),
    Number { f: f64, i: Option<i64> },
    TimestampNs(i64),
    Str(String),
}

impl ParsedCell {
    fn as_header_string(&self) -> Option<String> {
        match self {
            Self::Empty => None,
            Self::Str(s) => {
                let t = s.trim();
                (!t.is_empty()).then(|| s.clone())
            }
            Self::Bool(b) => Some(b.to_string()),
            Self::Number { f, i } => Some(i.map_or_else(|| f.to_string(), |iv| iv.to_string())),
            Self::TimestampNs(ns) => Some(ns.to_string()),
        }
    }

    fn to_string_lossy(&self) -> Option<String> {
        match self {
            Self::Empty => None,
            Self::Str(s) => Some(s.clone()),
            Self::Bool(b) => Some(b.to_string()),
            Self::Number { f, i } => Some(i.map_or_else(|| f.to_string(), |iv| iv.to_string())),
            Self::TimestampNs(ns) => Some(ns.to_string()),
        }
    }
}

struct ParsedWorksheetGrid {
    headers: Vec<String>,
    rows: Vec<Vec<ParsedCell>>,
}

fn parse_worksheet_grid(
    sheet_xml: &str,
    shared_strings: &[String],
    date_xfs: &[bool],
) -> ParsedWorksheetGrid {
    let mut raw_rows: Vec<Vec<ParsedCell>> = Vec::new();
    let mut max_cols: usize = 0;

    let mut scanner = XmlScanner::new(sheet_xml);
    let mut in_sheet_data = false;
    let mut in_row = false;
    let mut cur_row: Vec<ParsedCell> = Vec::new();
    let mut next_col_idx: usize = 0;

    let mut in_cell = false;
    let mut cell_col_idx: usize = 0;
    let mut cell_type = String::new();
    let mut cell_style_idx: Option<usize> = None;
    let mut in_v = false;
    let mut in_is = false;
    let mut in_is_t = false;
    let mut cell_v_buf = String::new();
    let mut cell_is_buf = String::new();
    let mut saw_is_t = false;

    while let Some(ev) = scanner.next_event() {
        match ev {
            XmlEvent::Open {
                local_name,
                attrs_raw,
                self_closing,
            } => {
                if local_name == "sheetData" {
                    if !self_closing {
                        in_sheet_data = true;
                    }
                } else if in_sheet_data && local_name == "row" {
                    cur_row.clear();
                    next_col_idx = 0;
                    if self_closing {
                        raw_rows.push(Vec::new());
                    } else {
                        in_row = true;
                    }
                } else if in_row && local_name == "c" {
                    let resolved_col = extract_xml_attr(attrs_raw, "r")
                        .and_then(|r| col_letters_to_index(&r))
                        .unwrap_or(next_col_idx);
                    cell_col_idx = resolved_col;
                    next_col_idx = resolved_col + 1;
                    cell_type = extract_xml_attr(attrs_raw, "t").unwrap_or_default();
                    cell_style_idx =
                        extract_xml_attr(attrs_raw, "s").and_then(|s| s.parse::<usize>().ok());
                    cell_v_buf.clear();
                    cell_is_buf.clear();
                    saw_is_t = false;
                    if self_closing {
                        if cur_row.len() <= cell_col_idx {
                            cur_row.resize(cell_col_idx + 1, ParsedCell::Empty);
                        }
                    } else {
                        in_cell = true;
                    }
                } else if in_cell && local_name == "v" && !self_closing {
                    in_v = true;
                } else if in_cell && local_name == "is" && !self_closing {
                    in_is = true;
                } else if in_is && local_name == "t" {
                    saw_is_t = true;
                    if !self_closing {
                        in_is_t = true;
                    }
                }
            }
            XmlEvent::Text(txt) => {
                if in_cell && in_v {
                    cell_v_buf.push_str(&unescape_xml(txt));
                } else if in_cell && in_is && in_is_t {
                    cell_is_buf.push_str(&unescape_xml(txt));
                }
            }
            XmlEvent::Close { local_name } => {
                if local_name == "v" {
                    in_v = false;
                } else if local_name == "t" && in_is {
                    in_is_t = false;
                } else if local_name == "is" {
                    in_is = false;
                    in_is_t = false;
                } else if local_name == "c" && in_cell {
                    let parsed = decode_parsed_cell(
                        &cell_type,
                        cell_style_idx,
                        &cell_v_buf,
                        &cell_is_buf,
                        saw_is_t,
                        shared_strings,
                        date_xfs,
                    );
                    if cur_row.len() <= cell_col_idx {
                        cur_row.resize(cell_col_idx + 1, ParsedCell::Empty);
                    }
                    cur_row[cell_col_idx] = parsed;
                    in_cell = false;
                    in_v = false;
                    in_is = false;
                    in_is_t = false;
                } else if local_name == "row" && in_row {
                    max_cols = max_cols.max(cur_row.len());
                    raw_rows.push(std::mem::take(&mut cur_row));
                    in_row = false;
                } else if local_name == "sheetData" {
                    in_sheet_data = false;
                }
            }
        }
    }

    if raw_rows.is_empty() || max_cols == 0 {
        return ParsedWorksheetGrid {
            headers: Vec::new(),
            rows: Vec::new(),
        };
    }

    let first_row = &raw_rows[0];
    let mut headers = Vec::with_capacity(max_cols);
    let mut seen_names: HashMap<String, usize> = HashMap::new();
    for c_idx in 0..max_cols {
        let base_name = first_row
            .get(c_idx)
            .and_then(ParsedCell::as_header_string)
            .unwrap_or_else(|| format!("column_{}", c_idx + 1));
        let entry = seen_names.entry(base_name.clone()).or_insert(0);
        let unique = if *entry == 0 {
            base_name
        } else {
            format!("{base_name}_{}", *entry)
        };
        *entry += 1;
        headers.push(unique);
    }

    let mut data_rows = Vec::with_capacity(raw_rows.len().saturating_sub(1));
    for mut r in raw_rows.into_iter().skip(1) {
        if r.len() < max_cols {
            r.resize(max_cols, ParsedCell::Empty);
        }
        data_rows.push(r);
    }

    ParsedWorksheetGrid {
        headers,
        rows: data_rows,
    }
}

fn decode_parsed_cell(
    cell_type: &str,
    style_idx: Option<usize>,
    v_buf: &str,
    is_buf: &str,
    saw_is_t: bool,
    shared_strings: &[String],
    date_xfs: &[bool],
) -> ParsedCell {
    match cell_type {
        "s" => {
            let Ok(idx) = v_buf.trim().parse::<usize>() else {
                return ParsedCell::Empty;
            };
            shared_strings
                .get(idx)
                .cloned()
                .map_or(ParsedCell::Empty, ParsedCell::Str)
        }
        "inlineStr" => {
            if saw_is_t || !is_buf.is_empty() {
                ParsedCell::Str(is_buf.to_string())
            } else if !v_buf.is_empty() {
                ParsedCell::Str(v_buf.to_string())
            } else {
                ParsedCell::Empty
            }
        }
        "str" => ParsedCell::Str(v_buf.to_string()),
        "b" => {
            let trimmed = v_buf.trim();
            if trimmed.is_empty() {
                ParsedCell::Empty
            } else {
                ParsedCell::Bool(trimmed == "1" || trimmed.eq_ignore_ascii_case("true"))
            }
        }
        "e" => ParsedCell::Empty,
        _ => {
            let trimmed = v_buf.trim();
            if trimmed.is_empty() {
                return ParsedCell::Empty;
            }
            let is_date_styled = style_idx
                .and_then(|idx| date_xfs.get(idx).copied())
                .unwrap_or(false);
            if let Ok(f_val) = trimmed.parse::<f64>() {
                if is_date_styled {
                    if let Some(ns) = excel_serial_to_timestamp_ns(f_val) {
                        return ParsedCell::TimestampNs(ns);
                    }
                }
                let exact_i64 = if !trimmed.contains(['.', 'e', 'E']) {
                    trimmed.parse::<i64>().ok()
                } else if f_val.fract() == 0.0
                    && f_val >= (i64::MIN as f64)
                    && f_val < (i64::MAX as f64)
                {
                    Some(f_val as i64)
                } else {
                    None
                };
                ParsedCell::Number {
                    f: f_val,
                    i: exact_i64,
                }
            } else {
                ParsedCell::Str(v_buf.to_string())
            }
        }
    }
}

fn infer_schema_from_grid(grid: &ParsedWorksheetGrid) -> Schema {
    let ncols = grid.headers.len();
    let mut fields = Vec::with_capacity(ncols);

    for (c_idx, col_name) in grid.headers.iter().enumerate() {
        let mut saw_any = false;
        let mut all_bool = true;
        let mut all_ts = true;
        let mut all_num = true;
        let mut all_int = true;

        for row in &grid.rows {
            match &row[c_idx] {
                ParsedCell::Empty => {}
                ParsedCell::Bool(_) => {
                    saw_any = true;
                    all_ts = false;
                    all_num = false;
                    all_int = false;
                }
                ParsedCell::TimestampNs(_) => {
                    saw_any = true;
                    all_bool = false;
                    all_num = false;
                    all_int = false;
                }
                ParsedCell::Number { i, .. } => {
                    saw_any = true;
                    all_bool = false;
                    all_ts = false;
                    if i.is_none() {
                        all_int = false;
                    }
                }
                ParsedCell::Str(_) => {
                    saw_any = true;
                    all_bool = false;
                    all_ts = false;
                    all_num = false;
                    all_int = false;
                }
            }
        }

        let dt = if !saw_any {
            DataType::Utf8
        } else if all_bool {
            DataType::Boolean
        } else if all_ts {
            DataType::Timestamp(TimeUnit::Nanosecond, Some("UTC".into()))
        } else if all_num && all_int {
            DataType::Int64
        } else if all_num {
            DataType::Float64
        } else {
            DataType::Utf8
        };

        fields.push(Field::new(col_name, dt, true));
    }

    Schema::new(fields)
}

fn build_batch_from_grid(
    grid: &ParsedWorksheetGrid,
    schema: &Arc<Schema>,
) -> Result<RecordBatch> {
    let nrows = grid.rows.len();
    let mut cols: Vec<ArrayRef> = Vec::with_capacity(schema.fields().len());

    for (c_idx, field) in schema.fields().iter().enumerate() {
        let arr: ArrayRef = match field.data_type() {
            DataType::Boolean => {
                let mut b = BooleanBuilder::with_capacity(nrows);
                for row in &grid.rows {
                    match &row[c_idx] {
                        ParsedCell::Bool(v) => b.append_value(*v),
                        ParsedCell::Number { f, .. } => b.append_value(*f != 0.0),
                        _ => b.append_null(),
                    }
                }
                Arc::new(b.finish())
            }
            DataType::Int64 => {
                let mut b = Int64Builder::with_capacity(nrows);
                for row in &grid.rows {
                    match &row[c_idx] {
                        ParsedCell::Number { i: Some(v), .. } => b.append_value(*v),
                        ParsedCell::Number { f, .. } => b.append_value(*f as i64),
                        _ => b.append_null(),
                    }
                }
                Arc::new(b.finish())
            }
            DataType::Float64 => {
                let mut b = Float64Builder::with_capacity(nrows);
                for row in &grid.rows {
                    match &row[c_idx] {
                        ParsedCell::Number { f, .. } => b.append_value(*f),
                        _ => b.append_null(),
                    }
                }
                Arc::new(b.finish())
            }
            DataType::Timestamp(TimeUnit::Nanosecond, tz) => {
                let mut b = TimestampNanosecondBuilder::with_capacity(nrows)
                    .with_timezone(tz.clone().unwrap_or_else(|| "UTC".into()));
                for row in &grid.rows {
                    match &row[c_idx] {
                        ParsedCell::TimestampNs(ns) => b.append_value(*ns),
                        ParsedCell::Number { f, .. } => match excel_serial_to_timestamp_ns(*f) {
                            Some(ns) => b.append_value(ns),
                            None => b.append_null(),
                        },
                        _ => b.append_null(),
                    }
                }
                Arc::new(b.finish())
            }
            _ => {
                let mut b = StringBuilder::with_capacity(nrows, nrows * 16);
                for row in &grid.rows {
                    match row[c_idx].to_string_lossy() {
                        Some(s) => b.append_value(s),
                        None => b.append_null(),
                    }
                }
                Arc::new(b.finish())
            }
        };
        cols.push(arr);
    }

    let mut opts = RecordBatchOptions::new();
    opts = opts.with_row_count(Some(nrows));
    RecordBatch::try_new_with_options(Arc::clone(schema), cols, &opts)
        .map_err(|e| Error::Cache(format!("Excel RecordBatch build failed: {e}")))
}
