//! Universal `MimeType` Enum & Parameterized `MediaType<E, C>` Format Descriptor
//! (`BaseMediaType`, `MimeType`, `MediaType<Encoding, Compression>`).
//!
//! Unifies file extensions (including chained multi-part extensions like `.jsonl.gz`, `.csv.zst`,
//! `.tar.gz`), virtual `.zip#entry` / `?entry=...` archive paths, URI schemes (`iceberg://`,
//! `mem://`, `dram://`), HTTP/S3 `Content-Type` + `Content-Encoding` headers, and binary/text
//! magic-byte sniffing into a single zero-friction media-type abstraction used across `URI`,
//! `CompressionCodec`, `TableFormat`, `GenericArrowReader`, `@A2A` envelopes, and `MCP` resources!

pub mod charset;

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::compression::{CompressionCodec, ZipUriSpec};
use crate::error::{Error, Result};
use crate::table::TableFormat;
use crate::uri::{BaseURI, Scheme};

pub use charset::{
    decode_bytes_to_utf8_string, decode_text_utf8_or_cp1252, sanitize_cp1252_byte,
};

/// Comprehensive RFC 2046 / vendor IANA MIME type enumeration covering tabular storage,
/// streaming RPC, compression & archive containers, AI model weights, configuration, web,
/// media, and arbitrary `Custom("type/subtype")` extensions.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub enum MimeType {
    // -------------------------------------------------------------------------
    // Tabular, Analytical & Database Formats
    // -------------------------------------------------------------------------
    /// `application/vnd.apache.arrow.file` (`.arrow`, `.ipc`, `.feather`)
    ApplicationVndApacheArrowFile,
    /// `application/vnd.apache.arrow.stream` (`.arrows`)
    ApplicationVndApacheArrowStream,
    /// `application/vnd.apache.parquet` (`.parquet`, `.pq`)
    ApplicationVndApacheParquet,
    /// `application/avro` (`.avro`)
    ApplicationAvro,
    /// `application/vnd.openxmlformats-officedocument.spreadsheetml.sheet` (`.xlsx`, `.xlsm`)
    ApplicationVndOpenxmlformatsSpreadsheetmlSheet,
    /// `application/vnd.apache.iceberg+json` (`iceberg://` tables & metadata)
    ApplicationVndApacheIceberg,
    /// `application/x-ndjson` (`.jsonl`, `.ndjson`, `.jsonlines`)
    ApplicationXNdjson,
    /// `application/json` (`.json`)
    ApplicationJson,
    /// `text/csv` (`.csv`)
    TextCsv,
    /// `text/tab-separated-values` (`.tsv`, `.tab`)
    TextTabSeparatedValues,
    /// `application/vnd.duckdb` (`.duckdb`, `.ddb`)
    ApplicationVndDuckDb,
    /// `application/vnd.yggdryl.dram` (`dram://`, `mem://` auto-spilling memory tables)
    ApplicationVndYggdrylDram,
    /// `application/vnd.yggdryl.variant` (`YVAR\x01` binary semi-structured Variant)
    ApplicationVndYggdrylVariant,

    // -------------------------------------------------------------------------
    // Compression & Archive Containers
    // -------------------------------------------------------------------------
    /// `application/gzip` (`.gz`, `.gzip`, `.tgz`)
    ApplicationGzip,
    /// `application/zstd` (`.zst`, `.zstd`)
    ApplicationZstd,
    /// `application/x-lz4` (`.lz4`)
    ApplicationXLz4,
    /// `application/zlib` (`.deflate`, `.zz`, `.zlib`)
    ApplicationDeflate,
    /// `application/x-snappy` (`.sz`, `.snappy`)
    ApplicationXSnappy,
    /// `application/zip` (`.zip`)
    ApplicationZip,
    /// `application/x-tar` (`.tar`)
    ApplicationXTar,

    // -------------------------------------------------------------------------
    // AI / ML Model Artifacts
    // -------------------------------------------------------------------------
    /// `application/x-gguf` (`.gguf`)
    ApplicationXGguf,
    /// `application/x-safetensors` (`.safetensors`)
    ApplicationXSafetensors,
    /// `application/onnx` (`.onnx`)
    ApplicationOnnx,

    // -------------------------------------------------------------------------
    // RPC, MCP, Config, Structured Text & Web
    // -------------------------------------------------------------------------
    /// `application/json-rpc+json` (MCP / JSON-RPC 2.0 payloads)
    ApplicationJsonRpc,
    /// `text/event-stream` (Server-Sent Events / MCP SSE stream)
    TextEventStream,
    /// `application/toml` (`.toml`)
    ApplicationToml,
    /// `application/yaml` (`.yaml`, `.yml`)
    ApplicationYaml,
    /// `application/xml` (`.xml`)
    ApplicationXml,
    /// `application/protobuf` (`.pb`, `.proto`)
    ApplicationProtobuf,
    /// `application/sql` (`.sql`)
    ApplicationSql,
    /// `application/wasm` (`.wasm`)
    ApplicationWasm,
    /// `text/markdown` (`.md`, `.markdown`)
    TextMarkdown,
    /// `text/plain` (`.txt`, `.log`)
    TextPlain,
    /// `text/html` (`.html`, `.htm`)
    TextHtml,

    // -------------------------------------------------------------------------
    // Images & Raw Binary
    // -------------------------------------------------------------------------
    /// `image/png` (`.png`)
    ImagePng,
    /// `image/jpeg` (`.jpg`, `.jpeg`)
    ImageJpeg,
    /// `image/webp` (`.webp`)
    ImageWebp,
    /// `image/svg+xml` (`.svg`)
    ImageSvgXml,
    /// `application/octet-stream` (`.bin`, default arbitrary binary stream)
    #[default]
    ApplicationOctetStream,

    /// Custom or vendor-specific RFC 2045 essence (`"type/subtype"`, lowercase-normalized).
    Custom(String),
}

