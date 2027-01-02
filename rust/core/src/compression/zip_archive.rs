//! Full Cross-Backend `.zip` Archive Engine Integrated with `URI` Query & Fragment Parameters:
//! - Address any internal file or directory inside a `.zip` archive via `#fragment`
//!   (`file:///data/bundle.zip#tables/events.jsonl.gz`, `s3://bucket/warehouse.zip#part-01.parquet`,
//!   `mem://ns/archive.zip#users.csv`) or query parameters (`?entry=tables/users.csv&compression=zstd&level=3`).
//! - Random-access Central-Directory seeking on local disk (`std::fs::File`) so reading one entry from
//!   a multi-gigabyte `.zip` never loads or decompresses other entries!
//! - Atomic zero-recompression updates (`ZipWriter::raw_copy_file`) and optimistic auto-create on `NotFound`
//!   (auto-creating parent directories and `.zip` containers seamlessly).
//! - Full virtual directory `ls(recursive)`, `exists()`, `delete()`, and transparent Gzip-inside-Zip support.

use std::collections::{BTreeSet, HashMap};
use std::io::{Cursor, Read, Seek, Write};
use std::sync::{LazyLock, Mutex};

use tokio::sync::Mutex as AsyncMutex;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use crate::compression::gzip::{compress_gzip, decompress_gzip, is_gzip_magic};
use crate::compression::{CompressionCodec, CompressionLevel, CompressionOptions, detect_codec_from_path};
use crate::error::{Error, Result};
use crate::uri::{
    BaseURI, ByteStream, MappedBytes, StreamBatchConfig, URI, UriStream, collect_stream,
    stream_from_bytes,
};

/// ZIP local-file-header / empty-archive magic prefixes (`PK\x03\x04` or `PK\x05\x06`).
#[inline]
pub fn is_zip_magic(bytes: &[u8]) -> bool {
    bytes.len() >= 4
        && bytes[0] == b'P'
        && bytes[1] == b'K'
        && ((bytes[2] == 3 && bytes[3] == 4) || (bytes[2] == 5 && bytes[3] == 6))
}

/// Per-archive async write lock map preventing concurrent read-modify-write races on the same `.zip` URI!
static ZIP_WRITE_LOCKS: LazyLock<Mutex<HashMap<String, Arc<AsyncMutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

use std::sync::Arc;

fn archive_write_lock(canonical_archive_uri: &str) -> Arc<AsyncMutex<()>> {
    let mut map = ZIP_WRITE_LOCKS
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    Arc::clone(
        map.entry(canonical_archive_uri.to_string())
            .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
    )
}

/// Parsed `.zip` URI target splitting the outer `.zip` container URI from the inner archive path
/// and optional compression query parameters (`?compression=deflate|zstd|stored&level=6`).
#[derive(Debug, Clone)]
pub struct ZipUriSpec {
    /// Clean outer `.zip` container URI (with `#fragment` and `entry`/`file`/`inner` query keys stripped).
    pub archive_uri: URI,
    /// Normalized inner entry path (`""` for archive root `#`, `"subdir/"` for virtual directory, `"a/b.csv"` for file).
    pub entry_path: String,
    /// Whether the inner entry was addressed via `#fragment` (`true`) or `?entry=...` query param (`false`).
    pub uses_fragment: bool,
    /// Compression method requested for writing new/updated ZIP entries.
    pub method: CompressionMethod,
    /// Optional explicit compression level override (`0..=9` for Deflate, `-7..=22` for Zstd).
    pub level: Option<i64>,
    /// Optional outer stream codec applied to the entry payload itself (e.g. `.jsonl.gz` inside `.zip`).
    pub payload_gzip: bool,
}

impl ZipUriSpec {
    /// Returns `true` if `path` addresses a `.zip` archive file.
    #[inline]
    pub fn is_zip_container_path(path: &str) -> bool {
        path.trim_end_matches('/')
            .to_ascii_lowercase()
            .ends_with(".zip")
    }

