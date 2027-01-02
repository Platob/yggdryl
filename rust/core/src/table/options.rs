//! Generic & Format-Specialized Options, Write Modes, Reports, and Format Detection
//! for `BaseTable` and `Table`.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

use crate::error::{Error, Result};
use crate::expr::Expression;
use crate::uri::{BaseURI, Scheme, URI};

/// Supported structured table storage backends & wire formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TableFormat {
    /// Standardized Apache Arrow IPC File (`.arrow`, `.ipc`) or multi-part Arrow IPC folder.
    ArrowIpc,
    /// Apache Iceberg Format Version 3 (`format-version: 3`) hourly-partitioned table.
    Iceberg,
    /// Auto-spilling DRAM + OS `mmap`-backed memory table (`DramTable` over `DramPool`).
    Dram,
    /// Apache Parquet columnar file (`.parquet`, `.pq`) or multi-part Parquet folder.
    Parquet,
    /// JSON array-of-objects file (`.json`) or multi-part JSON folder.
    Json,
    /// Newline-delimited JSON Lines file (`.jsonl`, `.ndjson`) or multi-part JSONL folder.
    JsonLines,
    /// Comma-separated values file (`.csv`) or multi-part CSV folder.
    Csv,
    /// Tab-separated values file (`.tsv`) or multi-part TSV folder.
    Tsv,
    /// Apache Avro Object Container File (`Obj\x01`, `.avro`) or multi-part Avro folder.
    Avro,
    /// Microsoft Excel OpenXML Workbook (`.xlsx`, `.xlsm`) or multi-part Excel folder.
    Excel,
}

