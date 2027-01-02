//! Rich Terminal & Agent Tabular Display Engine (`ArrowDisplay`) for Apache Arrow
//! `RecordBatch`, `&[RecordBatch]`, `Schema`, and [`BaseTable`] / [`Table`].
//!
//! Renders structured Arrow batches cleanly for both interactive terminal users (`Box`, `Markdown`,
//! `Summary`) and token-efficient LLM / inter-agent contexts (`Compact`, `JsonLines`, `Csv`, `Tsv`):
//! - Concise Arrow type badges (`i64`, `f64`, `utf8`, `bool`, `ts_ns`, `variant`, `vec<f32;64>`)
//! - Right-aligned numbers, human-readable RFC-3339 64-bit nanosecond UTC timestamps, decoded
//!   `VariantValue` JSON previews, and compact vector embedding previews
//! - Automatic column width balancing, head + tail windowing (`⋮ ... N rows omitted ...`), and
//!   live extraction of embedded Arrow `Schema` & `Field` statistics metadata (`yggdryl.stats.*`).

use std::str::FromStr;

use arrow_array::{
    Array, BinaryArray, BooleanArray, FixedSizeListArray, Float32Array, Float64Array, Int8Array,
    Int16Array, Int32Array, Int64Array, LargeBinaryArray, LargeStringArray, ListArray, RecordBatch,
    StringArray, TimestampMicrosecondArray, TimestampMillisecondArray, TimestampNanosecondArray,
    TimestampSecondArray, UInt8Array, UInt16Array, UInt32Array, UInt64Array,
};
use arrow_schema::{DataType, Field, Schema, TimeUnit};
use chrono::{SecondsFormat, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value as JsonValue, json};

use crate::error::{Error, Result};
use crate::expr::{
    ARROW_FIELD_MAX_META_KEY, ARROW_FIELD_MIN_META_KEY, ARROW_FIELD_NULL_COUNT_META_KEY,
    ARROW_STATS_BATCH_COUNT_META_KEY, ARROW_STATS_ROW_COUNT_META_KEY,
};
use crate::memory::{ARROW_VARIANT_EXT_NAME, VariantValue};
use crate::table::{BaseTable, TableReadOptions};

/// Visual rendering mode for [`ArrowDisplay`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DisplayStyle {
    /// Rich Unicode rounded-box table (`╭─┬─╮`) with concise dtype badges & right-aligned numbers.
    #[default]
    Box,
    /// GitHub-flavored Markdown table (`| col | ... |`).
    Markdown,
    /// Token-minimal single-line-header compact table tailored for LLM & `@A2A` agent prompts.
    Compact,
    /// Schema & per-column statistics card (dtype, nullable, nulls, min, max).
    Summary,
    /// Newline-delimited JSON objects (`.jsonl`).
    JsonLines,
    /// Pretty JSON array (`.json`).
    Json,
    /// Comma-separated values (`.csv`).
    Csv,
    /// Tab-separated values (`.tsv`).
    Tsv,
}

impl FromStr for DisplayStyle {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "box" | "table" | "pretty" | "unicode" => Ok(Self::Box),
            "md" | "markdown" => Ok(Self::Markdown),
            "compact" | "agent" | "a2a" | "slim" => Ok(Self::Compact),
            "summary" | "schema" | "describe" | "info" => Ok(Self::Summary),
            "jsonl" | "ndjson" | "jsonlines" | "lines" => Ok(Self::JsonLines),
            "json" => Ok(Self::Json),
            "csv" => Ok(Self::Csv),
            "tsv" | "tab" => Ok(Self::Tsv),
            other => Err(Error::Config(format!(
                "unknown DisplayStyle '{other}' (expected box, markdown, compact, summary, jsonl, json, csv, tsv)"
            ))),
        }
    }
}

/// Configuration options for [`ArrowDisplay`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DisplayOptions {
    /// Output style (`Box`, `Markdown`, `Compact`, `Summary`, `JsonLines`, `Json`, `Csv`, `Tsv`).
    pub style: DisplayStyle,
    /// Maximum rows displayed before head/tail truncation (`0` = unlimited, default: `40`).
    pub max_rows: usize,
    /// Maximum character width of any single cell before `…` truncation (default: `44`).
    pub max_col_width: usize,
    /// Target maximum total table width in characters (`0` = unlimited, default: `140`).
    pub max_table_width: usize,
    /// Show concise Arrow data type badges under/beside column names (default: `true`).
    pub show_types: bool,
    /// Show summary footer (`rows × cols`, batches, embedded stats) on `Box`/`Compact` (default: `true`).
    pub show_footer: bool,
    /// Include per-column `min`/`max`/`nulls` stats table when present in Arrow `Field` metadata.
    pub show_stats: bool,
}