    /// Inspects `uri`: returns `Some(ZipUriSpec)` whenever `uri.path()` ends with `.zip` AND
    /// an internal archive target is specified via `#fragment` (including empty `#` root) or
    /// `?entry=...` / `?file=...` / `?inner=...` query parameter!
    pub fn parse_from_uri<U: BaseURI + ?Sized>(uri: &U) -> Result<Option<Self>> {
        if !Self::is_zip_container_path(uri.path()) {
            return Ok(None);
        }

        let frag_opt = uri.fragment();
        let query_entry = uri
            .query()
            .iter()
            .find(|(k, _)| {
                matches!(
                    k.to_ascii_lowercase().as_str(),
                    "entry" | "file" | "inner" | "zip_entry"
                )
            })
            .map(|(_, v)| v.as_str());

        let (raw_entry, uses_fragment) = match (frag_opt, query_entry) {
            (Some(f), _) => (f, true),
            (None, Some(q)) => (q, false),
            (None, None) => return Ok(None),
        };

        Self::build_with_entry(uri, raw_entry, uses_fragment).map(Some)
    }

    /// Force-creates a `ZipUriSpec` at the archive root (`""`) for any `.zip` container URI
    /// (useful when browsing or auto-detecting tables inside a bare `bundle.zip` URI).
    pub fn from_archive_root<U: BaseURI + ?Sized>(uri: &U) -> Result<Option<Self>> {
        if !Self::is_zip_container_path(uri.path()) {
            return Ok(None);
        }
        if let Some(spec) = Self::parse_from_uri(uri)? {
            return Ok(Some(spec));
        }
        Self::build_with_entry(uri, "", true).map(Some)
    }

    fn build_with_entry<U: BaseURI + ?Sized>(
        uri: &U,
        raw_entry: &str,
        uses_fragment: bool,
    ) -> Result<Self> {
        let entry_path = normalize_zip_entry_path(raw_entry);

        let mut method = CompressionMethod::Deflated;
        let mut level: Option<i64> = None;
        let mut explicit_gzip_payload = false;

        let mut kept_query = Vec::new();
        for (k, v) in uri.query() {
            let kl = k.to_ascii_lowercase();
            match kl.as_str() {
                "entry" | "file" | "inner" | "zip_entry" => {}
                "method" | "zip_method" | "compression" | "codec" => {
                    match v.trim().to_ascii_lowercase().as_str() {
                        "stored" | "store" | "none" | "raw" | "uncompressed" => {
                            method = CompressionMethod::Stored;
                        }
                        "zstd" | "zstandard" => {
                            #[cfg(not(target_arch = "wasm32"))]
                            {
                                method = CompressionMethod::Zstd;
                            }
                            #[cfg(target_arch = "wasm32")]
                            {
                                method = CompressionMethod::Deflated;
                            }
                        }
                        "gzip" | "gz"
                            if detect_codec_from_path(&entry_path)
                                == Some(CompressionCodec::Gzip) =>
                        {
                            explicit_gzip_payload = true;
                            method = CompressionMethod::Stored;
                        }
                        _ => {
                            method = CompressionMethod::Deflated;
                        }
                    }
                }
                "level" | "compression_level" => {
                    if let Ok(parsed) = v.trim().parse::<i64>() {
                        level = Some(parsed);
                    }
                }
                _ => kept_query.push((k.clone(), v.clone())),
            }
        }

        // Avoid double-compressing already-compressed inner formats (`.gz`, `.parquet`, `.zst`, `.zip`)!
        let lower_entry = entry_path.to_ascii_lowercase();
        if (lower_entry.ends_with(".gz")
            || lower_entry.ends_with(".gzip")
            || lower_entry.ends_with(".zst")
            || lower_entry.ends_with(".parquet"))
            && uri
                .query()
                .iter()
                .all(|(k, _)| !matches!(k.to_ascii_lowercase().as_str(), "method" | "zip_method"))
        {
            method = CompressionMethod::Stored;
        }

        let mut archive_uri = uri.to_uri()?;
        archive_uri.set_fragment(None)?;
        archive_uri.set_query(kept_query)?;

        Ok(Self {
            archive_uri,
            entry_path,
            uses_fragment,
            method,
            level,
            payload_gzip: explicit_gzip_payload,
        })
    }

    /// Builds a child `URI` pointing to `child_entry` inside the same `.zip` container.
    pub fn child_uri(&self, child_entry: &str) -> Result<URI> {
        let clean = normalize_zip_entry_path(child_entry);
        let mut u = self.archive_uri.clone();
        if self.uses_fragment {
            u.set_fragment(Some(&clean))?;
        } else {
            u.set_query_param("entry", &clean)?;
        }
        Ok(u)
    }