impl TableFormat {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ArrowIpc => "arrow_ipc",
            Self::Iceberg => "iceberg",
            Self::Dram => "dram",
            Self::Parquet => "parquet",
            Self::Json => "json",
            Self::JsonLines => "jsonlines",
            Self::Csv => "csv",
            Self::Tsv => "tsv",
            Self::Avro => "avro",
            Self::Excel => "excel",
        }
    }

    /// Canonical data part file extension used when writing part files into a folder-backed table.
    pub const fn file_extension(self) -> &'static str {
        match self {
            Self::ArrowIpc | Self::Iceberg | Self::Dram => "arrow",
            Self::Parquet => "parquet",
            Self::Json => "json",
            Self::JsonLines => "jsonl",
            Self::Csv => "csv",
            Self::Tsv => "tsv",
            Self::Avro => "avro",
            Self::Excel => "xlsx",
        }
    }

    /// Returns `true` if `filename` matches a recognized data file extension for this format
    /// (including outer compression suffixes like `.csv.gz`, `.jsonl.zst`, `.tsv.lz4`, etc.).
    pub fn matches_filename(self, filename: &str) -> bool {
        let trimmed = filename.trim_end_matches('/');
        let base_only = trimmed.rsplit('/').next().unwrap_or(trimmed);
        if base_only.is_empty() || base_only.starts_with('.') || base_only.starts_with('_') {
            return false;
        }
        let (stripped, _) = crate::compression::strip_compression_extension(base_only);
        let lower = stripped.to_ascii_lowercase();
        match self {
            Self::ArrowIpc | Self::Dram => {
                lower.ends_with(".arrow") || lower.ends_with(".ipc") || lower.ends_with(".feather")
            }
            Self::Iceberg => lower.ends_with(".arrow"),
            Self::Parquet => lower.ends_with(".parquet") || lower.ends_with(".pq"),
            Self::Json => lower.ends_with(".json"),
            Self::JsonLines => lower.ends_with(".jsonl") || lower.ends_with(".ndjson"),
            Self::Csv => lower.ends_with(".csv"),
            Self::Tsv => lower.ends_with(".tsv") || lower.ends_with(".tab"),
            Self::Avro => lower.ends_with(".avro"),
            Self::Excel => lower.ends_with(".xlsx") || lower.ends_with(".xlsm"),
        }
    }

    /// Canonical [`crate::media::MimeType`] corresponding to this `TableFormat`.
    pub fn mime_type(self) -> crate::media::MimeType {
        crate::media::MimeType::from(self)
    }

    /// Builds a compound [`crate::media::MediaType`] for this `TableFormat` and optional [`TableCompression`].
    pub fn media_type(self, compression: TableCompression) -> crate::media::MediaType {
        let mut compressions = Vec::new();
        match compression {
            TableCompression::Gzip => compressions.push(crate::media::MimeType::ApplicationGzip),
            TableCompression::Zstd => compressions.push(crate::media::MimeType::ApplicationZstd),
            TableCompression::Lz4 => compressions.push(crate::media::MimeType::ApplicationXLz4),
            TableCompression::Deflate => {
                compressions.push(crate::media::MimeType::ApplicationDeflate)
            }
            TableCompression::Snappy => {
                compressions.push(crate::media::MimeType::ApplicationXSnappy)
            }
            TableCompression::Auto | TableCompression::None => {}
        }
        let enc = self.mime_type();
        let mut m = crate::media::MediaType::with_compressions(enc.clone(), compressions);
        if enc.is_text() {
            m.charset = Some("utf-8".to_string());
        }
        m
    }

    /// Resolves `TableFormat` from any [`crate::media::MediaType`].
    pub fn from_media_type(media: &crate::media::MediaType) -> Option<Self> {
        media.to_table_format()
    }

    /// Infers `TableFormat` from a `URI`'s [`crate::media::MediaType`] (scheme, `.zip#entry` / `?entry=...`,
    /// chained compression suffixes, and `?format=` / `?media_type=` query parameters).
    pub fn detect_from_uri(uri: &URI) -> Option<Self> {
        if uri.effective_target_path().ends_with('/')
            && !matches!(uri.scheme_kind(), Scheme::Iceberg | Scheme::Memory)
        {
            return None;
        }
        uri.media_type().to_table_format()
    }

    /// Infers `TableFormat` from a path's [`crate::media::MediaType`] (transparently stripping `.gz`/`.zst`/`.lz4`/`.deflate`).
    pub fn detect_from_path(path: &str) -> Option<Self> {
        let trimmed = path.trim_end_matches('/');
        if trimmed.is_empty() || path.ends_with('/') {
            return None;
        }
        crate::media::MediaType::from_path(trimmed).to_table_format()
    }
}

impl fmt::Display for TableFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

impl FromStr for TableFormat {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "arrow" | "arrow_ipc" | "ipc" | "feather" => Ok(Self::ArrowIpc),
            "iceberg" | "iceberg_v3" => Ok(Self::Iceberg),
            "dram" | "mmap" | "mem" => Ok(Self::Dram),
            "parquet" | "pq" => Ok(Self::Parquet),
            "json" => Ok(Self::Json),
            "jsonl" | "jsonlines" | "json_lines" | "ndjson" => Ok(Self::JsonLines),
            "csv" => Ok(Self::Csv),
            "tsv" | "tab" => Ok(Self::Tsv),
            "avro" => Ok(Self::Avro),
            "excel" | "xlsx" | "xlsm" | "spreadsheet" => Ok(Self::Excel),
            other => Err(Error::Config(format!("unknown TableFormat '{other}'"))),
        }
    }
}

/// Write disposition behavior when writing batches into any `BaseTable` / `Table`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum WriteMode {
    /// Append all incoming rows/part-files onto existing data (auto-creating table if `auto_create == true`).
    #[default]
    Append,
    /// Replace all existing rows/part-files atomically with the incoming stream.
    Overwrite,
    /// Replace existing rows falling within the target range (from `by` selector `[min, max]` per prefix key
    /// or explicit `BySelector` bounds/predicate), preserving existing rows outside that range!
    OverwriteRange,
    /// Idempotent insert-new-only (`INSERT ... ON CONFLICT (by) DO NOTHING`): skips incoming rows whose
    /// `by` key tuple already exists in the table (and deduplicates incoming rows by `by`), appending only new keys!
    AppendBy,
    /// Keyed upsert / merge (`MERGE INTO target USING incoming ON target.by = incoming.by`): updates matched
    /// existing rows (preserving unmentioned columns when `merge_preserve_unmentioned_columns == true`) and inserts new keys!
    MergeBy,
    /// Fail with an error if the table already exists and is non-empty.
    ErrorIfExists,
}