impl MimeType {
    /// Canonical lowercase MIME essence string (`"type/subtype"` without parameters).
    pub fn as_str(&self) -> &str {
        match self {
            Self::ApplicationVndApacheArrowFile => "application/vnd.apache.arrow.file",
            Self::ApplicationVndApacheArrowStream => "application/vnd.apache.arrow.stream",
            Self::ApplicationVndApacheParquet => "application/vnd.apache.parquet",
            Self::ApplicationAvro => "application/avro",
            Self::ApplicationVndOpenxmlformatsSpreadsheetmlSheet => {
                "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
            }
            Self::ApplicationVndApacheIceberg => "application/vnd.apache.iceberg+json",
            Self::ApplicationXNdjson => "application/x-ndjson",
            Self::ApplicationJson => "application/json",
            Self::TextCsv => "text/csv",
            Self::TextTabSeparatedValues => "text/tab-separated-values",
            Self::ApplicationVndDuckDb => "application/vnd.duckdb",
            Self::ApplicationVndYggdrylDram => "application/vnd.yggdryl.dram",
            Self::ApplicationVndYggdrylVariant => "application/vnd.yggdryl.variant",
            Self::ApplicationGzip => "application/gzip",
            Self::ApplicationZstd => "application/zstd",
            Self::ApplicationXLz4 => "application/x-lz4",
            Self::ApplicationDeflate => "application/zlib",
            Self::ApplicationXSnappy => "application/x-snappy",
            Self::ApplicationZip => "application/zip",
            Self::ApplicationXTar => "application/x-tar",
            Self::ApplicationXGguf => "application/x-gguf",
            Self::ApplicationXSafetensors => "application/x-safetensors",
            Self::ApplicationOnnx => "application/onnx",
            Self::ApplicationJsonRpc => "application/json-rpc+json",
            Self::TextEventStream => "text/event-stream",
            Self::ApplicationToml => "application/toml",
            Self::ApplicationYaml => "application/yaml",
            Self::ApplicationXml => "application/xml",
            Self::ApplicationProtobuf => "application/protobuf",
            Self::ApplicationSql => "application/sql",
            Self::ApplicationWasm => "application/wasm",
            Self::TextMarkdown => "text/markdown",
            Self::TextPlain => "text/plain",
            Self::TextHtml => "text/html",
            Self::ImagePng => "image/png",
            Self::ImageJpeg => "image/jpeg",
            Self::ImageWebp => "image/webp",
            Self::ImageSvgXml => "image/svg+xml",
            Self::ApplicationOctetStream => "application/octet-stream",
            Self::Custom(s) => s.as_str(),
        }
    }

    /// Top-level media type (`"application"`, `"text"`, `"image"`, etc.).
    pub fn top_level(&self) -> &str {
        self.as_str()
            .split_once('/')
            .map_or(self.as_str(), |(t, _)| t)
    }

    /// Media subtype (`"csv"`, `"json"`, `"vnd.apache.parquet"`, etc.).
    pub fn subtype(&self) -> &str {
        self.as_str().split_once('/').map_or("", |(_, sub)| sub)
    }