    fn file_options(&self) -> SimpleFileOptions {
        let mut opts = SimpleFileOptions::default().compression_method(self.method);
        if let Some(lvl) = self.level {
            opts = opts.compression_level(Some(lvl));
        }
        opts
    }
}

/// Normalizes an internal ZIP archive path (`\` -> `/`, strips leading `/` and `./`,
/// preserves trailing `/` for virtual directories).
pub fn normalize_zip_entry_path(raw: &str) -> String {
    let replaced = raw.trim().replace('\\', "/");
    let is_dir = replaced.ends_with('/') && replaced.len() > 1;
    let mut stack: Vec<&str> = Vec::new();
    for seg in replaced.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                let _ = stack.pop();
            }
            other => stack.push(other),
        }
    }
    if stack.is_empty() {
        return String::new();
    }
    let mut out = stack.join("/");
    if is_dir {
        out.push('/');
    }
    out
}

// =============================================================================
// Random-Access Read, Stream, Exists, List & Atomic Zero-Recompression Write
// =============================================================================

fn read_entry_from_reader<R: Read + Seek>(
    reader: R,
    entry_path: &str,
    archive_label: &str,
) -> Result<Vec<u8>> {
    let target = entry_path.trim_end_matches('/');
    if target.is_empty() {
        return Err(Error::Io(std::io::Error::new(
            std::io::ErrorKind::IsADirectory,
            format!("cannot read_bytes on ZIP archive root '{archive_label}#' (specify an entry path)"),
        )));
    }

    let mut archive = ZipArchive::new(reader).map_err(|e| {
        Error::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("invalid ZIP archive '{archive_label}': {e}"),
        ))
    })?;

    // Exact lookup first (O(1) Central-Directory hash map lookup in `zip` crate!),
    // with normalized slash fallback if needed.
    let mut out = Vec::new();
    if let Ok(mut zf) = archive.by_name(target) {
        if zf.is_dir() {
            return Err(Error::Io(std::io::Error::new(
                std::io::ErrorKind::IsADirectory,
                format!("ZIP entry '{target}' in '{archive_label}' is a directory"),
            )));
        }
        out.reserve(zf.size().min(64 * 1024 * 1024) as usize);
        zf.read_to_end(&mut out)?;
        return Ok(out);
    }

    for i in 0..archive.len() {
        let mut zf = archive.by_index(i).map_err(|e| {
            Error::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("ZIP entry read error at index {i}: {e}"),
            ))
        })?;
        let norm = normalize_zip_entry_path(zf.name());
        if norm.trim_end_matches('/') == target && !zf.is_dir() {
            out.reserve(zf.size().min(64 * 1024 * 1024) as usize);
            zf.read_to_end(&mut out)?;
            return Ok(out);
        }
    }

    Err(Error::Io(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        format!("ZIP entry '{target}' not found in '{archive_label}'"),
    )))
}

/// Reads an internal file's raw bytes from a `.zip` archive addressed by `spec`.
/// On local disk (`Lrl`), seeks directly via `std::fs::File` to the Central Directory
/// without loading untouched entries into memory!
pub async fn zip_read_entry_bytes(spec: &ZipUriSpec) -> Result<Vec<u8>> {
    if let Some(crate::uri::Lri::Lrl(lrl)) = spec.archive_uri.as_lri() {
        let disk_path = lrl.to_path()?;
        let entry = spec.entry_path.clone();
        let label = spec.archive_uri.to_string();
        let raw = crate::error::run_blocking(move || -> Result<Vec<u8>> {
            let file = std::fs::File::open(&disk_path).map_err(Error::Io)?;
            let reader = std::io::BufReader::new(file);
            read_entry_from_reader(reader, &entry, &label)
        })
        .await?;

        if spec.payload_gzip && is_gzip_magic(&raw) {
            return decompress_gzip(&raw);
        }
        return Ok(raw);
    }

    let mapped: MappedBytes = spec.archive_uri.read_mmap().await?;
    let raw = read_entry_from_reader(
        Cursor::new(mapped.as_slice()),
        &spec.entry_path,
        &spec.archive_uri.to_string(),
    )?;
    drop(mapped);
    if spec.payload_gzip && is_gzip_magic(&raw) {
        return decompress_gzip(&raw);
    }
    Ok(raw)
}

