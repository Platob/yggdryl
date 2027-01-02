//! Centralized Compression & Archive Engine (`BaseCompressor` trait, `CompressionCodec` enum,
//! SIMD-accelerated parallel & streaming Gzip, Zstd, LZ4, Deflate, zero-config adaptive codec
//! selection, and full `.zip` archive URI integration).

pub mod gzip;
pub mod zip_archive;

use std::fmt;
#[cfg(not(target_arch = "wasm32"))]
use std::io::{Read, Write};
use std::str::FromStr;

use bytes::Bytes;
use futures_util::{StreamExt, stream};
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::iceberg::monotonic_now_ns;
use crate::uri::{
    BaseURI, ByteStream, StreamBatchConfig, collect_stream, stream_from_bytes,
};

pub use gzip::{
    GZIP_MAGIC, compress_deflate, compress_gzip, compress_gzip_parallel,
    compress_gzip_single_member, decompress_deflate, decompress_gzip, gzip_decode_stream,
    gzip_encode_stream, is_gzip_magic,
};
pub use zip_archive::{
    ZipUriSpec, is_zip_magic, normalize_zip_entry_path, zip_delete_entry, zip_entry_exists,
    zip_list_entries, zip_read_entry_bytes, zip_read_entry_stream, zip_write_entry_bytes,
    zip_write_entry_stream,
};

/// Zstandard frame 4-byte magic header (`0x28 B5 2F FD`).
pub const ZSTD_MAGIC: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];

/// Yggdryl length-prefixed LZ4 block magic header (`YLZ4\x01`).
pub const YLZ4_MAGIC: [u8; 5] = *b"YLZ4\x01";

/// Returns `true` if `bytes` begins with the Zstandard frame magic header.
#[inline]
pub fn is_zstd_magic(bytes: &[u8]) -> bool {
    bytes.len() >= 4 && bytes[..4] == ZSTD_MAGIC
}

/// Returns `true` if `bytes` begins with the Yggdryl LZ4 magic header (`YLZ4\x01`).
#[inline]
pub fn is_lz4_magic(bytes: &[u8]) -> bool {
    bytes.len() >= 5 && bytes[..5] == YLZ4_MAGIC
}

/// Compression effort preset across Gzip, Deflate, and Zstandard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CompressionLevel {
    /// Minimum CPU latency (Gzip level 1, Zstd level 1).
    Fastest,
    /// Balanced throughput & compression ratio (Gzip level 6, Zstd level 3).
    #[default]
    Default,
    /// Maximum space savings (Gzip level 9, Zstd level 15).
    Best,
    /// Explicit numeric codec level.
    Custom(u32),
}

/// Unified polymorphic compression codec enum implementing [`BaseCompressor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CompressionCodec {
    /// Adaptive zero-config codec selection based on data size, entropy, and latency goal.
    #[default]
    Auto,
    /// Uncompressed raw passthrough.
    None,
    /// RFC-1952 Gzip (`0x1f 0x8b`, `.gz` / `.gzip`, SIMD `zlib-rs` + Rayon parallel multi-member).
    Gzip,
    /// Raw RFC-1951 Deflate stream.
    Deflate,
    /// Zstandard frame (`.zst`, `0x28 B5 2F FD`).
    Zstd,
    /// Ultra-fast pure-Rust LZ4 block compression (`lz4_flex`).
    Lz4,
}

impl CompressionCodec {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::None => "none",
            Self::Gzip => "gzip",
            Self::Deflate => "deflate",
            Self::Zstd => "zstd",
            Self::Lz4 => "lz4",
        }
    }

    /// Canonical file extension suffix (without leading `.`), if applicable.
    pub const fn file_extension(self) -> Option<&'static str> {
        match self {
            Self::Gzip => Some("gz"),
            Self::Zstd => Some("zst"),
            Self::Lz4 => Some("lz4"),
            Self::Deflate => Some("deflate"),
            Self::Auto | Self::None => None,
        }
    }

    /// Canonical [`crate::media::MimeType`] for this compression codec.
    pub fn mime_type(self) -> crate::media::MimeType {
        crate::media::MimeType::from(self)
    }

    /// Converts a compression [`crate::media::MimeType`] into a `CompressionCodec`.
    pub fn from_mime_type(mime: &crate::media::MimeType) -> Option<Self> {
        mime.to_compression_codec()
    }
}