    /// Canonical primary file extension (without leading dot), if applicable.
    pub fn primary_extension(&self) -> Option<&'static str> {
        self.extensions().first().copied()
    }

    /// All recognized file extensions (without leading dot) associated with this `MimeType`.
    pub fn extensions(&self) -> &'static [&'static str] {
        match self {
            Self::ApplicationVndApacheArrowFile => &["arrow", "ipc", "feather"],
            Self::ApplicationVndApacheArrowStream => &["arrows"],
            Self::ApplicationVndApacheParquet => &["parquet", "pq"],
            Self::ApplicationAvro => &["avro"],
            Self::ApplicationVndOpenxmlformatsSpreadsheetmlSheet => &["xlsx", "xlsm"],
            Self::ApplicationVndApacheIceberg => &["iceberg"],
            Self::ApplicationXNdjson => &["jsonl", "ndjson", "jsonlines"],
            Self::ApplicationJson => &["json"],
            Self::TextCsv => &["csv"],
            Self::TextTabSeparatedValues => &["tsv", "tab"],
            Self::ApplicationVndDuckDb => &["duckdb", "ddb"],
            Self::ApplicationVndYggdrylDram => &["dram"],
            Self::ApplicationVndYggdrylVariant => &["yvar"],
            Self::ApplicationGzip => &["gz", "gzip"],
            Self::ApplicationZstd => &["zst", "zstd"],
            Self::ApplicationXLz4 => &["lz4"],
            Self::ApplicationDeflate => &["deflate", "zz", "zlib"],
            Self::ApplicationXSnappy => &["sz", "snappy"],
            Self::ApplicationZip => &["zip"],
            Self::ApplicationXTar => &["tar"],
            Self::ApplicationXGguf => &["gguf"],
            Self::ApplicationXSafetensors => &["safetensors"],
            Self::ApplicationOnnx => &["onnx"],
            Self::ApplicationJsonRpc => &["jsonrpc"],
            Self::TextEventStream => &["sse"],
            Self::ApplicationToml => &["toml"],
            Self::ApplicationYaml => &["yaml", "yml"],
            Self::ApplicationXml => &["xml"],
            Self::ApplicationProtobuf => &["pb", "proto"],
            Self::ApplicationSql => &["sql"],
            Self::ApplicationWasm => &["wasm"],
            Self::TextMarkdown => &["md", "markdown"],
            Self::TextPlain => &["txt", "log"],
            Self::TextHtml => &["html", "htm"],
            Self::ImagePng => &["png"],
            Self::ImageJpeg => &["jpg", "jpeg"],
            Self::ImageWebp => &["webp"],
            Self::ImageSvgXml => &["svg"],
            Self::ApplicationOctetStream => &["bin"],
            Self::Custom(_) => &[],
        }
    }

    /// Resolves a single file extension (with or without leading `.`) into a `MimeType`.
    pub fn from_extension(ext: &str) -> Option<Self> {
        let clean = ext.trim().trim_start_matches('.').to_ascii_lowercase();
        match clean.as_str() {
            "arrow" | "ipc" | "feather" => Some(Self::ApplicationVndApacheArrowFile),
            "arrows" | "arrow_stream" => Some(Self::ApplicationVndApacheArrowStream),
            "parquet" | "pq" => Some(Self::ApplicationVndApacheParquet),
            "avro" => Some(Self::ApplicationAvro),
            "xlsx" | "xlsm" => Some(Self::ApplicationVndOpenxmlformatsSpreadsheetmlSheet),
            "iceberg" => Some(Self::ApplicationVndApacheIceberg),
            "jsonl" | "ndjson" | "jsonlines" => Some(Self::ApplicationXNdjson),
            "json" => Some(Self::ApplicationJson),
            "csv" => Some(Self::TextCsv),
            "tsv" | "tab" => Some(Self::TextTabSeparatedValues),
            "duckdb" | "ddb" => Some(Self::ApplicationVndDuckDb),
            "dram" => Some(Self::ApplicationVndYggdrylDram),
            "yvar" => Some(Self::ApplicationVndYggdrylVariant),
            "gz" | "gzip" => Some(Self::ApplicationGzip),
            "zst" | "zstd" => Some(Self::ApplicationZstd),
            "lz4" => Some(Self::ApplicationXLz4),
            "deflate" | "zz" | "zlib" => Some(Self::ApplicationDeflate),
            "sz" | "snappy" => Some(Self::ApplicationXSnappy),
            "zip" => Some(Self::ApplicationZip),
            "tar" => Some(Self::ApplicationXTar),
            "gguf" => Some(Self::ApplicationXGguf),
            "safetensors" => Some(Self::ApplicationXSafetensors),
            "onnx" => Some(Self::ApplicationOnnx),
            "jsonrpc" => Some(Self::ApplicationJsonRpc),
            "sse" => Some(Self::TextEventStream),
            "toml" => Some(Self::ApplicationToml),
            "yaml" | "yml" => Some(Self::ApplicationYaml),
            "xml" => Some(Self::ApplicationXml),
            "pb" | "proto" => Some(Self::ApplicationProtobuf),
            "sql" => Some(Self::ApplicationSql),
            "wasm" => Some(Self::ApplicationWasm),
            "md" | "markdown" => Some(Self::TextMarkdown),
            "txt" | "log" => Some(Self::TextPlain),
            "html" | "htm" => Some(Self::TextHtml),
            "png" => Some(Self::ImagePng),
            "jpg" | "jpeg" => Some(Self::ImageJpeg),
            "webp" => Some(Self::ImageWebp),
            "svg" => Some(Self::ImageSvgXml),
            "bin" => Some(Self::ApplicationOctetStream),
            _ => None,
        }
    }

    /// Parses any MIME essence or shorthand token (e.g. `"application/gzip"`, `"x-gzip"`,
    /// `"text/csv; charset=utf-8"`, `"parquet"`, `"jsonl"`).
    pub fn from_mime_str(raw: &str) -> Self {
        let essence = raw
            .split(';')
            .next()
            .unwrap_or(raw)
            .trim()
            .to_ascii_lowercase();
        if essence.is_empty() {
            return Self::ApplicationOctetStream;
        }
        if !essence.contains('/') {
            if let Some(by_ext) = Self::from_extension(&essence) {
                return by_ext;
            }
        }
        match essence.as_str() {
            "application/vnd.apache.arrow.file"
            | "application/x-apache-arrow-file"
            | "application/arrow"
            | "application/feather" => Self::ApplicationVndApacheArrowFile,
            "application/vnd.apache.arrow.stream" | "application/x-apache-arrow-stream" => {
                Self::ApplicationVndApacheArrowStream
            }
            "application/vnd.apache.parquet" | "application/parquet" | "application/x-parquet" => {
                Self::ApplicationVndApacheParquet
            }
            "application/avro" | "application/x-avro" | "application/vnd.apache.avro" => {
                Self::ApplicationAvro
            }
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
            | "application/vnd.ms-excel.sheet.macroenabled.12"
            | "application/vnd.ms-excel"
            | "application/xlsx" => Self::ApplicationVndOpenxmlformatsSpreadsheetmlSheet,
            "application/vnd.apache.iceberg+json" | "application/vnd.apache.iceberg" => {
                Self::ApplicationVndApacheIceberg
            }
            "application/x-ndjson"
            | "application/jsonl"
            | "application/jsonlines"
            | "application/json-seq" => Self::ApplicationXNdjson,
            "application/json" | "text/json" => Self::ApplicationJson,
            "text/csv" | "application/csv" => Self::TextCsv,
            "text/tab-separated-values" | "text/tsv" | "application/tsv" => {
                Self::TextTabSeparatedValues
            }
            "application/vnd.duckdb" | "application/x-duckdb" => Self::ApplicationVndDuckDb,
            "application/vnd.yggdryl.dram" => Self::ApplicationVndYggdrylDram,
            "application/vnd.yggdryl.variant" => Self::ApplicationVndYggdrylVariant,
            "application/gzip" | "application/x-gzip" | "gzip" => Self::ApplicationGzip,
            "application/zstd" | "application/x-zstd" | "zstd" => Self::ApplicationZstd,
            "application/x-lz4" | "application/lz4" | "lz4" => Self::ApplicationXLz4,
            "application/zlib" | "application/deflate" | "deflate" => Self::ApplicationDeflate,
            "application/x-snappy" | "application/snappy" | "snappy" => Self::ApplicationXSnappy,
            "application/zip" | "application/x-zip-compressed" => Self::ApplicationZip,
            "application/x-tar" | "application/tar" => Self::ApplicationXTar,
            "application/x-gguf" => Self::ApplicationXGguf,
            "application/x-safetensors" => Self::ApplicationXSafetensors,
            "application/onnx" => Self::ApplicationOnnx,
            "application/json-rpc+json" | "application/jsonrpc+json" | "application/json-rpc" => {
                Self::ApplicationJsonRpc
            }
            "text/event-stream" => Self::TextEventStream,
            "application/toml" | "text/toml" => Self::ApplicationToml,
            "application/yaml" | "application/x-yaml" | "text/yaml" => Self::ApplicationYaml,
            "application/xml" | "text/xml" => Self::ApplicationXml,
            "application/protobuf" | "application/x-protobuf" => Self::ApplicationProtobuf,
            "application/sql" | "text/x-sql" => Self::ApplicationSql,
            "application/wasm" => Self::ApplicationWasm,
            "text/markdown" | "text/x-markdown" => Self::TextMarkdown,
            "text/plain" => Self::TextPlain,
            "text/html" => Self::TextHtml,
            "image/png" => Self::ImagePng,
            "image/jpeg" | "image/jpg" => Self::ImageJpeg,
            "image/webp" => Self::ImageWebp,
            "image/svg+xml" => Self::ImageSvgXml,
            "application/octet-stream" => Self::ApplicationOctetStream,
            other => Self::Custom(other.to_string()),
        }
    }

    /// Sniffs a `MimeType` directly from raw header/magic bytes (`bytes`).
    pub fn from_magic_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.is_empty() {
            return None;
        }
        // Binary magic signatures
        if bytes.len() >= 2 && bytes[0] == 0x1F && bytes[1] == 0x8B {
            return Some(Self::ApplicationGzip);
        }
        if bytes.len() >= 4 && bytes[..4] == [0x28, 0xB5, 0x2F, 0xFD] {
            return Some(Self::ApplicationZstd);
        }
        if bytes.len() >= 4 && (bytes[..4] == [0x04, 0x22, 0x4D, 0x18] || &bytes[..4] == b"YLZ4") {
            return Some(Self::ApplicationXLz4);
        }
        if crate::compression::is_zip_magic(bytes) {
            if is_ooxml_excel_zip_bytes(bytes) {
                return Some(Self::ApplicationVndOpenxmlformatsSpreadsheetmlSheet);
            }
            return Some(Self::ApplicationZip);
        }
        if bytes.len() >= 6 && &bytes[..6] == b"ARROW1" {
            return Some(Self::ApplicationVndApacheArrowFile);
        }
        if bytes.len() >= 8 && bytes[..4] == [0xFF, 0xFF, 0xFF, 0xFF] {
            return Some(Self::ApplicationVndApacheArrowStream);
        }
        if bytes.len() >= 4 && &bytes[..4] == b"PAR1" {
            return Some(Self::ApplicationVndApacheParquet);
        }
        if bytes.len() >= 4 && &bytes[..4] == b"Obj\x01" {
            return Some(Self::ApplicationAvro);
        }
        if bytes.len() >= 5 && &bytes[..5] == b"YVAR\x01" {
            return Some(Self::ApplicationVndYggdrylVariant);
        }
        if bytes.len() >= 4 && &bytes[..4] == b"GGUF" {
            return Some(Self::ApplicationXGguf);
        }
        if bytes.len() >= 4 && bytes[..4] == [0x00, 0x61, 0x73, 0x6D] {
            return Some(Self::ApplicationWasm);
        }
        if bytes.len() >= 8 && bytes[..8] == [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A] {
            return Some(Self::ImagePng);
        }
        if bytes.len() >= 3 && bytes[..3] == [0xFF, 0xD8, 0xFF] {
            return Some(Self::ImageJpeg);
        }

        // UTF-8 text heuristic (stripping optional UTF-8 BOM)
        let text = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
        if std::str::from_utf8(&text[..text.len().min(4096)]).is_ok()
            || text.iter().take(512).all(|&b| b >= 0x20 || matches!(b, b'\n' | b'\r' | b'\t'))
        {
            let first = text.iter().copied().find(|c| !c.is_ascii_whitespace())?;
            match first {
                b'[' => return Some(Self::ApplicationJson),
                b'{' => {
                    // Check if newline-delimited JSON objects (`.jsonl`) vs single JSON document
                    let mut lines = text
                        .split(|&c| c == b'\n')
                        .filter_map(|l| {
                            let start = l.iter().position(|c| !c.is_ascii_whitespace());
                            start.map(|idx| &l[idx..])
                        })
                        .filter(|l| !l.is_empty());
                    if let (Some(l1), Some(l2)) = (lines.next(), lines.next()) {
                        if l1.starts_with(b"{") && l2.starts_with(b"{") {
                            return Some(Self::ApplicationXNdjson);
                        }
                    }
                    return Some(Self::ApplicationJson);
                }
                b'<' => {
                    if text.len() >= 16 {
                        let head = String::from_utf8_lossy(&text[..text.len().min(64)]).to_ascii_lowercase();
                        if head.contains("<!doctype html") || head.contains("<html") {
                            return Some(Self::TextHtml);
                        }
                        if head.contains("<svg") {
                            return Some(Self::ImageSvgXml);
                        }
                    }
                    return Some(Self::ApplicationXml);
                }
                _ => {
                    let first_line = text
                        .split(|&c| c == b'\n')
                        .find(|l| !l.iter().all(|c| c.is_ascii_whitespace()))
                        .unwrap_or(text);
                    let tabs = first_line.iter().filter(|&&c| c == b'\t').count();
                    let commas = first_line.iter().filter(|&&c| c == b',').count();
                    if tabs > commas && tabs > 0 {
                        return Some(Self::TextTabSeparatedValues);
                    }
                    if commas > 0 {
                        return Some(Self::TextCsv);
                    }
                    return Some(Self::TextPlain);
                }
            }
        }
        None
    }

    /// True if this MIME type represents a structured tabular format readable by `Table` / `GenericArrowReader`.
    pub fn is_tabular(&self) -> bool {
        self.to_table_format().is_some()
    }

    /// True if this MIME type is a stream/block compression codec (`gzip`, `zstd`, `lz4`, `deflate`, `snappy`).
    pub fn is_compression(&self) -> bool {
        matches!(
            self,
            Self::ApplicationGzip
                | Self::ApplicationZstd
                | Self::ApplicationXLz4
                | Self::ApplicationDeflate
                | Self::ApplicationXSnappy
        )
    }

    /// True if this MIME type is a multi-entry archive container (`zip`, `tar`).
    pub fn is_archive(&self) -> bool {
        matches!(self, Self::ApplicationZip | Self::ApplicationXTar)
    }

    /// True if this MIME type is human-readable UTF-8 text (including JSON, JSONL, CSV, TSV, SQL, TOML, YAML).
    pub fn is_text(&self) -> bool {
        self.top_level() == "text"
            || matches!(
                self,
                Self::ApplicationJson
                    | Self::ApplicationXNdjson
                    | Self::ApplicationJsonRpc
                    | Self::ApplicationVndApacheIceberg
                    | Self::ApplicationToml
                    | Self::ApplicationYaml
                    | Self::ApplicationXml
                    | Self::ApplicationSql
                    | Self::ImageSvgXml
            )
    }

    /// True if this MIME type represents raw or structured binary data.
    pub fn is_binary(&self) -> bool {
        !self.is_text()
    }

    /// True if this MIME type represents ML model weights (`.gguf`, `.safetensors`, `.onnx`).
    pub fn is_model(&self) -> bool {
        matches!(
            self,
            Self::ApplicationXGguf | Self::ApplicationXSafetensors | Self::ApplicationOnnx
        )
    }

    /// Converts this `MimeType` into a [`TableFormat`] if it represents a tabular format.
    pub fn to_table_format(&self) -> Option<TableFormat> {
        match self {
            Self::ApplicationVndApacheArrowFile | Self::ApplicationVndApacheArrowStream => {
                Some(TableFormat::ArrowIpc)
            }
            Self::ApplicationVndApacheParquet => Some(TableFormat::Parquet),
            Self::ApplicationAvro => Some(TableFormat::Avro),
            Self::ApplicationVndOpenxmlformatsSpreadsheetmlSheet => Some(TableFormat::Excel),
            Self::ApplicationVndApacheIceberg => Some(TableFormat::Iceberg),
            Self::ApplicationVndYggdrylDram => Some(TableFormat::Dram),
            Self::ApplicationJson => Some(TableFormat::Json),
            Self::ApplicationXNdjson => Some(TableFormat::JsonLines),
            Self::TextCsv => Some(TableFormat::Csv),
            Self::TextTabSeparatedValues => Some(TableFormat::Tsv),
            _ => None,
        }
    }

    /// Converts this `MimeType` into a [`CompressionCodec`] if it represents a compression format.
    pub fn to_compression_codec(&self) -> Option<CompressionCodec> {
        match self {
            Self::ApplicationGzip => Some(CompressionCodec::Gzip),
            Self::ApplicationZstd => Some(CompressionCodec::Zstd),
            Self::ApplicationXLz4 => Some(CompressionCodec::Lz4),
            Self::ApplicationDeflate => Some(CompressionCodec::Deflate),
            _ => None,
        }
    }
}