impl WriteMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Append => "append",
            Self::Overwrite => "overwrite",
            Self::OverwriteRange => "overwrite_range",
            Self::AppendBy => "append_by",
            Self::MergeBy => "merge_by",
            Self::ErrorIfExists => "error_if_exists",
        }
    }

    pub const fn requires_by_selector(self) -> bool {
        matches!(self, Self::OverwriteRange | Self::AppendBy | Self::MergeBy)
    }
}

impl fmt::Display for WriteMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

impl FromStr for WriteMode {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        let norm = s.trim().to_ascii_lowercase().replace('-', "_");
        match norm.as_str() {
            "append" => Ok(Self::Append),
            "overwrite" | "replace" => Ok(Self::Overwrite),
            "overwrite_range" | "overwriterange" | "replace_range" | "replace_where" => {
                Ok(Self::OverwriteRange)
            }
            "append_by" | "appendby" | "insert_ignore" | "append_unique" => Ok(Self::AppendBy),
            "merge_by" | "mergeby" | "upsert" | "merge" => Ok(Self::MergeBy),
            "error_if_exists" | "errorifexists" | "error" => Ok(Self::ErrorIfExists),
            other => Err(Error::Config(format!(
                "unknown WriteMode '{other}' (expected append, overwrite, overwrite_range, append_by, merge_by, or error_if_exists)"
            ))),
        }
    }
}

/// Tie-breaking / deduplication retention rule when multiple rows share the same [`BySelector`] key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ByKeepStrategy {
    /// Keep the latest / last seen row (or maximum `order_by` value when `order_by` is set).
    #[default]
    Last,
    /// Keep the earliest / first seen row (or minimum `order_by` value when `order_by` is set).
    First,
}

impl ByKeepStrategy {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Last => "last",
            Self::First => "first",
        }
    }
}

impl fmt::Display for ByKeepStrategy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

impl FromStr for ByKeepStrategy {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "last" | "latest" | "max" | "newest" => Ok(Self::Last),
            "first" | "earliest" | "min" | "oldest" => Ok(Self::First),
            other => Err(Error::Config(format!(
                "unknown ByKeepStrategy '{other}' (expected 'last' or 'first')"
            ))),
        }
    }
}

/// Generic `by` selector option for data table reads & writes (`OverwriteRange`, `AppendBy`,
/// `MergeBy`, key deduplication, ordered tie-breaking, and dynamic or explicit range bounds).
///
/// All column names inside `BySelector` are resolved through the universal 3-pass column resolver
/// (`exact` -> `case-insensitive` -> `snake_case`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct BySelector {
    /// Key / range column names:
    /// - `AppendBy` / `MergeBy` / read-dedup: composite key columns `(c_1, c_2, ...)`.
    /// - `OverwriteRange`:
    ///   * `[range_col]`: replaces existing rows in `[min(incoming.range_col), max(incoming.range_col)]`
    ///     (or explicit `range_min`..=`range_max`).
    ///   * `[p_1, ..., p_{n-1}, range_col]`: per distinct incoming prefix key `(p_1, ..., p_{n-1})`,
    ///     replaces existing rows in `[min_for_prefix, max_for_prefix]`!
    #[serde(default)]
    pub columns: Vec<String>,
    /// Optional ordering column used to choose the winning row when duplicate `by` keys appear
    /// (e.g. `"updated_at_ns"` or `"version"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order_by: Option<String>,
    /// Retention rule for duplicate `by` keys (`Last` = latest/max wins; `First` = earliest/min wins).
    #[serde(default)]
    pub keep: ByKeepStrategy,
    /// Optional explicit inclusive lower bound literal for `OverwriteRange` / range-filtered reads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range_min: Option<crate::expr::LiteralValue>,
    /// Optional explicit inclusive upper bound literal for `OverwriteRange` / range-filtered reads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range_max: Option<crate::expr::LiteralValue>,
    /// Optional explicit predicate `Expression` override for `OverwriteRange` / filtered reads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub predicate: Option<Expression>,
    /// When `true` on `TableReadOptions`, deduplicates streamed rows by `columns` (honoring `order_by` + `keep`).
    #[serde(default)]
    pub deduplicate_on_read: bool,
}