impl fmt::Display for CompressionCodec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

impl FromStr for CompressionCodec {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" | "adaptive" => Ok(Self::Auto),
            "none" | "raw" | "uncompressed" | "null" | "off" => Ok(Self::None),
            "gzip" | "gz" => Ok(Self::Gzip),
            "deflate" | "zlib" => Ok(Self::Deflate),
            "zstd" | "zst" | "zstandard" => Ok(Self::Zstd),
            "lz4" => Ok(Self::Lz4),
            other => Err(Error::Config(format!(
                "unknown CompressionCodec '{other}' (expected auto, none, gzip, deflate, zstd, lz4)"
            ))),
        }
    }
}

/// Configuration governing byte, stream, and table compression.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompressionOptions {
    /// Target codec (`Auto` inspects payload entropy & size automatically).
    pub codec: CompressionCodec,
    /// Compression effort preset.
    pub level: CompressionLevel,
    /// Optional explicit worker thread cap for parallel multi-member Gzip (`None` = auto from CPU cores).
    pub parallel_threads: Option<usize>,
    /// Block size per parallel Gzip member (default: `256 KiB`).
    pub parallel_chunk_bytes: usize,
    /// Payloads smaller than `min_compress_bytes` bypass `Auto` compression to avoid header overhead.
    pub min_compress_bytes: usize,
    /// Prefer ultra-low-latency (`Lz4` / `Fastest` Gzip) when `codec == Auto`.
    pub prefer_low_latency: bool,
}

impl Default for CompressionOptions {
    fn default() -> Self {
        Self {
            codec: CompressionCodec::Auto,
            level: CompressionLevel::Default,
            parallel_threads: None,
            parallel_chunk_bytes: 256 * 1024,
            min_compress_bytes: 128,
            prefer_low_latency: false,
        }
    }
}

impl CompressionOptions {
    /// Explicit Gzip options with the given `level`.
    pub fn gzip(level: CompressionLevel) -> Self {
        Self {
            codec: CompressionCodec::Gzip,
            level,
            ..Default::default()
        }
    }

    /// Explicit Zstandard options with the given `level`.
    pub fn zstd(level: CompressionLevel) -> Self {
        Self {
            codec: CompressionCodec::Zstd,
            level,
            ..Default::default()
        }
    }

    /// Explicit ultra-fast LZ4 options.
    pub fn lz4() -> Self {
        Self {
            codec: CompressionCodec::Lz4,
            level: CompressionLevel::Fastest,
            prefer_low_latency: true,
            ..Default::default()
        }
    }

    /// Uncompressed passthrough options.
    pub fn none() -> Self {
        Self {
            codec: CompressionCodec::None,
            ..Default::default()
        }
    }

    pub fn with_level(mut self, level: CompressionLevel) -> Self {
        self.level = level;
        self
    }

    pub fn with_parallel_threads(mut self, threads: Option<usize>) -> Self {
        self.parallel_threads = threads;
        self
    }

    pub fn with_parallel_chunk_bytes(mut self, bytes: usize) -> Self {
        self.parallel_chunk_bytes = bytes.max(16 * 1024);
        self
    }

    pub fn with_low_latency(mut self, low_latency: bool) -> Self {
        self.prefer_low_latency = low_latency;
        self
    }

    /// Resolves effective worker thread count bounded by host logical cores.
    pub fn effective_threads(&self) -> usize {
        self.parallel_threads.unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1)
        })
    }
}

/// Telemetry returned by [`compress_with_report`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompressionReport {
    pub codec: CompressionCodec,
    pub input_bytes: usize,
    pub output_bytes: usize,
    pub elapsed_ns: i64,
}