/// Returns `true` if `bytes` starts with ZIP magic (`PK\x03\x04`) and contains `"xl/workbook.xml"`,
/// disambiguating OOXML Excel workbooks (`.xlsx` / `.xlsm`) from generic `.zip` archives!
pub fn is_ooxml_excel_zip_bytes(bytes: &[u8]) -> bool {
    if !crate::compression::is_zip_magic(bytes) {
        return false;
    }
    match zip::ZipArchive::new(std::io::Cursor::new(bytes)) {
        Ok(mut archive) => {
            if archive.by_name("xl/workbook.xml").is_ok() {
                return true;
            }
            archive
                .file_names()
                .any(|n| n.trim_start_matches('/').eq_ignore_ascii_case("xl/workbook.xml"))
        }
        Err(_) => bytes
            .windows(15)
            .any(|w| w.eq_ignore_ascii_case(b"xl/workbook.xml")),
    }
}

impl fmt::Display for MimeType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for MimeType {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        Ok(Self::from_mime_str(s))
    }
}

impl Serialize for MimeType {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for MimeType {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Ok(Self::from_mime_str(&s))
    }
}

impl From<TableFormat> for MimeType {
    fn from(fmt: TableFormat) -> Self {
        match fmt {
            TableFormat::ArrowIpc => Self::ApplicationVndApacheArrowFile,
            TableFormat::Iceberg => Self::ApplicationVndApacheIceberg,
            TableFormat::Dram => Self::ApplicationVndYggdrylDram,
            TableFormat::Parquet => Self::ApplicationVndApacheParquet,
            TableFormat::Json => Self::ApplicationJson,
            TableFormat::JsonLines => Self::ApplicationXNdjson,
            TableFormat::Csv => Self::TextCsv,
            TableFormat::Tsv => Self::TextTabSeparatedValues,
            TableFormat::Avro => Self::ApplicationAvro,
            TableFormat::Excel => Self::ApplicationVndOpenxmlformatsSpreadsheetmlSheet,
        }
    }
}