impl Default for DisplayOptions {
    fn default() -> Self {
        Self {
            style: DisplayStyle::Box,
            max_rows: 40,
            max_col_width: 44,
            max_table_width: 140,
            show_types: true,
            show_footer: true,
            show_stats: false,
        }
    }
}

impl DisplayOptions {
    /// Token-minimal preset designed for inter-agent `@A2A` previews & LLM tool outputs.
    pub fn agent_compact(max_rows: usize) -> Self {
        Self {
            style: DisplayStyle::Compact,
            max_rows,
            max_col_width: 32,
            max_table_width: 120,
            show_types: true,
            show_footer: true,
            show_stats: false,
        }
    }

    pub fn with_style(mut self, style: DisplayStyle) -> Self {
        self.style = style;
        self
    }

    pub fn with_max_rows(mut self, max_rows: usize) -> Self {
        self.max_rows = max_rows;
        self
    }

    pub fn with_stats(mut self, show_stats: bool) -> Self {
        self.show_stats = show_stats;
        self
    }
}

/// Concise human-friendly Arrow type label (e.g. `i64`, `f64`, `utf8`, `ts_ns`, `variant`, `vec<f32;64>`).
pub fn concise_arrow_type_label(field: &Field) -> String {
    if field
        .metadata()
        .get("ARROW:extension:name")
        .map(|v| v == ARROW_VARIANT_EXT_NAME)
        .unwrap_or(false)
    {
        return "variant".to_string();
    }
    if crate::uuid_ext::is_arrow_uuid_field(Some(field), field.data_type()) {
        return "uuid".to_string();
    }
    concise_dtype_str(field.data_type())
}

fn concise_dtype_str(dt: &DataType) -> String {
    match dt {
        DataType::Null => "null".to_string(),
        DataType::Boolean => "bool".to_string(),
        DataType::Int8 => "i8".to_string(),
        DataType::Int16 => "i16".to_string(),
        DataType::Int32 => "i32".to_string(),
        DataType::Int64 => "i64".to_string(),
        DataType::UInt8 => "u8".to_string(),
        DataType::UInt16 => "u16".to_string(),
        DataType::UInt32 => "u32".to_string(),
        DataType::UInt64 => "u64".to_string(),
        DataType::Float16 => "f16".to_string(),
        DataType::Float32 => "f32".to_string(),
        DataType::Float64 => "f64".to_string(),
        DataType::Utf8 | DataType::Utf8View => "utf8".to_string(),
        DataType::LargeUtf8 => "utf8_lg".to_string(),
        DataType::Binary | DataType::BinaryView => "bytes".to_string(),
        DataType::LargeBinary => "bytes_lg".to_string(),
        DataType::FixedSizeBinary(n) => format!("bytes[{n}]"),
        DataType::Date32 | DataType::Date64 => "date".to_string(),
        DataType::Timestamp(TimeUnit::Nanosecond, _) => "ts_ns".to_string(),
        DataType::Timestamp(TimeUnit::Microsecond, _) => "ts_us".to_string(),
        DataType::Timestamp(TimeUnit::Millisecond, _) => "ts_ms".to_string(),
        DataType::Timestamp(TimeUnit::Second, _) => "ts_s".to_string(),
        DataType::List(f) | DataType::LargeList(f) => {
            format!("list<{}>", concise_dtype_str(f.data_type()))
        }
        DataType::FixedSizeList(f, n) => {
            format!("vec<{};{n}>", concise_dtype_str(f.data_type()))
        }
        DataType::Decimal128(p, s) | DataType::Decimal256(p, s) => format!("dec({p},{s})"),
        other => format!("{other:?}").to_ascii_lowercase(),
    }
}

fn is_right_aligned_dtype(dt: &DataType) -> bool {
    matches!(
        dt,
        DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::UInt8
            | DataType::UInt16
            | DataType::UInt32
            | DataType::UInt64
            | DataType::Float16
            | DataType::Float32
            | DataType::Float64
            | DataType::Decimal128(_, _)
            | DataType::Decimal256(_, _)
    )
}