impl CompressionReport {
    /// Compression ratio (`input_bytes / output_bytes`, e.g. `4.2` means `4.2x` smaller).
    pub fn ratio(&self) -> f64 {
        if self.output_bytes == 0 {
            1.0
        } else {
            self.input_bytes as f64 / self.output_bytes as f64
        }
    }
}

/// Domain-owned `BaseCompressor` interface for byte & async `ByteStream` codecs.
pub trait BaseCompressor: Send + Sync {
    /// Canonical codec kind.
    fn codec(&self) -> CompressionCodec;

    /// Compresses `data` according to `options`.
    fn compress(&self, data: &[u8], options: &CompressionOptions) -> Result<Vec<u8>>;

    /// Decompresses `data` (auto-detecting magic headers when `self.codec() == Auto`).
    fn decompress(&self, data: &[u8]) -> Result<Vec<u8>>;

    /// Incrementally compresses an async `ByteStream` into an encoded `ByteStream`.
    fn encode_stream(
        &self,
        input: ByteStream,
        options: &CompressionOptions,
        batch: &StreamBatchConfig,
    ) -> Result<ByteStream>;

    /// Incrementally decompresses an async `ByteStream` into a raw `ByteStream`.
    fn decode_stream(
        &self,
        input: ByteStream,
        batch: &StreamBatchConfig,
    ) -> Result<ByteStream>;
}

impl BaseCompressor for CompressionCodec {
    fn codec(&self) -> CompressionCodec {
        *self
    }

    fn compress(&self, data: &[u8], options: &CompressionOptions) -> Result<Vec<u8>> {
        let effective = match self {
            Self::Auto => select_adaptive_codec(data, options),
            other => *other,
        };

        match effective {
            Self::None | Self::Auto => Ok(data.to_vec()),
            Self::Gzip => compress_gzip(data, options),
            Self::Deflate => compress_deflate(data, options.level),
            Self::Zstd => compress_zstd(data, options.level),
            Self::Lz4 => Ok(compress_lz4(data)),
        }
    }

    fn decompress(&self, data: &[u8]) -> Result<Vec<u8>> {
        if data.is_empty() {
            return Ok(Vec::new());
        }
        let target = match self {
            Self::Auto => detect_codec_from_magic(data).unwrap_or(Self::None),
            other => *other,
        };

        match target {
            Self::None | Self::Auto => Ok(data.to_vec()),
            Self::Gzip => decompress_gzip(data),
            Self::Deflate => decompress_deflate(data),
            Self::Zstd => decompress_zstd(data),
            Self::Lz4 => decompress_lz4(data),
        }
    }

    fn encode_stream(
        &self,
        input: ByteStream,
        options: &CompressionOptions,
        batch: &StreamBatchConfig,
    ) -> Result<ByteStream> {
        let cfg = batch.sanitized();
        let effective = match self {
            Self::Auto => {
                if options.prefer_low_latency {
                    Self::Lz4
                } else {
                    Self::Gzip
                }
            }
            other => *other,
        };

        match effective {
            Self::None | Self::Auto => Ok(input),
            Self::Gzip => Ok(gzip_encode_stream(input, options.level, cfg.batch_bytes)),
            Self::Deflate | Self::Zstd | Self::Lz4 => {
                let opts = options.clone();
                let max_mem = cfg.max_memory_bytes;
                let batch_cfg = cfg;
                Ok(Box::pin(
                    stream::once(async move {
                        let raw = collect_stream(input, max_mem).await?;
                        let encoded = effective.compress(&raw, &opts)?;
                        Ok::<ByteStream, Error>(stream_from_bytes(encoded, &batch_cfg))
                    })
                    .flat_map(|res| match res {
                        Ok(st) => st,
                        Err(e) => Box::pin(stream::once(async move { Err(e) })),
                    }),
                ))
            }
        }
    }