impl TryFrom<MimeType> for TableFormat {
    type Error = Error;

    fn try_from(m: MimeType) -> Result<Self> {
        m.to_table_format().ok_or_else(|| {
            Error::Unsupported(format!("MIME type '{m}' is not a supported TableFormat"))
        })
    }
}

impl From<CompressionCodec> for MimeType {
    fn from(codec: CompressionCodec) -> Self {
        match codec {
            CompressionCodec::Gzip => Self::ApplicationGzip,
            CompressionCodec::Deflate => Self::ApplicationDeflate,
            CompressionCodec::Zstd => Self::ApplicationZstd,
            CompressionCodec::Lz4 => Self::ApplicationXLz4,
            CompressionCodec::None | CompressionCodec::Auto => Self::ApplicationOctetStream,
        }
    }
}

impl TryFrom<MimeType> for CompressionCodec {
    type Error = Error;

    fn try_from(m: MimeType) -> Result<Self> {
        m.to_compression_codec().ok_or_else(|| {
            Error::Unsupported(format!("MIME type '{m}' is not a supported CompressionCodec"))
        })
    }
}

// =============================================================================
// Domain-Owned `BaseMediaType` Trait & Generic `MediaType<E, C>`
// =============================================================================

/// Domain-owned `Base*` contract for compound media types pairing an inner payload encoding `E`
/// with zero or more outer compression/archive layers `C`.
pub trait BaseMediaType {
    type Encoding;
    type Compression;

    /// Inner decoded content encoding (e.g. `MimeType::TextCsv` or `TableFormat::Csv`).
    fn encoding(&self) -> &Self::Encoding;

    /// Outer container & stream compression layers ordered from outermost container to innermost wrapper
    /// (e.g. `[MimeType::ApplicationZip, MimeType::ApplicationGzip]` for `lake.zip#sales.csv.gz`).
    fn compressions(&self) -> &[Self::Compression];

    /// Optional character set parameter (e.g. `"utf-8"`).
    fn charset(&self) -> Option<&str>;

    /// Additional RFC 2045 media parameters (e.g. `version=3`, `header=present`).
    fn params(&self) -> &BTreeMap<String, String>;

    /// True if wrapped in at least one compression or archive container layer.
    fn is_compressed(&self) -> bool {
        !self.compressions().is_empty()
    }
}

/// Generic compound media descriptor `MediaType<E, C>` pairing an inner content encoding `E`
/// (defaulting to [`MimeType`]) with an ordered chain of outer compression/archive wrappers `C`
/// (defaulting to [`MimeType`]).
///
/// Examples:
/// - `sales.csv` -> `MediaType { encoding: TextCsv, compressions: [] }`
/// - `sales.csv.gz` -> `MediaType { encoding: TextCsv, compressions: [ApplicationGzip] }`
/// - `lake.zip#fact/orders.jsonl.gz` -> `MediaType { encoding: ApplicationXNdjson, compressions: [ApplicationZip, ApplicationGzip] }`
/// - `bundle.tar.zst` -> `MediaType { encoding: ApplicationXTar, compressions: [ApplicationZstd] }`
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MediaType<E = MimeType, C = MimeType> {
    /// Inner payload encoding MIME/format type.
    pub encoding: E,
    /// Ordered outer container/compression layers (outermost -> innermost).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub compressions: Vec<C>,
    /// Optional character set (automatically `"utf-8"` for text MIME encodings when parsed from headers/paths).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charset: Option<String>,
    /// Optional key-value media type parameters.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, String>,
}