/// Formats a single cell of an Arrow `Array` into a crisp human-readable string.
pub fn format_arrow_cell(col: &dyn Array, row: usize) -> String {
    if col.is_null(row) {
        return "NULL".to_string();
    }
    match col.data_type() {
        DataType::Boolean => col
            .as_any()
            .downcast_ref::<BooleanArray>()
            .map_or_else(|| "NULL".to_string(), |a| a.value(row).to_string()),
        DataType::Int8 => col
            .as_any()
            .downcast_ref::<Int8Array>()
            .map_or_else(|| "NULL".to_string(), |a| a.value(row).to_string()),
        DataType::Int16 => col
            .as_any()
            .downcast_ref::<Int16Array>()
            .map_or_else(|| "NULL".to_string(), |a| a.value(row).to_string()),
        DataType::Int32 => col
            .as_any()
            .downcast_ref::<Int32Array>()
            .map_or_else(|| "NULL".to_string(), |a| a.value(row).to_string()),
        DataType::Int64 => col
            .as_any()
            .downcast_ref::<Int64Array>()
            .map_or_else(|| "NULL".to_string(), |a| a.value(row).to_string()),
        DataType::UInt8 => col
            .as_any()
            .downcast_ref::<UInt8Array>()
            .map_or_else(|| "NULL".to_string(), |a| a.value(row).to_string()),
        DataType::UInt16 => col
            .as_any()
            .downcast_ref::<UInt16Array>()
            .map_or_else(|| "NULL".to_string(), |a| a.value(row).to_string()),
        DataType::UInt32 => col
            .as_any()
            .downcast_ref::<UInt32Array>()
            .map_or_else(|| "NULL".to_string(), |a| a.value(row).to_string()),
        DataType::UInt64 => col
            .as_any()
            .downcast_ref::<UInt64Array>()
            .map_or_else(|| "NULL".to_string(), |a| a.value(row).to_string()),
        DataType::Float32 => col
            .as_any()
            .downcast_ref::<Float32Array>()
            .map_or_else(|| "NULL".to_string(), |a| format_clean_float(a.value(row) as f64)),
        DataType::Float64 => col
            .as_any()
            .downcast_ref::<Float64Array>()
            .map_or_else(|| "NULL".to_string(), |a| format_clean_float(a.value(row))),
        DataType::Timestamp(TimeUnit::Nanosecond, _) => col
            .as_any()
            .downcast_ref::<TimestampNanosecondArray>()
            .map_or_else(|| "NULL".to_string(), |a| format_ts_ns(a.value(row))),
        DataType::Timestamp(TimeUnit::Microsecond, _) => col
            .as_any()
            .downcast_ref::<TimestampMicrosecondArray>()
            .map_or_else(
                || "NULL".to_string(),
                |a| format_ts_ns(a.value(row).saturating_mul(1_000)),
            ),
        DataType::Timestamp(TimeUnit::Millisecond, _) => col
            .as_any()
            .downcast_ref::<TimestampMillisecondArray>()
            .map_or_else(
                || "NULL".to_string(),
                |a| format_ts_ns(a.value(row).saturating_mul(1_000_000)),
            ),
        DataType::Timestamp(TimeUnit::Second, _) => col
            .as_any()
            .downcast_ref::<TimestampSecondArray>()
            .map_or_else(
                || "NULL".to_string(),
                |a| format_ts_ns(a.value(row).saturating_mul(1_000_000_000)),
            ),
        DataType::Utf8 => col
            .as_any()
            .downcast_ref::<StringArray>()
            .map_or_else(|| "NULL".to_string(), |a| sanitize_single_line(a.value(row))),
        DataType::LargeUtf8 => col
            .as_any()
            .downcast_ref::<LargeStringArray>()
            .map_or_else(|| "NULL".to_string(), |a| sanitize_single_line(a.value(row))),
        DataType::Binary => col.as_any().downcast_ref::<BinaryArray>().map_or_else(
            || "NULL".to_string(),
            |a| {
                let raw = a.value(row);
                if raw.starts_with(b"YVAR\x01") {
                    VariantValue::decode_binary(raw).to_json().to_string()
                } else if raw.len() <= 16 {
                    format!("0x{}", hex::encode(raw))
                } else {
                    format!("0x{}…({}B)", hex::encode(&raw[..8]), raw.len())
                }
            },
        ),
        DataType::LargeBinary => col.as_any().downcast_ref::<LargeBinaryArray>().map_or_else(
            || "NULL".to_string(),
            |a| {
                let raw = a.value(row);
                if raw.len() <= 16 {
                    format!("0x{}", hex::encode(raw))
                } else {
                    format!("0x{}…({}B)", hex::encode(&raw[..8]), raw.len())
                }
            },
        ),
        DataType::FixedSizeBinary(16) => col
            .as_any()
            .downcast_ref::<arrow_array::FixedSizeBinaryArray>()
            .map_or_else(
                || "NULL".to_string(),
                |a| {
                    crate::uuid_ext::uuid_from_bytes_flexible(a.value(row))
                        .map_or_else(|| format!("0x{}", hex::encode(a.value(row))), |u| u.to_string())
                },
            ),
        DataType::FixedSizeBinary(_) => col
            .as_any()
            .downcast_ref::<arrow_array::FixedSizeBinaryArray>()
            .map_or_else(
                || "NULL".to_string(),
                |a| {
                    let raw = a.value(row);
                    if raw.len() <= 16 {
                        format!("0x{}", hex::encode(raw))
                    } else {
                        format!("0x{}…({}B)", hex::encode(&raw[..8]), raw.len())
                    }
                },
            ),
        DataType::Struct(fields) => col
            .as_any()
            .downcast_ref::<arrow_array::StructArray>()
            .map_or_else(
                || "NULL".to_string(),
                |sa| {
                    let parts: Vec<String> = fields
                        .iter()
                        .enumerate()
                        .map(|(idx, f)| {
                            format!("{}: {}", f.name(), format_arrow_cell(sa.column(idx).as_ref(), row))
                        })
                        .collect();
                    format!("{{{}}}", parts.join(", "))
                },
            ),
        DataType::List(_) => col.as_any().downcast_ref::<ListArray>().map_or_else(
            || "NULL".to_string(),
            |a| format_sub_array_preview(a.value(row).as_ref()),
        ),
        DataType::FixedSizeList(_, _) => col
            .as_any()
            .downcast_ref::<FixedSizeListArray>()
            .map_or_else(
                || "NULL".to_string(),
                |a| format_sub_array_preview(a.value(row).as_ref()),
            ),
        _ => arrow_cast::display::array_value_to_string(col, row)
            .map(|s| sanitize_single_line(&s))
            .unwrap_or_else(|_| "?".to_string()),
    }
}