impl BySelector {
    /// Creates a `BySelector` over a single column name.
    pub fn column(col: impl Into<String>) -> Self {
        Self {
            columns: vec![col.into()],
            ..Self::default()
        }
    }

    /// Creates a `BySelector` over one or more composite key / `(prefix..., range_col)` columns.
    pub fn columns<I, S>(cols: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            columns: cols
                .into_iter()
                .map(|s| s.into().trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            ..Self::default()
        }
    }

    /// Creates a `BySelector` over `col` with explicit inclusive `[min_val, max_val]` bounds.
    pub fn range(
        col: impl Into<String>,
        min_val: crate::expr::LiteralValue,
        max_val: crate::expr::LiteralValue,
    ) -> Self {
        Self {
            columns: vec![col.into()],
            range_min: Some(min_val),
            range_max: Some(max_val),
            ..Self::default()
        }
    }

    /// Creates a `BySelector` driven by an explicit `Expression` predicate (e.g. `ts_ns >= 100 AND ts_ns <= 200`).
    pub fn where_expr(predicate: Expression) -> Self {
        Self {
            predicate: Some(predicate),
            ..Self::default()
        }
    }

    /// Parses a flexible `by` selector specification string:
    /// - Comma-separated column names: `"id"`, `"tenant_id, event_ts_ns"`
    /// - Explicit filter predicate if starting with `"where "` or containing comparison operators
    ///   (`=`, `<`, `>`, `!`, ` between `, ` in `): e.g. `"id >= 10 AND id <= 20"`
    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(Error::Config("BySelector string cannot be empty".to_string()));
        }
        let lower = trimmed.to_ascii_lowercase();
        let looks_like_predicate = lower.starts_with("where ")
            || trimmed.contains('=')
            || trimmed.contains('<')
            || trimmed.contains('>')
            || lower.contains(" between ")
            || lower.contains(" in ")
            || lower.contains(" and ")
            || lower.contains(" or ");

        if looks_like_predicate {
            let expr_str = if lower.starts_with("where ") {
                trimmed[6..].trim()
            } else {
                trimmed
            };
            let expr = Expression::parse_filter(expr_str)?;
            return Ok(Self::where_expr(expr));
        }

        let cols: Vec<String> = trimmed
            .split(',')
            .map(|c| c.trim().to_string())
            .filter(|c| !c.is_empty())
            .collect();
        if cols.is_empty() {
            return Err(Error::Config(format!(
                "BySelector '{raw}' did not specify any column names"
            )));
        }
        Ok(Self {
            columns: cols,
            ..Self::default()
        })
    }

    pub fn is_empty(&self) -> bool {
        self.columns.is_empty()
            && self.predicate.is_none()
            && self.range_min.is_none()
            && self.range_max.is_none()
    }

    pub fn with_order_by(mut self, col: impl Into<String>) -> Self {
        let c = col.into().trim().to_string();
        if !c.is_empty() {
            self.order_by = Some(c);
        }
        self
    }

    pub fn with_keep(mut self, keep: ByKeepStrategy) -> Self {
        self.keep = keep;
        self
    }

    pub fn with_range(
        mut self,
        min_val: Option<crate::expr::LiteralValue>,
        max_val: Option<crate::expr::LiteralValue>,
    ) -> Self {
        self.range_min = min_val;
        self.range_max = max_val;
        self
    }

    pub fn with_predicate(mut self, predicate: Expression) -> Self {
        self.predicate = Some(predicate);
        self
    }

    pub fn with_deduplicate_on_read(mut self, dedup: bool) -> Self {
        self.deduplicate_on_read = dedup;
        self
    }
}