    fn decode_stream(
        &self,
        mut input: ByteStream,
        batch: &StreamBatchConfig,
    ) -> Result<ByteStream> {
        let cfg = batch.sanitized();
        match self {
            Self::None => Ok(input),
            Self::Gzip => Ok(gzip_decode_stream(input, cfg.batch_bytes)),
            Self::Auto => {
                // Peek the first non-empty chunk's magic bytes to dispatch O(1)-memory streaming Gzip
                // vs Zstd/LZ4/raw passthrough without buffering the entire stream!
                let batch_bytes = cfg.batch_bytes;
                let max_mem = cfg.max_memory_bytes;
                let batch_cfg = cfg;
                Ok(Box::pin(
                    stream::once(async move {
                        let mut first_opt: Option<Bytes> = None;
                        while let Some(item) = input.next().await {
                            let c = item?;
                            if !c.is_empty() {
                                first_opt = Some(c);
                                break;
                            }
                        }
                        let Some(first) = first_opt else {
                            return Ok::<ByteStream, Error>(Box::pin(stream::empty()));
                        };
                        let detected =
                            detect_codec_from_magic(&first).unwrap_or(CompressionCodec::None);
                        let chained: ByteStream =
                            Box::pin(stream::once(async move { Ok(first) }).chain(input));
                        match detected {
                            CompressionCodec::None | CompressionCodec::Auto => Ok(chained),
                            CompressionCodec::Gzip => Ok(gzip_decode_stream(chained, batch_bytes)),
                            other => {
                                let raw = collect_stream(chained, max_mem).await?;
                                let decoded = other.decompress(&raw)?;
                                Ok(stream_from_bytes(decoded, &batch_cfg))
                            }
                        }
                    })
                    .flat_map(|res| match res {
                        Ok(st) => st,
                        Err(e) => Box::pin(stream::once(async move { Err(e) })),
                    }),
                ))
            }
            other => {
                let codec = *other;
                let max_mem = cfg.max_memory_bytes;
                let batch_cfg = cfg;
                Ok(Box::pin(
                    stream::once(async move {
                        let raw = collect_stream(input, max_mem).await?;
                        let decoded = codec.decompress(&raw)?;
                        Ok::<ByteStream, Error>(stream_from_bytes(decoded, &batch_cfg))
                    })
                    .flat_map(|res| match res {
                        Ok(st) => st,
                        Err(e) => Box::pin(stream::once(async move { Err(e) })),
                    }),
                ))
            }
        }
    }
}

// =============================================================================
// Zstd, LZ4, Adaptive Entropy Selector & Magic/URI Detection Helpers
// =============================================================================

#[cfg(not(target_arch = "wasm32"))]
pub fn compress_zstd(data: &[u8], level: CompressionLevel) -> Result<Vec<u8>> {
    let zlvl = match level {
        CompressionLevel::Fastest => 1,
        CompressionLevel::Default => 3,
        CompressionLevel::Best => 15,
        CompressionLevel::Custom(n) => (n as i32).clamp(1, 21),
    };
    let mut enc = zstd::stream::write::Encoder::new(
        Vec::with_capacity((data.len() / 2).max(64)),
        zlvl,
    )
    .map_err(Error::Io)?;
    enc.write_all(data).map_err(Error::Io)?;
    enc.finish().map_err(Error::Io)
}

#[cfg(target_arch = "wasm32")]
pub fn compress_zstd(_data: &[u8], _level: CompressionLevel) -> Result<Vec<u8>> {
    Err(Error::Unsupported(
        "zstd codec requires native runtime; use gzip, deflate, or lz4 in wasm".to_string(),
    ))
}

#[cfg(not(target_arch = "wasm32"))]
pub fn decompress_zstd(data: &[u8]) -> Result<Vec<u8>> {
    if data.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::with_capacity(data.len().saturating_mul(2).min(64 * 1024 * 1024));
    let mut dec = zstd::stream::read::Decoder::new(data).map_err(Error::Io)?;
    dec.read_to_end(&mut out).map_err(Error::Io)?;
    Ok(out)
}

#[cfg(target_arch = "wasm32")]
pub fn decompress_zstd(_data: &[u8]) -> Result<Vec<u8>> {
    Err(Error::Unsupported(
        "zstd codec requires native runtime; use gzip, deflate, or lz4 in wasm".to_string(),
    ))
}