impl<E, C> BaseMediaType for MediaType<E, C> {
    type Encoding = E;
    type Compression = C;

    fn encoding(&self) -> &E {
        &self.encoding
    }

    fn compressions(&self) -> &[C] {
        &self.compressions
    }

    fn charset(&self) -> Option<&str> {
        self.charset.as_deref()
    }

    fn params(&self) -> &BTreeMap<String, String> {
        &self.params
    }
}

impl<E, C> MediaType<E, C> {
    /// Constructs an uncompressed `MediaType` with `encoding`.
    pub fn new(encoding: E) -> Self {
        Self {
            encoding,
            compressions: Vec::new(),
            charset: None,
            params: BTreeMap::new(),
        }
    }

    /// Constructs a `MediaType` with explicit `encoding` and outer `compressions`.
    pub fn with_compressions(encoding: E, compressions: Vec<C>) -> Self {
        Self {
            encoding,
            compressions,
            charset: None,
            params: BTreeMap::new(),
        }
    }

    /// Attaches a `charset` (e.g. `"utf-8"`).
    pub fn with_charset(mut self, charset: impl Into<String>) -> Self {
        self.charset = Some(charset.into());
        self
    }

    /// Inserts an RFC 2045 parameter `(key, value)`.
    pub fn with_param(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.params.insert(key.into(), value.into());
        self
    }

    /// Maps the inner encoding type `E -> E2` while preserving `compressions`, `charset`, and `params`.
    pub fn map_encoding<E2, F: FnOnce(E) -> E2>(self, f: F) -> MediaType<E2, C> {
        MediaType {
            encoding: f(self.encoding),
            compressions: self.compressions,
            charset: self.charset,
            params: self.params,
        }
    }

    /// Maps each outer compression layer `C -> C2`.
    pub fn map_compressions<C2, F: FnMut(C) -> C2>(self, f: F) -> MediaType<E, C2> {
        MediaType {
            encoding: self.encoding,
            compressions: self.compressions.into_iter().map(f).collect(),
            charset: self.charset,
            params: self.params,
        }
    }
}

impl Default for MediaType<MimeType, MimeType> {
    fn default() -> Self {
        Self::new(MimeType::ApplicationOctetStream)
    }
}

impl MediaType<MimeType, MimeType> {
    /// Extracts the ordered chain of dot-extensions on a filename (e.g. `"events.jsonl.gz"` -> `["jsonl", "gz"]`,
    /// `".gitignore"` -> `[]`, `"archive.tar.zst"` -> `["tar", "zst"]`).
    pub fn extract_extensions(path_or_name: &str) -> Vec<String> {
        let normalized = path_or_name.replace('\\', "/");
        let without_frag = normalized.split('#').next().unwrap_or(&normalized);
        let without_query = without_frag.split('?').next().unwrap_or(without_frag);
        let trimmed = without_query.trim_end_matches('/');
        let base = trimmed.rsplit('/').next().unwrap_or(trimmed);
        // Ignore leading dot on hidden dotfiles (`.env`, `.gitignore`)
        let clean = base.strip_prefix('.').unwrap_or(base);
        let parts: Vec<&str> = clean.split('.').collect();
        if parts.len() <= 1 {
            return Vec::new();
        }
        parts[1..]
            .iter()
            .filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'))
            .map(|s| s.to_ascii_lowercase())
            .collect()
    }

    /// Parses any path or URI string (including `.zip#entry`, `?entry=...`, compound `.tgz`/`.tar.gz`,
    /// and multi-layer `.csv.gz` / `.jsonl.zst` / `.arrow.lz4`) into a normalized `MediaType<MimeType, MimeType>`.
    pub fn from_path(raw_path: &str) -> Self {
        let trimmed = raw_path.trim();
        if trimmed.is_empty() {
            return Self::default();
        }

        // Handle inline `archive.zip#inner/path.csv.gz` or `archive.zip?entry=inner/path.parquet`
        let normalized = trimmed.replace('\\', "/");
        if let Some((before_hash, frag)) = normalized.split_once('#') {
            let clean_archive = before_hash.split('?').next().unwrap_or(before_hash);
            if ZipUriSpec::is_zip_container_path(clean_archive) {
                if frag.trim_matches('/').is_empty() {
                    return Self::new(MimeType::ApplicationZip);
                }
                let mut inner = Self::from_filename_extensions(frag);
                inner.compressions.insert(0, MimeType::ApplicationZip);
                inner.params.insert("entry".to_string(), frag.to_string());
                return inner;
            }
        }
        if let Some((before_q, query_str)) = normalized.split_once('?') {
            if ZipUriSpec::is_zip_container_path(before_q) {
                for pair in query_str.split('&') {
                    if let Some((k, v)) = pair.split_once('=') {
                        if matches!(k.to_ascii_lowercase().as_str(), "entry" | "file" | "inner" | "zip_entry")
                            && !v.is_empty()
                        {
                            let mut inner = Self::from_filename_extensions(v);
                            inner.compressions.insert(0, MimeType::ApplicationZip);
                            inner.params.insert("entry".to_string(), v.to_string());
                            return inner;
                        }
                    }
                }
            }
        }

        Self::from_filename_extensions(&normalized)
    }