impl From<&str> for BySelector {
    fn from(s: &str) -> Self {
        Self::parse(s).unwrap_or_else(|_| Self::columns(s.split(',')))
    }
}

impl From<String> for BySelector {
    fn from(s: String) -> Self {
        Self::from(s.as_str())
    }
}

impl From<&[&str]> for BySelector {
    fn from(cols: &[&str]) -> Self {
        Self::columns(cols.iter().copied())
    }
}

impl<const N: usize> From<[&str; N]> for BySelector {
    fn from(cols: [&str; N]) -> Self {
        Self::columns(cols)
    }
}

impl From<Vec<String>> for BySelector {
    fn from(cols: Vec<String>) -> Self {
        Self::columns(cols)
    }
}

impl From<Expression> for BySelector {
    fn from(expr: Expression) -> Self {
        Self::where_expr(expr)
    }
}

/// Optional codec compression preference for block/page and text-stream table formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TableCompression {
    /// Default fast codec per format (`SNAPPY` for Parquet, `deflate` for Avro, or inferred from `.gz`/`.zst`/`.lz4` URI suffix).
    #[default]
    Auto,
    /// Uncompressed blocks/pages/text.
    None,
    /// Snappy block compression (Parquet).
    Snappy,
    /// Raw RFC-1951 Deflate compression (Avro, Parquet).
    Deflate,
    /// SIMD-accelerated parallel RFC-1952 Gzip compression (`.gz` text tables, Parquet, Arrow IPC).
    Gzip,
    /// Zstandard compression (`.zst` text tables, Parquet, Arrow IPC).
    Zstd,
    /// Ultra-fast LZ4 compression (`.lz4` text tables, Parquet, Arrow IPC).
    Lz4,
}

/// Format-specialized read options (CSV/TSV delimiters & headers, Iceberg branch/time-travel, etc.).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FormatReadOptions {
    /// CSV/TSV: whether the first line is a column header row (default: `true`).
    pub csv_has_header: bool,
    /// CSV/TSV: optional custom byte delimiter override (`None` -> `,` for CSV, `\t` for TSV).
    pub csv_delimiter: Option<u8>,
    /// CSV/TSV: maximum rows sampled when inferring schema on header-only/untyped files (default: `256`).
    pub schema_infer_max_rows: usize,
    /// Iceberg: target branch or tag name (default: `"main"`).
    pub iceberg_branch: Option<String>,
    /// Iceberg: explicit snapshot ID for time-travel reads.
    pub iceberg_snapshot_id: Option<i64>,
    /// Iceberg: 64-bit UTC nanosecond timestamp for `FOR TIMESTAMP AS OF` reads.
    pub iceberg_as_of_ns: Option<i64>,
    /// Excel (`.xlsx`/`.xlsm`): optional target worksheet name (also addressable via `#SheetName` or `?sheet=SheetName`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub excel_sheet: Option<String>,
}

impl Default for FormatReadOptions {
    fn default() -> Self {
        Self {
            csv_has_header: true,
            csv_delimiter: None,
            schema_infer_max_rows: 256,
            iceberg_branch: None,
            iceberg_snapshot_id: None,
            iceberg_as_of_ns: None,
            excel_sheet: None,
        }
    }
}

/// Generic & format-specialized read options across all `BaseTable` implementations.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TableReadOptions {
    /// Optional subset of column names to project.
    pub projection: Option<Vec<String>>,
    /// Optional pushed-down filter / relational `Expression`.
    pub filter: Option<Expression>,
    /// Optional generic `by` selector (range bounds/predicate pushdown & optional key deduplication on read!).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<BySelector>,
    /// Target Arrow `RecordBatch` row count during streaming reads (default: `1024`).
    pub batch_size: usize,
    /// Optional maximum rows to yield.
    pub limit: Option<usize>,
    /// Collect per-column min/max/null & row/batch statistics into Arrow `Field`/`Schema` metadata (default: `true`).
    pub collect_stats: bool,
    /// Format-specialized read tuning.
    pub format: FormatReadOptions,
}