fn format_clean_float(v: f64) -> String {
    if !v.is_finite() {
        return v.to_string();
    }
    if v.fract() == 0.0 && v.abs() < 1e15 {
        format!("{v:.1}")
    } else {
        let s = format!("{v:.6}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

fn format_ts_ns(ns: i64) -> String {
    let secs = ns.div_euclid(1_000_000_000);
    let sub_ns = ns.rem_euclid(1_000_000_000) as u32;
    if let Some(dt) = Utc.timestamp_opt(secs, sub_ns).single() {
        if sub_ns == 0 {
            dt.to_rfc3339_opts(SecondsFormat::Secs, true)
        } else if sub_ns.is_multiple_of(1_000_000) {
            dt.to_rfc3339_opts(SecondsFormat::Millis, true)
        } else {
            dt.to_rfc3339_opts(SecondsFormat::Nanos, true)
        }
    } else {
        ns.to_string()
    }
}

fn format_sub_array_preview(sub: &dyn Array) -> String {
    let len = sub.len();
    let show = len.min(4);
    let mut parts = Vec::with_capacity(show + 1);
    for i in 0..show {
        parts.push(format_arrow_cell(sub, i));
    }
    if len > show {
        format!("[{}, … ({len})]", parts.join(", "))
    } else {
        format!("[{}]", parts.join(", "))
    }
}

fn sanitize_single_line(s: &str) -> String {
    if !s.contains(['\n', '\r', '\t']) {
        return s.to_string();
    }
    s.replace("\r\n", "\\n")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t")
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    if max_chars == 1 {
        return "…".to_string();
    }
    let mut out: String = s.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

fn pad_cell(s: &str, width: usize, right_align: bool) -> String {
    let len = s.chars().count();
    if len >= width {
        return s.to_string();
    }
    let pad = width - len;
    if right_align {
        format!("{}{s}", " ".repeat(pad))
    } else {
        format!("{s}{}", " ".repeat(pad))
    }
}

/// High-performance Apache Arrow display engine for `RecordBatch`, `&[RecordBatch]`, `Schema`, and [`BaseTable`].
pub struct ArrowDisplay;

impl ArrowDisplay {
    /// Renders a single `RecordBatch`.
    pub fn render_batch(batch: &RecordBatch, options: &DisplayOptions) -> String {
        Self::render_batches(std::slice::from_ref(batch), options)
    }

    /// Renders an Arrow `Schema` (including custom `Schema` & `Field` metadata).
    pub fn render_schema(schema: &Schema) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "Arrow Schema ({} column{}):\n",
            schema.fields().len(),
            if schema.fields().len() == 1 { "" } else { "s" }
        ));
        for (idx, f) in schema.fields().iter().enumerate() {
            let null_tag = if f.is_nullable() { "nullable" } else { "not null" };
            let mut line = format!(
                "  {:>2}. {:<22} {:<16} ({null_tag})",
                idx + 1,
                f.name(),
                concise_arrow_type_label(f)
            );
            if let (Some(min), Some(max)) = (
                f.metadata().get(ARROW_FIELD_MIN_META_KEY),
                f.metadata().get(ARROW_FIELD_MAX_META_KEY),
            ) {
                line.push_str(&format!("  [min={min}, max={max}]"));
            }
            out.push_str(&line);
            out.push('\n');
        }
        if !schema.metadata().is_empty() {
            let mut keys: Vec<(&String, &String)> = schema.metadata().iter().collect();
            keys.sort_by_key(|(k, _)| *k);
            out.push_str("Schema Metadata:\n");
            for (k, v) in keys {
                out.push_str(&format!("  {k}: {}\n", truncate_chars(v, 96)));
            }
        }
        out.trim_end().to_string()
    }

    /// Streams and renders any [`BaseTable`] (`Table`, `IcebergFormatTable`, `ParquetTable`, `CsvTable`, ...)
    /// cleanly using `read_opts` + `display_opts`!
    pub async fn render_table<T: BaseTable + ?Sized>(
        table: &T,
        read_opts: &TableReadOptions,
        display_opts: &DisplayOptions,
    ) -> Result<String> {
        if display_opts.style == DisplayStyle::Summary && read_opts.filter.is_none() {
            let mut probe_opts = read_opts.clone();
            if probe_opts.limit.is_none() {
                probe_opts.limit = Some(4096);
            }
            let batches = table.read_batches(&probe_opts).await?;
            if batches.is_empty() {
                if let Ok(sch) = table.schema().await {
                    return Ok(Self::render_schema(&sch));
                }
            }
            return Ok(Self::render_batches(&batches, display_opts));
        }
        let batches = table.read_batches(read_opts).await?;
        if batches.is_empty() {
            if let Ok(sch) = table.schema().await {
                return Ok(format!(
                    "(0 rows) — {}",
                    Self::render_schema(&sch).replace('\n', "\n  ")
                ));
            }
        }
        Ok(Self::render_batches(&batches, display_opts))
    }

    /// Renders a slice of `RecordBatch`es in the requested [`DisplayStyle`].
    pub fn render_batches(batches: &[RecordBatch], options: &DisplayOptions) -> String {
        if batches.is_empty() {
            return "(0 rows)".to_string();
        }
        // Use the last batch's schema so final `StreamStatsCollector` schema/field metadata is visible!
        let schema = batches.last().unwrap().schema();
        let total_rows: usize = batches.iter().map(|b| b.num_rows()).sum();

        match options.style {
            DisplayStyle::Summary => Self::render_summary(&schema, batches, total_rows),
            DisplayStyle::JsonLines => Self::render_json_lines(batches, options.max_rows),
            DisplayStyle::Json => Self::render_json_array(batches, options.max_rows),
            DisplayStyle::Csv => Self::render_delimited(batches, ',', options.max_rows),
            DisplayStyle::Tsv => Self::render_delimited(batches, '\t', options.max_rows),
            DisplayStyle::Box | DisplayStyle::Markdown | DisplayStyle::Compact => {
                Self::render_grid(&schema, batches, total_rows, options)
            }
        }
    }

    fn render_summary(schema: &Schema, batches: &[RecordBatch], total_rows: usize) -> String {
        let ncols = schema.fields().len();
        let mut out = format!(
            "Table Summary: {total_rows} row(s) × {ncols} column(s) across {} batch(es)\n",
            batches.len()
        );
        out.push_str(&format!(
            "  {:<22} {:<14} {:<10} {:>8}  {:<22} {:<22}\n",
            "Column", "Type", "Nullable", "Nulls", "Min", "Max"
        ));
        out.push_str(&format!("  {}\n", "─".repeat(104)));

        for (c_idx, field) in schema.fields().iter().enumerate() {
            let nulls: usize = field
                .metadata()
                .get(ARROW_FIELD_NULL_COUNT_META_KEY)
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or_else(|| batches.iter().map(|b| b.column(c_idx).null_count()).sum());

            let min_str = field
                .metadata()
                .get(ARROW_FIELD_MIN_META_KEY)
                .cloned()
                .unwrap_or_else(|| {
                    batches
                        .first()
                        .filter(|b| b.num_rows() > 0 && !b.column(c_idx).is_null(0))
                        .map(|b| format_arrow_cell(b.column(c_idx).as_ref(), 0))
                        .unwrap_or_else(|| "-".to_string())
                });
            let max_str = field
                .metadata()
                .get(ARROW_FIELD_MAX_META_KEY)
                .cloned()
                .unwrap_or_else(|| "-".to_string());

            out.push_str(&format!(
                "  {:<22} {:<14} {:<10} {:>8}  {:<22} {:<22}\n",
                truncate_chars(field.name(), 22),
                concise_arrow_type_label(field),
                if field.is_nullable() { "yes" } else { "no" },
                nulls,
                truncate_chars(&min_str, 22),
                truncate_chars(&max_str, 22),
            ));
        }
        out.trim_end().to_string()
    }

    fn render_grid(
        schema: &Schema,
        batches: &[RecordBatch],
        total_rows: usize,
        options: &DisplayOptions,
    ) -> String {
        let ncols = schema.fields().len();
        if ncols == 0 {
            return format!("({total_rows} rows, 0 columns)");
        }

        // Select head + tail row coordinates `(batch_idx, row_idx)` without concatenating buffers!
        let mut coords: Vec<(usize, usize)> = Vec::new();
        for (bi, b) in batches.iter().enumerate() {
            for ri in 0..b.num_rows() {
                coords.push((bi, ri));
            }
        }

        let (head_coords, omitted_rows, tail_coords) =
            if options.max_rows > 0 && coords.len() > options.max_rows {
                let head_n = options.max_rows.div_ceil(2);
                let tail_n = options.max_rows - head_n;
                let omitted = coords.len() - head_n - tail_n;
                (
                    &coords[..head_n],
                    omitted,
                    &coords[coords.len() - tail_n..],
                )
            } else {
                (&coords[..], 0usize, &[][..])
            };

        let max_cell = options.max_col_width.max(4);
        let headers: Vec<String> = schema
            .fields()
            .iter()
            .map(|f| {
                if options.style == DisplayStyle::Compact && options.show_types {
                    format!("{}:{}", f.name(), concise_arrow_type_label(f))
                } else {
                    f.name().clone()
                }
            })
            .collect();
        let type_subheaders: Vec<String> = schema
            .fields()
            .iter()
            .map(|f| concise_arrow_type_label(f))
            .collect();
        let right_align: Vec<bool> = schema
            .fields()
            .iter()
            .map(|f| is_right_aligned_dtype(f.data_type()))
            .collect();

        let format_coord_row = |&(bi, ri): &(usize, usize)| -> Vec<String> {
            let b = &batches[bi];
            (0..ncols)
                .map(|c| truncate_chars(&format_arrow_cell(b.column(c).as_ref(), ri), max_cell))
                .collect()
        };

        let mut head_rows: Vec<Vec<String>> = head_coords.iter().map(format_coord_row).collect();
        let mut tail_rows: Vec<Vec<String>> = tail_coords.iter().map(format_coord_row).collect();

        let md_headers: Vec<String> = (0..ncols)
            .map(|c| {
                if options.show_types && options.style == DisplayStyle::Markdown {
                    format!("{} (`{}`)", headers[c], type_subheaders[c])
                } else {
                    headers[c].clone()
                }
            })
            .collect();

        // Compute natural column widths
        let mut widths: Vec<usize> = (0..ncols)
            .map(|c| {
                let mut w = md_headers[c].chars().count();
                if options.show_types && options.style == DisplayStyle::Box {
                    w = w.max(type_subheaders[c].chars().count());
                }
                for r in head_rows.iter().chain(tail_rows.iter()) {
                    w = w.max(r[c].chars().count());
                }
                w.clamp(2, max_cell)
            })
            .collect();

        // Shrink widest columns proportionally if total width exceeds `max_table_width`
        if options.max_table_width > 0 && ncols > 0 {
            let border_overhead = 3 * ncols + 1;
            if options.max_table_width > border_overhead + ncols * 4 {
                let avail = options.max_table_width - border_overhead;
                while widths.iter().sum::<usize>() > avail {
                    if let Some((widest_idx, &max_w)) = widths
                        .iter()
                        .enumerate()
                        .max_by_key(|(_, w)| *w)
                    {
                        if max_w <= 6 {
                            break;
                        }
                        widths[widest_idx] -= 1;
                    } else {
                        break;
                    }
                }
                // Re-truncate cells that now exceed shrunk column widths
                for row in head_rows.iter_mut().chain(tail_rows.iter_mut()) {
                    for (c, cell) in row.iter_mut().enumerate() {
                        if cell.chars().count() > widths[c] {
                            *cell = truncate_chars(cell, widths[c]);
                        }
                    }
                }
            }
        }

        let mut out = String::new();
        match options.style {
            DisplayStyle::Markdown => {
                out.push('|');
                for c in 0..ncols {
                    let label = truncate_chars(&md_headers[c], widths[c]);
                    out.push_str(&format!(" {} |", pad_cell(&label, widths[c], false)));
                }
                out.push('\n');
                out.push('|');
                for c in 0..ncols {
                    let w = widths[c].max(3);
                    if right_align[c] {
                        out.push_str(&format!(" {}: |", "-".repeat(w - 1)));
                    } else {
                        out.push_str(&format!(" {} |", "-".repeat(w)));
                    }
                }
                out.push('\n');
                for r in &head_rows {
                    out.push('|');
                    for c in 0..ncols {
                        out.push_str(&format!(" {} |", pad_cell(&r[c], widths[c], right_align[c])));
                    }
                    out.push('\n');
                }
                if omitted_rows > 0 {
                    out.push('|');
                    for (c, &w) in widths.iter().enumerate() {
                        let txt = if c == 0 {
                            truncate_chars(&format!("… ({omitted_rows} more)"), w)
                        } else {
                            "…".to_string()
                        };
                        out.push_str(&format!(" {} |", pad_cell(&txt, w, false)));
                    }
                    out.push('\n');
                    for r in &tail_rows {
                        out.push('|');
                        for c in 0..ncols {
                            out.push_str(&format!(
                                " {} |",
                                pad_cell(&r[c], widths[c], right_align[c])
                            ));
                        }
                        out.push('\n');
                    }
                }
            }

            DisplayStyle::Compact => {
                let hdr_line: Vec<String> = (0..ncols)
                    .map(|c| pad_cell(&truncate_chars(&headers[c], widths[c]), widths[c], right_align[c]))
                    .collect();
                out.push_str(&hdr_line.join(" | "));
                out.push('\n');
                let sep_line: Vec<String> = widths.iter().map(|&w| "-".repeat(w)).collect();
                out.push_str(&sep_line.join("-+-"));
                out.push('\n');
                for r in &head_rows {
                    let cells: Vec<String> = (0..ncols)
                        .map(|c| pad_cell(&r[c], widths[c], right_align[c]))
                        .collect();
                    out.push_str(&cells.join(" | "));
                    out.push('\n');
                }
                if omitted_rows > 0 {
                    out.push_str(&format!("... ({omitted_rows} rows omitted) ...\n"));
                    for r in &tail_rows {
                        let cells: Vec<String> = (0..ncols)
                            .map(|c| pad_cell(&r[c], widths[c], right_align[c]))
                            .collect();
                        out.push_str(&cells.join(" | "));
                        out.push('\n');
                    }
                }
            }

            _ => {
                // `DisplayStyle::Box` — Unicode rounded box
                out.push_str(&draw_box_border(&widths, '╭', '┬', '╮'));
                out.push('\n');
                out.push('│');
                for c in 0..ncols {
                    let h = truncate_chars(&headers[c], widths[c]);
                    out.push_str(&format!(" {} │", pad_cell(&h, widths[c], false)));
                }
                out.push('\n');
                if options.show_types {
                    out.push('│');
                    for c in 0..ncols {
                        let t = truncate_chars(&type_subheaders[c], widths[c]);
                        out.push_str(&format!(" {} │", pad_cell(&t, widths[c], false)));
                    }
                    out.push('\n');
                }
                out.push_str(&draw_box_border(&widths, '├', '┼', '┤'));
                out.push('\n');

                if head_rows.is_empty() && tail_rows.is_empty() {
                    let inner_w = widths.iter().sum::<usize>() + 3 * ncols - 1;
                    out.push_str(&format!("│ {} │\n", pad_cell("(0 rows)", inner_w, false)));
                } else {
                    for r in &head_rows {
                        out.push('│');
                        for c in 0..ncols {
                            out.push_str(&format!(
                                " {} │",
                                pad_cell(&r[c], widths[c], right_align[c])
                            ));
                        }
                        out.push('\n');
                    }
                    if omitted_rows > 0 {
                        out.push('│');
                        for c in 0..ncols {
                            let marker = if c == 0 {
                                truncate_chars(&format!("⋮ +{omitted_rows} rows"), widths[c])
                            } else {
                                "⋮".to_string()
                            };
                            out.push_str(&format!(
                                " {} │",
                                pad_cell(&marker, widths[c], right_align[c])
                            ));
                        }
                        out.push('\n');
                        for r in &tail_rows {
                            out.push('│');
                            for c in 0..ncols {
                                out.push_str(&format!(
                                    " {} │",
                                    pad_cell(&r[c], widths[c], right_align[c])
                                ));
                            }
                            out.push('\n');
                        }
                    }
                }
                out.push_str(&draw_box_border(&widths, '╰', '┴', '╯'));
                out.push('\n');
            }
        }

        if options.show_footer {
            let meta_rows = schema
                .metadata()
                .get(ARROW_STATS_ROW_COUNT_META_KEY)
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(total_rows);
            let meta_batches = schema
                .metadata()
                .get(ARROW_STATS_BATCH_COUNT_META_KEY)
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(batches.len());
            if omitted_rows > 0 {
                out.push_str(&format!(
                    "{meta_rows} row(s) × {ncols} col(s) ({meta_batches} batch(es); showing {} head/tail rows)\n",
                    head_rows.len() + tail_rows.len()
                ));
            } else {
                out.push_str(&format!(
                    "{meta_rows} row(s) × {ncols} col(s) ({meta_batches} batch(es))\n"
                ));
            }
        }

        if options.show_stats {
            out.push('\n');
            out.push_str(&Self::render_summary(schema, batches, total_rows));
        }

        out.trim_end().to_string()
    }

    fn render_json_lines(batches: &[RecordBatch], max_rows: usize) -> String {
        let mut out = String::new();
        let mut emitted = 0usize;
        for b in batches {
            let schema = b.schema();
            for r in 0..b.num_rows() {
                if max_rows > 0 && emitted >= max_rows {
                    return out.trim_end().to_string();
                }
                let obj = batch_row_to_json(b, &schema, r);
                if let Ok(line) = serde_json::to_string(&obj) {
                    out.push_str(&line);
                    out.push('\n');
                }
                emitted += 1;
            }
        }
        out.trim_end().to_string()
    }

    fn render_json_array(batches: &[RecordBatch], max_rows: usize) -> String {
        let mut arr = Vec::new();
        for b in batches {
            let schema = b.schema();
            for r in 0..b.num_rows() {
                if max_rows > 0 && arr.len() >= max_rows {
                    return serde_json::to_string_pretty(&JsonValue::Array(arr))
                        .unwrap_or_else(|_| "[]".to_string());
                }
                arr.push(batch_row_to_json(b, &schema, r));
            }
        }
        serde_json::to_string_pretty(&JsonValue::Array(arr)).unwrap_or_else(|_| "[]".to_string())
    }

    fn render_delimited(batches: &[RecordBatch], delim: char, max_rows: usize) -> String {
        let Some(first) = batches.first() else {
            return String::new();
        };
        let schema = first.schema();
        let mut out = String::new();
        let hdr: Vec<String> = schema
            .fields()
            .iter()
            .map(|f| escape_delimited(f.name(), delim))
            .collect();
        out.push_str(&hdr.join(&delim.to_string()));
        out.push('\n');

        let mut emitted = 0usize;
        for b in batches {
            for r in 0..b.num_rows() {
                if max_rows > 0 && emitted >= max_rows {
                    return out.trim_end_matches('\n').to_string();
                }
                let row: Vec<String> = (0..b.num_columns())
                    .map(|c| {
                        if b.column(c).is_null(r) {
                            String::new()
                        } else {
                            escape_delimited(&format_arrow_cell(b.column(c).as_ref(), r), delim)
                        }
                    })
                    .collect();
                out.push_str(&row.join(&delim.to_string()));
                out.push('\n');
                emitted += 1;
            }
        }
        out.trim_end_matches('\n').to_string()
    }
}

fn draw_box_border(widths: &[usize], left: char, mid: char, right: char) -> String {
    let mut s = String::new();
    s.push(left);
    for (i, &w) in widths.iter().enumerate() {
        for _ in 0..(w + 2) {
            s.push('─');
        }
        if i + 1 < widths.len() {
            s.push(mid);
        }
    }
    s.push(right);
    s
}

fn escape_delimited(val: &str, delim: char) -> String {
    if val.contains(delim) || val.contains('"') || val.contains('\n') || val.contains('\r') {
        format!("\"{}\"", val.replace('"', "\"\""))
    } else {
        val.to_string()
    }
}

fn batch_row_to_json(batch: &RecordBatch, schema: &Schema, row: usize) -> JsonValue {
    let mut map = serde_json::Map::with_capacity(batch.num_columns());
    for (c, field) in schema.fields().iter().enumerate() {
        let col = batch.column(c);
        if col.is_null(row) {
            map.insert(field.name().clone(), JsonValue::Null);
        } else if let Some(b) = col.as_any().downcast_ref::<BooleanArray>() {
            map.insert(field.name().clone(), json!(b.value(row)));
        } else if let Some(i) = col.as_any().downcast_ref::<Int64Array>() {
            map.insert(field.name().clone(), json!(i.value(row)));
        } else if let Some(i) = col.as_any().downcast_ref::<Int32Array>() {
            map.insert(field.name().clone(), json!(i.value(row)));
        } else if let Some(f) = col.as_any().downcast_ref::<Float64Array>() {
            map.insert(field.name().clone(), json!(f.value(row)));
        } else if let Some(f) = col.as_any().downcast_ref::<Float32Array>() {
            map.insert(field.name().clone(), json!(f.value(row)));
        } else if let Some(ba) = col.as_any().downcast_ref::<BinaryArray>() {
            let raw = ba.value(row);
            if raw.starts_with(b"YVAR\x01") {
                map.insert(field.name().clone(), VariantValue::decode_binary(raw).to_json());
            } else {
                map.insert(field.name().clone(), json!(format_arrow_cell(col.as_ref(), row)));
            }
        } else {
            map.insert(field.name().clone(), json!(format_arrow_cell(col.as_ref(), row)));
        }
    }
    JsonValue::Object(map)
}