    fn from_filename_extensions(path: &str) -> Self {
        let without_q = path.split('?').next().unwrap_or(path);
        let trimmed = without_q.trim_end_matches('/');
        let base = trimmed.rsplit('/').next().unwrap_or(trimmed);
        let lower_base = base.to_ascii_lowercase();

        // Compound shorthand archive extensions (`.tgz`, `.tzst`)
        if lower_base.ends_with(".tgz") {
            return Self::with_compressions(
                MimeType::ApplicationXTar,
                vec![MimeType::ApplicationGzip],
            );
        }
        if lower_base.ends_with(".tzst") {
            return Self::with_compressions(
                MimeType::ApplicationXTar,
                vec![MimeType::ApplicationZstd],
            );
        }

        let exts = Self::extract_extensions(base);
        if exts.is_empty() {
            return Self::default();
        }

        // Peel trailing compression extensions from right to left (e.g. `.csv.gz` -> compressions=[Gzip], inner=`csv`)
        let mut compressions_rev = Vec::new();
        let mut cursor = exts.len();
        while cursor > 0 {
            let ext = &exts[cursor - 1];
            if let Some(m) = MimeType::from_extension(ext) {
                if m.is_compression() {
                    compressions_rev.push(m);
                    cursor -= 1;
                    continue;
                }
            }
            break;
        }
        // Reverse so `compressions` is ordered outermost -> innermost
        compressions_rev.reverse();

        let encoding = if cursor > 0 {
            MimeType::from_extension(&exts[cursor - 1]).unwrap_or(MimeType::ApplicationOctetStream)
        } else if let Some(only_comp) = compressions_rev.pop() {
            // Standalone `.gz` / `.zst` without inner extension (e.g. `payload.gz`)
            only_comp
        } else {
            MimeType::ApplicationOctetStream
        };

        let charset = if encoding.is_text() {
            Some("utf-8".to_string())
        } else {
            None
        };

        Self {
            encoding,
            compressions: compressions_rev,
            charset,
            params: BTreeMap::new(),
        }
    }

    /// Derives the complete `MediaType<MimeType, MimeType>` for any Yggdryl [`BaseURI`] (`Lrl`, `Mrl`,
    /// `Arl`, `HttpUri`, `IcebergUri`, `.zip#entry`, `?format=...&compression=...`)!
    pub fn from_uri<U: BaseURI + ?Sized>(uri: &U) -> Self {
        let mut media = match uri.scheme_kind() {
            Scheme::Iceberg => Self::new(MimeType::ApplicationVndApacheIceberg)
                .with_charset("utf-8")
                .with_param("version", "3"),
            Scheme::Memory => {
                let eff = uri.effective_target_path();
                let by_path = Self::from_path(&eff);
                if by_path.encoding != MimeType::ApplicationOctetStream || !by_path.compressions.is_empty() {
                    if ZipUriSpec::is_zip_container_path(uri.path())
                        && !by_path.compressions.contains(&MimeType::ApplicationZip)
                        && uri.fragment().is_some()
                    {
                        let mut m = by_path;
                        m.compressions.insert(0, MimeType::ApplicationZip);
                        m
                    } else {
                        by_path
                    }
                } else {
                    Self::new(MimeType::ApplicationVndYggdrylDram)
                }
            }
            _ => {
                if let Ok(Some(zspec)) = ZipUriSpec::parse_from_uri(uri) {
                    if zspec.entry_path.is_empty() {
                        Self::new(MimeType::ApplicationZip)
                    } else {
                        let mut inner = Self::from_filename_extensions(&zspec.entry_path);
                        inner.compressions.insert(0, MimeType::ApplicationZip);
                        inner.params.insert("entry".to_string(), zspec.entry_path);
                        inner
                    }
                } else {
                    Self::from_path(uri.path())
                }
            }
        };

        // Honor explicit URI query overrides (`?media_type=...`, `?mime=...`, `?format=...`, `?compression=...`)
        for (k, v) in uri.query() {
            match k.to_ascii_lowercase().as_str() {
                "media_type" | "mime" | "content_type" | "format" if !v.is_empty() => {
                    let parsed = MimeType::from_mime_str(v);
                    if parsed != MimeType::ApplicationOctetStream
                        && !matches!(parsed, MimeType::Custom(_))
                    {
                        media.encoding = parsed;
                    } else if let Ok(tf) = v.parse::<TableFormat>() {
                        media.encoding = MimeType::from(tf);
                    }
                }
                "compression" | "codec" | "content_encoding"
                    if !v.is_empty() && !ZipUriSpec::is_zip_container_path(uri.path()) =>
                {
                    if let Ok(c) = v.parse::<CompressionCodec>() {
                        let cm = MimeType::from(c);
                        if cm.is_compression() && !media.compressions.contains(&cm) {
                            media.compressions.push(cm);
                        }
                    }
                }
                _ => {}
            }
        }

        if media.charset.is_none() && media.encoding.is_text() {
            media.charset = Some("utf-8".to_string());
        }
        media
    }

    /// Sniffs `MediaType<MimeType, MimeType>` from raw `bytes` (transparently decompressing a 64 KiB
    /// sample when outer Gzip/Zstd/LZ4 magic bytes are detected!) combined with an optional `uri_hint`.
    pub fn sniff(bytes: &[u8], uri_hint: Option<&dyn BaseURI>) -> Self {
        let mut base = uri_hint.map(Self::from_uri).unwrap_or_default();
        if bytes.is_empty() {
            return base;
        }

        if let Some(outer_magic) = MimeType::from_magic_bytes(bytes) {
            if outer_magic.is_compression() {
                if !base.compressions.contains(&outer_magic) {
                    base.compressions.push(outer_magic.clone());
                }
                // Decompress sample prefix to sniff inner payload MIME type!
                let sample = &bytes[..bytes.len().min(64 * 1024)];
                let decomp = crate::compression::maybe_decompress_bytes(sample)
                    .or_else(|_| crate::compression::maybe_decompress_bytes(bytes));
                if let Ok(inner_bytes) = decomp {
                    if let Some(inner_mime) = MimeType::from_magic_bytes(&inner_bytes) {
                        // Prefer binary magic over generic text/octet-stream, or fill unknown encoding
                        if base.encoding == MimeType::ApplicationOctetStream
                            || base.encoding.is_compression()
                            || matches!(
                                inner_mime,
                                MimeType::ApplicationVndApacheArrowFile
                                    | MimeType::ApplicationVndApacheArrowStream
                                    | MimeType::ApplicationVndApacheParquet
                                    | MimeType::ApplicationAvro
                                    | MimeType::ApplicationVndOpenxmlformatsSpreadsheetmlSheet
                                    | MimeType::ApplicationXGguf
                            )
                        {
                            base.encoding = inner_mime;
                        }
                    }
                }
            } else if outer_magic == MimeType::ApplicationZip {
                if base.encoding == MimeType::ApplicationOctetStream
                    && !base.compressions.contains(&MimeType::ApplicationZip)
                {
                    base.encoding = MimeType::ApplicationZip;
                }
            } else if base.encoding == MimeType::ApplicationOctetStream
                || matches!(
                    outer_magic,
                    MimeType::ApplicationVndApacheArrowFile
                        | MimeType::ApplicationVndApacheArrowStream
                        | MimeType::ApplicationVndApacheParquet
                        | MimeType::ApplicationAvro
                        | MimeType::ApplicationVndOpenxmlformatsSpreadsheetmlSheet
                        | MimeType::ApplicationXGguf
                )
            {
                base.encoding = outer_magic;
            }
        }

        if base.charset.is_none() && base.encoding.is_text() {
            base.charset = Some("utf-8".to_string());
        }
        base
    }