impl Default for TableReadOptions {
    fn default() -> Self {
        Self {
            projection: None,
            filter: None,
            by: None,
            batch_size: 1024,
            limit: None,
            collect_stats: true,
            format: FormatReadOptions::default(),
        }
    }
}

impl TableReadOptions {
    pub fn with_projection(mut self, cols: Vec<String>) -> Self {
        self.projection = Some(cols);
        self
    }

    pub fn with_filter(mut self, expr: Expression) -> Self {
        self.filter = Some(expr);
        self
    }

    pub fn with_by(mut self, by: impl Into<BySelector>) -> Self {
        let mut sel = by.into();
        if !sel.columns.is_empty()
            && sel.range_min.is_none()
            && sel.range_max.is_none()
            && sel.predicate.is_none()
        {
            sel.deduplicate_on_read = true;
        }
        self.by = Some(sel);
        self
    }

    pub fn with_limit(mut self, limit: usize) -> Self {
        self.limit = Some(limit);
        self
    }

    pub fn with_batch_size(mut self, batch_size: usize) -> Self {
        self.batch_size = batch_size.max(1);
        self
    }

    pub fn with_excel_sheet(mut self, sheet: impl Into<String>) -> Self {
        let s = sheet.into().trim().to_string();
        self.format.excel_sheet = (!s.is_empty()).then_some(s);
        self
    }
}

/// Format-specialized write options (compression, pretty JSON, CSV headers, Iceberg branch, Parquet row groups, Excel sheet).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FormatWriteOptions {
    /// Block/page or text-stream compression preference.
    pub compression: TableCompression,
    /// Optional explicit codec level override (e.g. `1..=9` for Gzip/Deflate, `1..=21` for Zstd).
    pub compression_level: Option<u32>,
    /// CSV/TSV: write header line (default: `true`).
    pub csv_has_header: bool,
    /// CSV/TSV: custom delimiter override (`None` -> `,` for CSV, `\t` for TSV).
    pub csv_delimiter: Option<u8>,
    /// JSON (`.json`): pretty-print multi-line JSON array (default: `false` for compact output).
    pub json_pretty: bool,
    /// Parquet: target rows per RowGroup (default: `8192`).
    pub parquet_row_group_rows: usize,
    /// Avro: target rows per compressed container block (default: `2048`).
    pub avro_block_rows: usize,
    /// Iceberg: target branch to append/commit to (default: `"main"`).
    pub iceberg_branch: Option<String>,
    /// Excel (`.xlsx`/`.xlsm`): optional target worksheet name (default: `"Sheet1"` or `#SheetName` / `?sheet=SheetName`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub excel_sheet: Option<String>,
}

impl Default for FormatWriteOptions {
    fn default() -> Self {
        Self {
            compression: TableCompression::Auto,
            compression_level: None,
            csv_has_header: true,
            csv_delimiter: None,
            json_pretty: false,
            parquet_row_group_rows: 8192,
            avro_block_rows: 2048,
            iceberg_branch: None,
            excel_sheet: None,
        }
    }
}