/// Streams an internal `.zip` entry as a batched `ByteStream`.
pub async fn zip_read_entry_stream(
    spec: &ZipUriSpec,
    config: &StreamBatchConfig,
) -> Result<ByteStream> {
    let bytes = zip_read_entry_bytes(spec).await?;
    Ok(stream_from_bytes(bytes, config))
}

/// Checks if `spec.entry_path` (file or virtual directory prefix) exists inside `spec.archive_uri`.
pub async fn zip_entry_exists(spec: &ZipUriSpec) -> Result<bool> {
    let names = match list_raw_zip_entry_names(&spec.archive_uri).await {
        Ok(n) => n,
        Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    if spec.entry_path.is_empty() {
        return Ok(true);
    }
    let target_clean = spec.entry_path.trim_end_matches('/');
    let dir_prefix = format!("{target_clean}/");
    Ok(names.iter().any(|(n, is_dir)| {
        let nc = n.trim_end_matches('/');
        if spec.entry_path.ends_with('/') {
            (*is_dir && nc == target_clean) || n.starts_with(&dir_prefix)
        } else {
            nc == target_clean || n.starts_with(&dir_prefix)
        }
    }))
}

async fn list_raw_zip_entry_names(archive_uri: &URI) -> Result<Vec<(String, bool)>> {
    if let Some(crate::uri::Lri::Lrl(lrl)) = archive_uri.as_lri() {
        let disk_path = lrl.to_path()?;
        let label = archive_uri.to_string();
        return crate::error::run_blocking(move || -> Result<Vec<(String, bool)>> {
            let file = std::fs::File::open(&disk_path).map_err(Error::Io)?;
            let mut archive = ZipArchive::new(std::io::BufReader::new(file)).map_err(|e| {
                Error::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("invalid ZIP archive '{label}': {e}"),
                ))
            })?;
            let mut out = Vec::with_capacity(archive.len());
            for i in 0..archive.len() {
                if let Ok(zf) = archive.by_index_raw(i) {
                    let is_dir = zf.is_dir() || zf.name().ends_with('/');
                    let norm = normalize_zip_entry_path(zf.name());
                    if !norm.is_empty() {
                        out.push((norm, is_dir));
                    }
                }
            }
            Ok(out)
        })
        .await;
    }

    let mapped = archive_uri.read_mmap().await?;
    let mut archive = ZipArchive::new(Cursor::new(mapped.as_slice())).map_err(|e| {
        Error::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("invalid ZIP archive '{archive_uri}': {e}"),
        ))
    })?;
    let mut out = Vec::with_capacity(archive.len());
    for i in 0..archive.len() {
        if let Ok(zf) = archive.by_index_raw(i) {
            let is_dir = zf.is_dir() || zf.name().ends_with('/');
            let norm = normalize_zip_entry_path(zf.name());
            if !norm.is_empty() {
                out.push((norm, is_dir));
            }
        }
    }
    drop(mapped);
    Ok(out)
}