    /// Parses HTTP / S3 / MCP `Content-Type` and optional `Content-Encoding` headers into a `MediaType`.
    pub fn from_headers(content_type: &str, content_encoding: Option<&str>) -> Self {
        let mut segments = content_type.split(';');
        let essence = segments.next().unwrap_or("").trim();
        let mut encoding = MimeType::from_mime_str(essence);
        let mut charset = None;
        let mut params = BTreeMap::new();

        for seg in segments {
            if let Some((k, v)) = seg.split_once('=') {
                let key = k.trim().to_ascii_lowercase();
                let val = v.trim().trim_matches('"').to_string();
                if key == "charset" {
                    charset = Some(val);
                } else if !key.is_empty() {
                    params.insert(key, val);
                }
            }
        }

        let mut compressions = Vec::new();
        if encoding.is_compression() {
            compressions.push(encoding);
            encoding = MimeType::ApplicationOctetStream;
        }
        if let Some(ce) = content_encoding {
            for token in ce.split(',') {
                let t = token.trim().to_ascii_lowercase();
                if t.is_empty() || t == "identity" {
                    continue;
                }
                let cm = MimeType::from_mime_str(&t);
                if cm.is_compression() && !compressions.contains(&cm) {
                    compressions.push(cm);
                }
            }
        }

        Self {
            encoding,
            compressions,
            charset,
            params,
        }
    }

    /// Formats the canonical HTTP / S3 / MCP `Content-Type` header string (e.g. `"text/csv; charset=utf-8"`).
    pub fn to_content_type_header(&self) -> String {
        let mut out = self.encoding.as_str().to_string();
        if let Some(ref cs) = self.charset {
            out.push_str(&format!("; charset={cs}"));
        }
        for (k, v) in &self.params {
            if k != "entry" {
                out.push_str(&format!("; {k}={v}"));
            }
        }
        out
    }

    /// Formats the HTTP / S3 `Content-Encoding` header (`"gzip"`, `"zstd"`, etc.) when stream-compressed.
    pub fn to_content_encoding_header(&self) -> Option<String> {
        let tokens: Vec<&str> = self
            .compressions
            .iter()
            .filter_map(|c| match c {
                MimeType::ApplicationGzip => Some("gzip"),
                MimeType::ApplicationZstd => Some("zstd"),
                MimeType::ApplicationDeflate => Some("deflate"),
                MimeType::ApplicationXLz4 => Some("lz4"),
                MimeType::ApplicationXSnappy => Some("snappy"),
                _ => None,
            })
            .collect();
        if tokens.is_empty() {
            None
        } else {
            Some(tokens.join(", "))
        }
    }

    /// Resolves the structured [`TableFormat`] for this `MediaType`, if tabular.
    pub fn to_table_format(&self) -> Option<TableFormat> {
        self.encoding.to_table_format()
    }

    /// Resolves the innermost stream [`CompressionCodec`] wrapping the payload (e.g. `Gzip` for `lake.zip#a.csv.gz`).
    pub fn inner_stream_codec(&self) -> Option<CompressionCodec> {
        self.compressions
            .iter()
            .rev()
            .find_map(MimeType::to_compression_codec)
    }

    /// Projects this `MediaType<MimeType, MimeType>` into a strongly-typed tabular
    /// `MediaType<TableFormat, CompressionCodec>` if `encoding` is a supported [`TableFormat`].
    pub fn to_table_media(&self) -> Option<MediaType<TableFormat, CompressionCodec>> {
        let tf = self.encoding.to_table_format()?;
        let codecs: Vec<CompressionCodec> = self
            .compressions
            .iter()
            .filter_map(MimeType::to_compression_codec)
            .collect();
        Some(MediaType {
            encoding: tf,
            compressions: codecs,
            charset: self.charset.clone(),
            params: self.params.clone(),
        })
    }
}

impl<E: fmt::Display, C: fmt::Display> fmt::Display for MediaType<E, C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.encoding)?;
        if let Some(ref cs) = self.charset {
            write!(f, "; charset={cs}")?;
        }
        for (k, v) in &self.params {
            write!(f, "; {k}={v}")?;
        }
        if !self.compressions.is_empty() {
            let chain: Vec<String> = self.compressions.iter().map(ToString::to_string).collect();
            write!(f, " [compressions: {}]", chain.join(" -> "))?;
        }
        Ok(())
    }
}

impl FromStr for MediaType<MimeType, MimeType> {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        let trimmed = s.trim();
        if trimmed.contains('/') && !trimmed.contains("://") && !trimmed.contains('#') && !trimmed.contains('\\') {
            // Check if formatted with ` [compressions: a -> b]` or standard `Content-Type`
            if let Some((ct_part, comp_part)) = trimmed.split_once("[compressions:") {
                let mut m = Self::from_headers(ct_part.trim(), None);
                let clean_comp = comp_part.trim().trim_end_matches(']');
                for tok in clean_comp.split("->") {
                    let cm = MimeType::from_mime_str(tok.trim());
                    if !m.compressions.contains(&cm) {
                        m.compressions.push(cm);
                    }
                }
                return Ok(m);
            }
            // Distinguish `type/subtype` MIME headers from `dir/file.csv.gz` file paths!
            let essence = trimmed.split(';').next().unwrap_or(trimmed).trim();
            if essence.matches('/').count() == 1 && !essence.contains('.')
                || essence.starts_with("application/")
                || essence.starts_with("text/")
                || essence.starts_with("image/")
            {
                return Ok(Self::from_headers(trimmed, None));
            }
        }
        Ok(Self::from_path(trimmed))
    }
}