/// Generic & format-specialized write options across all `BaseTable` implementations.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TableWriteOptions {
    /// Write mode (`Append`, `Overwrite`, `OverwriteRange`, `AppendBy`, `MergeBy`, `ErrorIfExists`).
    pub mode: WriteMode,
    /// Optional generic `by` selector driving `OverwriteRange`, `AppendBy`, `MergeBy` (and optional dedup on `Append`/`Overwrite`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<BySelector>,
    /// When `true` (default), `MergeBy` preserves existing values of target columns that are omitted from incoming batches!
    #[serde(default = "default_true_opt")]
    pub merge_preserve_unmentioned_columns: bool,
    /// Optimistically auto-create the table and any missing parent folders on `NotFound` (default: `true`).
    pub auto_create: bool,
    /// Automatically cast incoming column types to match the table's existing Arrow `Schema` (default: `true`).
    pub auto_cast: bool,
    /// Automatically evolve the table's schema by adding new columns found in incoming batches (default: `true`).
    pub auto_add_columns: bool,
    /// Target rows per part file / chunk in folder-backed, Iceberg, and DRAM tables (default: `4096`).
    pub target_chunk_rows: usize,
    /// Persist Arrow `Schema` & `Field` metadata (via native headers or `_arrow_schema.json` sidecar for text formats).
    pub preserve_arrow_metadata: bool,
    /// Format-specialized write tuning.
    pub format: FormatWriteOptions,
}

const fn default_true_opt() -> bool {
    true
}

impl Default for TableWriteOptions {
    fn default() -> Self {
        Self {
            mode: WriteMode::Append,
            by: None,
            merge_preserve_unmentioned_columns: true,
            auto_create: true,
            auto_cast: true,
            auto_add_columns: true,
            target_chunk_rows: 4096,
            preserve_arrow_metadata: true,
            format: FormatWriteOptions::default(),
        }
    }
}

impl TableWriteOptions {
    pub fn overwrite() -> Self {
        Self {
            mode: WriteMode::Overwrite,
            ..Self::default()
        }
    }

    pub fn append() -> Self {
        Self::default()
    }

    pub fn overwrite_range(by: impl Into<BySelector>) -> Self {
        Self {
            mode: WriteMode::OverwriteRange,
            by: Some(by.into()),
            ..Self::default()
        }
    }

    pub fn overwrite_where(predicate: Expression) -> Self {
        Self {
            mode: WriteMode::OverwriteRange,
            by: Some(BySelector::where_expr(predicate)),
            ..Self::default()
        }
    }

    pub fn append_by(by: impl Into<BySelector>) -> Self {
        Self {
            mode: WriteMode::AppendBy,
            by: Some(by.into()),
            ..Self::default()
        }
    }

    pub fn merge_by(by: impl Into<BySelector>) -> Self {
        Self {
            mode: WriteMode::MergeBy,
            by: Some(by.into()),
            ..Self::default()
        }
    }

    pub fn strict() -> Self {
        Self {
            auto_create: false,
            auto_cast: false,
            auto_add_columns: false,
            ..Self::default()
        }
    }

    pub fn with_mode(mut self, mode: WriteMode) -> Self {
        self.mode = mode;
        self
    }

    pub fn with_by(mut self, by: impl Into<BySelector>) -> Self {
        self.by = Some(by.into());
        self
    }

    pub fn with_excel_sheet(mut self, sheet: impl Into<String>) -> Self {
        let s = sheet.into().trim().to_string();
        self.format.excel_sheet = (!s.is_empty()).then_some(s);
        self
    }
}

/// Telemetry returned by `BaseTable::write_arrow_stream` / `write_batches`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TableWriteReport {
    pub rows_written: u64,
    pub batches_written: usize,
    pub files_written: usize,
    pub created_table: bool,
    pub added_columns: Vec<String>,
    pub casted_columns: Vec<String>,
    #[serde(default)]
    pub rows_inserted: u64,
    #[serde(default)]
    pub rows_updated: u64,
    #[serde(default)]
    pub rows_deleted: u64,
    #[serde(default)]
    pub rows_skipped: u64,
}

/// Summary metadata & storage statistics for any `BaseTable`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TableStats {
    pub format: TableFormat,
    pub uri: String,
    pub is_folder: bool,
    pub row_count: Option<u64>,
    pub file_count: usize,
    pub total_bytes: u64,
    pub column_count: usize,
    #[serde(default)]
    pub extra: BTreeMap<String, JsonValue>,
}