pub fn compress_lz4(data: &[u8]) -> Vec<u8> {
    let compressed = lz4_flex::block::compress_prepend_size(data);
    let mut out = Vec::with_capacity(YLZ4_MAGIC.len() + compressed.len());
    out.extend_from_slice(&YLZ4_MAGIC);
    out.extend_from_slice(&compressed);
    out
}

pub fn decompress_lz4(data: &[u8]) -> Result<Vec<u8>> {
    let body = if is_lz4_magic(data) {
        &data[YLZ4_MAGIC.len()..]
    } else {
        data
    };
    lz4_flex::block::decompress_size_prepended(body).map_err(|e| {
        Error::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("LZ4 decompress failed: {e}"),
        ))
    })
}

/// Inspects magic header bytes (`0x1f 0x8b` Gzip, `0x28 B5 2F FD` Zstd, `YLZ4\x01` LZ4)
/// returning `Some(CompressionCodec)` when compressed, or `None` for uncompressed bytes.
#[inline]
pub fn detect_codec_from_magic(bytes: &[u8]) -> Option<CompressionCodec> {
    if is_gzip_magic(bytes) {
        Some(CompressionCodec::Gzip)
    } else if is_zstd_magic(bytes) {
        Some(CompressionCodec::Zstd)
    } else if is_lz4_magic(bytes) {
        Some(CompressionCodec::Lz4)
    } else {
        None
    }
}

/// Detects an outer stream compression suffix on `path` (`.gz` / `.gzip`, `.zst`, `.lz4`, `.deflate`).
pub fn detect_codec_from_path(path: &str) -> Option<CompressionCodec> {
    let lower = path.trim_end_matches('/').to_ascii_lowercase();
    if lower.ends_with(".gz") || lower.ends_with(".gzip") {
        Some(CompressionCodec::Gzip)
    } else if lower.ends_with(".zst") || lower.ends_with(".zstd") {
        Some(CompressionCodec::Zstd)
    } else if lower.ends_with(".lz4") {
        Some(CompressionCodec::Lz4)
    } else if lower.ends_with(".deflate") {
        Some(CompressionCodec::Deflate)
    } else {
        None
    }
}

/// Strips a trailing compression extension (`.gz`, `.gzip`, `.zst`, `.zstd`, `.lz4`, `.deflate`)
/// from `path`, returning `(stripped_path, Option<CompressionCodec>)`.
/// For example: `"events.jsonl.gz"` -> `("events.jsonl", Some(CompressionCodec::Gzip))`.
pub fn strip_compression_extension(path: &str) -> (&str, Option<CompressionCodec>) {
    let trimmed = path.trim_end_matches('/');
    let lower = trimmed.to_ascii_lowercase();
    for (suf, codec) in [
        (".gzip", CompressionCodec::Gzip),
        (".gz", CompressionCodec::Gzip),
        (".zstd", CompressionCodec::Zstd),
        (".zst", CompressionCodec::Zstd),
        (".lz4", CompressionCodec::Lz4),
        (".deflate", CompressionCodec::Deflate),
    ] {
        if lower.ends_with(suf) && trimmed.len() > suf.len() {
            return (&trimmed[..trimmed.len() - suf.len()], Some(codec));
        }
    }
    (trimmed, None)
}

/// Detects compression preference from a `BaseURI` (inspecting `?compression=...` / `?codec=...`
/// query params first, then inner `.zip#entry` or `uri.path()` file suffix).
pub fn detect_codec_from_uri<U: BaseURI + ?Sized>(uri: &U) -> Option<CompressionCodec> {
    for (k, v) in uri.query() {
        if matches!(
            k.to_ascii_lowercase().as_str(),
            "compression" | "codec" | "content_encoding"
        ) {
            if let Ok(c) = CompressionCodec::from_str(v) {
                return Some(c);
            }
        }
    }
    if let Ok(Some(zspec)) = ZipUriSpec::parse_from_uri(uri) {
        return detect_codec_from_path(&zspec.entry_path);
    }
    detect_codec_from_path(uri.path())
}