/// Streamed `ls(recursive)` over a `.zip` archive (either at root `archive.zip#` or under
/// `archive.zip#subdir/` or exact file `archive.zip#file.csv`!):
/// - Exact file: yields `[self]` iff the file exists inside the archive (and empty stream if missing!).
/// - Directory / archive root: yields immediate child files + virtual subdirectories (`recursive == false`)
///   or all nested leaf files (`recursive == true`) in deterministic sorted order using ONLY the Central Directory!
pub async fn zip_list_entries(spec: &ZipUriSpec, recursive: bool) -> Result<UriStream> {
    let entries = match list_raw_zip_entry_names(&spec.archive_uri).await {
        Ok(v) => v,
        Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Box::pin(futures_util::stream::empty()));
        }
        Err(e) => return Err(e),
    };

    let target = spec.entry_path.as_str();
    let target_no_slash = target.trim_end_matches('/');

    // Check if `target` is an exact leaf file (and NOT a directory prefix)
    if !target.is_empty() && !target.ends_with('/') {
        let dir_prefix = format!("{target_no_slash}/");
        let has_children = entries
            .iter()
            .any(|(n, is_dir)| (*is_dir && n.trim_end_matches('/') == target_no_slash) || n.starts_with(&dir_prefix));
        if !has_children {
            let exact_file = entries
                .iter()
                .any(|(n, is_dir)| !*is_dir && n.trim_end_matches('/') == target_no_slash);
            if exact_file {
                let u = spec.child_uri(target_no_slash)?;
                return Ok(Box::pin(futures_util::stream::once(async move { Ok(u) })));
            } else {
                return Ok(Box::pin(futures_util::stream::empty()));
            }
        }
    }

    let prefix = if target_no_slash.is_empty() {
        String::new()
    } else {
        format!("{target_no_slash}/")
    };

    let mut matched = BTreeSet::new();
    for (name, is_dir) in entries {
        let rel = if prefix.is_empty() {
            name.as_str()
        } else if let Some(r) = name.strip_prefix(&prefix) {
            r
        } else {
            continue;
        };
        let rel_trimmed = rel.trim_matches('/');
        if rel_trimmed.is_empty() {
            continue;
        }

        if recursive {
            if !is_dir {
                let full = if prefix.is_empty() {
                    rel_trimmed.to_string()
                } else {
                    format!("{prefix}{rel_trimmed}")
                };
                matched.insert(full);
            }
        } else if let Some((first_seg, _rest)) = rel_trimmed.split_once('/') {
            let child_dir = if prefix.is_empty() {
                format!("{first_seg}/")
            } else {
                format!("{prefix}{first_seg}/")
            };
            matched.insert(child_dir);
        } else {
            let full = if is_dir {
                if prefix.is_empty() {
                    format!("{rel_trimmed}/")
                } else {
                    format!("{prefix}{rel_trimmed}/")
                }
            } else if prefix.is_empty() {
                rel_trimmed.to_string()
            } else {
                format!("{prefix}{rel_trimmed}")
            };
            matched.insert(full);
        }
    }

    let mut uris = Vec::with_capacity(matched.len());
    for m in matched {
        uris.push(Ok(spec.child_uri(&m)?));
    }
    Ok(Box::pin(futures_util::stream::iter(uris)))
}

/// Atomically writes or replaces `spec.entry_path` inside `spec.archive_uri`:
/// - Optimistically creates the `.zip` archive (and any missing parent directories!) if `NotFound`.
/// - Copies all untouched existing entries using zero-recompression `ZipWriter::raw_copy_file`!
pub async fn zip_write_entry_bytes(spec: &ZipUriSpec, payload: &[u8]) -> Result<()> {
    let target = spec.entry_path.trim_end_matches('/').to_string();
    if target.is_empty() {
        return Err(Error::Config(format!(
            "cannot write entry to ZIP root '{}#' without an entry path",
            spec.archive_uri
        )));
    }

    let lock = archive_write_lock(&spec.archive_uri.canonical_string());
    let _guard = lock.lock().await;

    let effective_payload: std::borrow::Cow<'_, [u8]> =
        if spec.payload_gzip && !is_gzip_magic(payload) {
            std::borrow::Cow::Owned(compress_gzip(
                payload,
                &CompressionOptions::gzip(CompressionLevel::Default),
            )?)
        } else {
            std::borrow::Cow::Borrowed(payload)
        };

    // Optimistic direct read of existing archive bytes (`NotFound` -> start fresh!)
    let existing_opt: Option<MappedBytes> = match spec.archive_uri.read_mmap().await {
        Ok(m) if !m.is_empty() => Some(m),
        Ok(_) => None,
        Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(Error::Network(msg)) if msg.contains("404") => None,
        Err(e) => return Err(e),
    };

    let opts = spec.file_options();
    let est_size = existing_opt.as_ref().map_or(0, MappedBytes::len) + effective_payload.len() + 256;
    let mut out_buf = Cursor::new(Vec::with_capacity(est_size));

    {
        let mut writer = ZipWriter::new(&mut out_buf);
        if let Some(ref existing) = existing_opt {
            let mut src_archive =
                ZipArchive::new(Cursor::new(existing.as_slice())).map_err(|e| {
                    Error::Io(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("cannot update corrupt ZIP archive '{}': {e}", spec.archive_uri),
                    ))
                })?;
            for i in 0..src_archive.len() {
                let zf = src_archive.by_index_raw(i).map_err(|e| {
                    Error::Io(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("ZIP raw copy read error at {i}: {e}"),
                    ))
                })?;
                let norm = normalize_zip_entry_path(zf.name());
                if norm.trim_end_matches('/') == target {
                    // Skip previous version of `target` — we replace it cleanly below!
                    continue;
                }
                writer.raw_copy_file(zf).map_err(|e| {
                    Error::Io(std::io::Error::other(format!("ZIP raw_copy_file failed: {e}")))
                })?;
            }
        }

        if spec.entry_path.ends_with('/') && effective_payload.is_empty() {
            writer
                .add_directory(format!("{target}/"), opts)
                .map_err(|e| Error::Io(std::io::Error::other(format!("ZIP add_directory failed: {e}"))))?;
        } else {
            writer
                .start_file(&target, opts)
                .map_err(|e| Error::Io(std::io::Error::other(format!("ZIP start_file failed: {e}"))))?;
            writer.write_all(&effective_payload)?;
        }

        writer
            .finish()
            .map_err(|e| Error::Io(std::io::Error::other(format!("ZIP finish failed: {e}"))))?;
    }

    // Release any OS mmap handle on `existing_opt` BEFORE writing the updated `.zip` file on Windows!
    drop(existing_opt);

    let final_bytes = out_buf.into_inner();
    spec.archive_uri.write_bytes(&final_bytes).await
}