/// Zero-config adaptive codec selector: samples up to 4 KiB of `data` to estimate byte entropy
/// and chooses the fastest & lightest codec automatically:
/// - `< min_compress_bytes` or already compressed (`Gzip`/`Zstd`/`LZ4`/`ZIP`) or high-entropy random bytes -> `None`
/// - `prefer_low_latency == true` -> `Lz4`
/// - Text / JSON / CSV / structured payloads -> `Gzip` (parallel SIMD `zlib-rs`) or `Zstd` for large binary frames.
pub fn select_adaptive_codec(data: &[u8], options: &CompressionOptions) -> CompressionCodec {
    if data.len() < options.min_compress_bytes {
        return CompressionCodec::None;
    }
    if detect_codec_from_magic(data).is_some() || is_zip_magic(data) {
        return CompressionCodec::None;
    }

    // Sample up to 4 KiB to estimate Shannon entropy in bits/byte (`0.0..=8.0`).
    let sample_len = data.len().min(4096);
    let sample = &data[..sample_len];
    let mut counts = [0u32; 256];
    let mut ascii_printable = 0usize;
    for &b in sample {
        counts[b as usize] += 1;
        if b.is_ascii_graphic() || b.is_ascii_whitespace() {
            ascii_printable += 1;
        }
    }

    let inv_n = 1.0 / (sample_len as f64);
    let mut entropy = 0.0f64;
    for &c in &counts {
        if c > 0 {
            let p = (c as f64) * inv_n;
            entropy -= p * p.log2();
        }
    }

    // Near-maximal entropy (> 7.85 bits/byte on >= 1 KiB sample) indicates already-encrypted/random data
    if sample_len >= 1024 && entropy > 7.85 {
        return CompressionCodec::None;
    }

    if options.prefer_low_latency {
        return CompressionCodec::Lz4;
    }

    // Text-heavy data (> 80% printable ASCII: JSON, JSONL, CSV, TSV, logs) compresses exceptionally well with SIMD Gzip;
    // structured binary data benefits from Zstd on native and Gzip on wasm32!
    #[cfg(not(target_arch = "wasm32"))]
    {
        if ascii_printable * 5 >= sample_len * 4 {
            CompressionCodec::Gzip
        } else {
            CompressionCodec::Zstd
        }
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = ascii_printable;
        CompressionCodec::Gzip
    }
}

/// Compresses `data` with `options`, recording exact 64-bit nanosecond elapsed latency & byte ratio.
pub fn compress_with_report(
    data: &[u8],
    options: &CompressionOptions,
) -> Result<(Vec<u8>, CompressionReport)> {
    let t0 = monotonic_now_ns();
    let effective = match options.codec {
        CompressionCodec::Auto => select_adaptive_codec(data, options),
        other => other,
    };
    let out = effective.compress(data, options)?;
    let elapsed_ns = (monotonic_now_ns() - t0).max(0);
    // If `Auto` expansion occurred on tiny high-entropy input, fall back to raw `None`!
    if options.codec == CompressionCodec::Auto && out.len() >= data.len() && !data.is_empty() {
        return Ok((
            data.to_vec(),
            CompressionReport {
                codec: CompressionCodec::None,
                input_bytes: data.len(),
                output_bytes: data.len(),
                elapsed_ns,
            },
        ));
    }
    Ok((
        out.clone(),
        CompressionReport {
            codec: effective,
            input_bytes: data.len(),
            output_bytes: out.len(),
            elapsed_ns,
        },
    ))
}

/// Transparently decompresses `data` if it starts with a recognized magic header (`Gzip`, `Zstd`, `LZ4`),
/// or returns `Cow::Borrowed(data)` with zero allocation when `data` is uncompressed!
pub fn maybe_decompress_bytes(data: &[u8]) -> Result<std::borrow::Cow<'_, [u8]>> {
    match detect_codec_from_magic(data) {
        Some(codec) => Ok(std::borrow::Cow::Owned(codec.decompress(data)?)),
        None => Ok(std::borrow::Cow::Borrowed(data)),
    }
}