/// Streams a `ByteStream` into `spec.entry_path` inside `spec.archive_uri`.
pub async fn zip_write_entry_stream(
    spec: &ZipUriSpec,
    stream: ByteStream,
    config: &StreamBatchConfig,
) -> Result<u64> {
    let cfg = config.sanitized();
    let data = collect_stream(stream, cfg.max_memory_bytes).await?;
    let len = data.len() as u64;
    zip_write_entry_bytes(spec, &data).await?;
    Ok(len)
}

/// Removes `spec.entry_path` (or every entry under `spec.entry_path/` when it is a directory prefix)
/// from `spec.archive_uri` using zero-recompression `raw_copy_file`, returning `Ok(true)` if any
/// entry was deleted.
pub async fn zip_delete_entry(spec: &ZipUriSpec) -> Result<bool> {
    if spec.entry_path.is_empty() {
        return spec.archive_uri.delete().await;
    }

    let lock = archive_write_lock(&spec.archive_uri.canonical_string());
    let _guard = lock.lock().await;

    let existing = match spec.archive_uri.read_mmap().await {
        Ok(m) if !m.is_empty() => m,
        Ok(_) => return Ok(false),
        Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(Error::Network(msg)) if msg.contains("404") => return Ok(false),
        Err(e) => return Err(e),
    };

    let target = spec.entry_path.trim_end_matches('/');
    let dir_prefix = format!("{target}/");
    let is_dir_delete = spec.entry_path.ends_with('/');

    let mut out_buf = Cursor::new(Vec::with_capacity(existing.len()));
    let mut removed_any = false;

    {
        let mut src_archive = ZipArchive::new(Cursor::new(existing.as_slice())).map_err(|e| {
            Error::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("cannot delete entry from corrupt ZIP '{}': {e}", spec.archive_uri),
            ))
        })?;
        let mut writer = ZipWriter::new(&mut out_buf);

        for i in 0..src_archive.len() {
            let zf = src_archive.by_index_raw(i).map_err(|e| {
                Error::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("ZIP raw read error at {i}: {e}"),
                ))
            })?;
            let norm = normalize_zip_entry_path(zf.name());
            let should_remove = if is_dir_delete {
                norm.trim_end_matches('/') == target || norm.starts_with(&dir_prefix)
            } else {
                norm.trim_end_matches('/') == target
            };
            if should_remove {
                removed_any = true;
                continue;
            }
            writer.raw_copy_file(zf).map_err(|e| {
                Error::Io(std::io::Error::other(format!("ZIP raw_copy_file failed: {e}")))
            })?;
        }
        writer
            .finish()
            .map_err(|e| Error::Io(std::io::Error::other(format!("ZIP finish failed: {e}"))))?;
    }

    // Critical on Windows: drop `MappedBytes` BEFORE overwriting `spec.archive_uri`!
    drop(existing);

    if removed_any {
        spec.archive_uri.write_bytes(&out_buf.into_inner()).await?;
    }
    Ok(removed_any)
}
