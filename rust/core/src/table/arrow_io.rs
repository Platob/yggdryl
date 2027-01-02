//! Zero-Configuration Universal Apache Arrow Reader (`GenericArrowReader`).
//!
//! Transparently opens and streams Arrow `RecordBatch`es from **any** source:
//! - Any [`URI`] (`file://`, `s3://`, `mem://`, `iceberg://`, `http://`, native Windows/POSIX paths)
//! - Compressed files & streams (`.gz` / `.gzip`, `.zst`, `.lz4`, `.deflate`)
//! - Internal files or folders inside `.zip` archives (`archive.zip#path/data.csv.gz`, `archive.zip?entry=part.parquet`, or bare `archive.zip`)
//! - Multi-part folder tables (`ArrowIpc`, `Parquet`, `Iceberg` v3, `Json`, `JsonLines`, `Csv`, `Tsv`, `Avro`)
//! - Raw in-memory `&[u8]` / [`MappedBytes`] buffers or async [`ByteStream`]s via magic-byte + header sniffing
//!   (supporting both **Arrow IPC File** `ARROW1` and **Arrow IPC Stream** `0xFFFFFFFF` continuation formats!).

use std::io::Cursor;
use std::sync::Arc;

use arrow_array::RecordBatch;
use arrow_schema::Schema;
use bytes::Bytes;
use futures_util::stream;

use crate::compression::{is_zip_magic, maybe_decompress_bytes};
use crate::error::{Error, Result};
use crate::expr::{
    Expression, filter_record_batch, slice_stream_limit_offset, wrap_stream_with_stats,
};
use crate::memory::{RecordBatchStream, chunk_record_batch};
use crate::table::formats::{decode_format_batches, infer_format_schema_from_mapped, is_not_found_error};
use crate::table::options::{FormatReadOptions, TableFormat, TableReadOptions};
use crate::table::schema_ops::{
    align_existing_batch_to_schema, resolve_projection_indices, upgrade_batch_timestamps_to_ns,
    upgrade_schema_timestamps_to_ns,
};
use crate::table::typed_iter::{BaseArrowRecord, TableIterator, TableStream};
use crate::table::{BaseTable, Table};
use crate::uri::{BaseURI, ByteStream, MappedBytes, StreamBatchConfig, URI, collect_stream};

/// Arrow IPC 4-byte stream continuation marker (`0xFFFFFFFF`).
const ARROW_IPC_CONTINUATION: [u8; 4] = [0xFF, 0xFF, 0xFF, 0xFF];

/// Inspects raw (or outer-compressed) `bytes` + optional URI/filename hint to auto-detect [`TableFormat`]
/// with zero user configuration!
pub fn sniff_table_format_from_bytes(
    raw_bytes: &[u8],
    path_hint: Option<&str>,
) -> Result<TableFormat> {
    if is_zip_magic(raw_bytes) && crate::media::is_ooxml_excel_zip_bytes(raw_bytes) {
        return Ok(TableFormat::Excel);
    }

    if let Some(hint) = path_hint {
        if let Some(fmt) = TableFormat::detect_from_path(hint) {
            // Double-check binary magic override in case an extensionless or misnamed file was passed
            if raw_bytes.len() >= 6 && &raw_bytes[..6] == b"ARROW1" {
                return Ok(TableFormat::ArrowIpc);
            }
            if raw_bytes.len() >= 4 && &raw_bytes[..4] == b"PAR1" {
                return Ok(TableFormat::Parquet);
            }
            if raw_bytes.len() >= 4 && &raw_bytes[..4] == b"Obj\x01" {
                return Ok(TableFormat::Avro);
            }
            return Ok(fmt);
        }
    }

    let sample_slice = &raw_bytes[..raw_bytes.len().min(64 * 1024)];
    let decompressed = maybe_decompress_bytes(sample_slice).unwrap_or_else(|_| {
        maybe_decompress_bytes(raw_bytes)
            .unwrap_or(std::borrow::Cow::Borrowed(sample_slice))
    });
    let b: &[u8] = &decompressed;

    if b.len() >= 6 && &b[..6] == b"ARROW1" {
        return Ok(TableFormat::ArrowIpc);
    }
    if b.len() >= 8 && b[..4] == ARROW_IPC_CONTINUATION {
        return Ok(TableFormat::ArrowIpc);
    }
    if b.len() >= 4 && &b[..4] == b"PAR1" {
        return Ok(TableFormat::Parquet);
    }
    if b.len() >= 4 && &b[..4] == b"Obj\x01" {
        return Ok(TableFormat::Avro);
    }
    if is_zip_magic(b) {
        let full_decomp = maybe_decompress_bytes(raw_bytes)
            .unwrap_or(std::borrow::Cow::Borrowed(raw_bytes));
        if crate::media::is_ooxml_excel_zip_bytes(&full_decomp) {
            return Ok(TableFormat::Excel);
        }
    }

    // Trim UTF-8 BOM + leading ASCII whitespace for text-format detection
    let text_bytes = b.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(b);
    let first_non_ws = text_bytes
        .iter()
        .copied()
        .find(|c| !c.is_ascii_whitespace());

    match first_non_ws {
        Some(b'[') => Ok(TableFormat::Json),
        Some(b'{') => Ok(TableFormat::JsonLines),
        _ => {
            // Inspect first non-empty line to distinguish TSV vs CSV automatically!
            let first_line = text_bytes
                .split(|&c| c == b'\n')
                .find(|line| !line.iter().all(|c| c.is_ascii_whitespace()))
                .unwrap_or(text_bytes);
            let tabs = first_line.iter().filter(|&&c| c == b'\t').count();
            let commas = first_line.iter().filter(|&&c| c == b',').count();
            if tabs > commas && tabs > 0 {
                Ok(TableFormat::Tsv)
            } else {
                Ok(TableFormat::Csv)
            }
        }
    }
}

fn is_arrow_ipc_stream_format(bytes: &[u8]) -> bool {
    !(bytes.len() >= 6 && &bytes[..6] == b"ARROW1")
        && bytes.len() >= 8
        && bytes[..4] == ARROW_IPC_CONTINUATION
}

/// Zero-configuration universal Apache Arrow reader across URIs, compressed files, `.zip#entry`
/// archives, folders, raw bytes, and async byte streams.
#[derive(Debug, Clone, Default)]
pub struct GenericArrowReader {
    pub options: TableReadOptions,
}

impl GenericArrowReader {
    pub fn new(options: TableReadOptions) -> Self {
        Self { options }
    }

    /// Instance helper streaming Arrow `RecordBatch`es from `uri` using `self.options`.
    /// Yields an empty stream when the source or parent holder does not exist.
    pub async fn read_stream<U>(&self, uri: U) -> Result<RecordBatchStream>
    where
        U: TryInto<URI>,
        Error: From<U::Error>,
    {
        Self::read_uri_stream(uri, &self.options).await
    }

    /// Instance helper reading Arrow `RecordBatch`es from `uri` using `self.options`.
    /// Returns an empty `Vec` when the source or parent holder does not exist.
    pub async fn read_batches<U>(&self, uri: U) -> Result<Vec<RecordBatch>>
    where
        U: TryInto<URI>,
        Error: From<U::Error>,
    {
        Self::read_uri_batches(uri, &self.options).await
    }

    /// Instance helper streaming typed `T` records asynchronously from `uri` using `self.options`.
    pub async fn stream_as<T, U>(&self, uri: U) -> Result<TableStream<T>>
    where
        T: BaseArrowRecord,
        U: TryInto<URI>,
        Error: From<U::Error>,
    {
        TableStream::<T>::from_uri(uri, &self.options).await
    }

    /// Instance helper streaming typed `T` records synchronously from `uri` using `self.options`.
    pub fn iter_as<T, U>(&self, uri: U) -> Result<TableIterator<T>>
    where
        T: BaseArrowRecord,
        U: TryInto<URI>,
        Error: From<U::Error>,
    {
        TableIterator::<T>::from_uri(uri, &self.options)
    }

    /// Streams Arrow `RecordBatch`es from any `URI` (auto-detecting format, compression, `.zip#entry`,
    /// or folder layout — even on extensionless files via magic-byte sniffing!).
    ///
    /// **Graceful Empty Rule**: When the target file, table, `.zip` archive, `.zip#entry`, or parent
    /// holder directory does not exist (`NotFound`), yields an empty stream instead of hard-failing!
    pub async fn read_uri_stream<U>(uri: U, options: &TableReadOptions) -> Result<RecordBatchStream>
    where
        U: TryInto<URI>,
        Error: From<U::Error>,
    {
        let u: URI = uri.try_into().map_err(Error::from)?;

        // If format is already unambiguous from scheme/extension (or Iceberg/Dram), route directly through `Table`!
        if TableFormat::detect_from_uri(&u).is_some()
            || crate::compression::ZipUriSpec::is_zip_container_path(u.path())
        {
            let tbl = match Table::open_uri(u).await {
                Ok(t) => t,
                Err(e) if is_not_found_error(&e) => return Ok(Box::pin(stream::empty())),
                Err(e) => return Err(e),
            };
            return match tbl.read_arrow_stream(options).await {
                Ok(st) => Ok(st),
                Err(e) if is_not_found_error(&e) => Ok(Box::pin(stream::empty())),
                Err(e) => Err(e),
            };
        }

        // Extensionless URI: check if it's a single file whose magic bytes reveal its format
        // before falling back to multi-part folder `Table::open`!
        if !u.effective_target_path().ends_with('/') {
            if let Ok(mapped) = u.read_mmap().await {
                if !mapped.is_empty() {
                    if is_zip_magic(mapped.as_slice()) {
                        let is_excel = crate::media::is_ooxml_excel_zip_bytes(mapped.as_slice());
                        drop(mapped);
                        let tbl = if is_excel {
                            Table::open_file(u, TableFormat::Excel)?
                        } else {
                            match Table::open_uri(u).await {
                                Ok(t) => t,
                                Err(e) if is_not_found_error(&e) => {
                                    return Ok(Box::pin(stream::empty()))
                                }
                                Err(e) => return Err(e),
                            }
                        };
                        return match tbl.read_arrow_stream(options).await {
                            Ok(st) => Ok(st),
                            Err(e) if is_not_found_error(&e) => Ok(Box::pin(stream::empty())),
                            Err(e) => Err(e),
                        };
                    }
                    let hint = u.effective_target_path();
                    return Self::read_mapped_stream(mapped, Some(&hint), options);
                }
            }
        }

        let tbl = match Table::open_uri(u).await {
            Ok(t) => t,
            Err(e) if is_not_found_error(&e) => return Ok(Box::pin(stream::empty())),
            Err(e) => return Err(e),
        };
        match tbl.read_arrow_stream(options).await {
            Ok(st) => Ok(st),
            Err(e) if is_not_found_error(&e) => Ok(Box::pin(stream::empty())),
            Err(e) => Err(e),
        }
    }

    /// Collects all non-empty Arrow `RecordBatch`es from any `URI` with zero configuration.
    /// Returns an empty `Vec` when the source or parent holder does not exist.
    pub async fn read_uri_batches<U>(
        uri: U,
        options: &TableReadOptions,
    ) -> Result<Vec<RecordBatch>>
    where
        U: TryInto<URI>,
        Error: From<U::Error>,
    {
        use futures_util::StreamExt;
        let mut st = match Self::read_uri_stream(uri, options).await {
            Ok(s) => s,
            Err(e) if is_not_found_error(&e) => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut out = Vec::new();
        while let Some(item) = st.next().await {
            match item {
                Ok(b) => {
                    if b.num_rows() > 0 {
                        out.push(b);
                    }
                }
                Err(e) if is_not_found_error(&e) => break,
                Err(e) => return Err(e),
            }
        }
        Ok(out)
    }

    /// Streams typed `T` instances asynchronously from any `URI` with automatic Arrow `Schema`
    /// inference, projection pushdown, 3-pass column resolution, nested auto-casting, and empty
    /// stream output when the source or parent holder does not exist.
    pub async fn stream_uri_as<T, U>(uri: U, options: &TableReadOptions) -> Result<TableStream<T>>
    where
        T: BaseArrowRecord,
        U: TryInto<URI>,
        Error: From<U::Error>,
    {
        TableStream::<T>::from_uri(uri, options).await
    }

    /// Streams typed `T` instances synchronously via [`TableIterator<T>`] from any `URI` (returning
    /// an empty iterator if the source or parent holder does not exist).
    pub fn iter_uri_as<T, U>(uri: U, options: &TableReadOptions) -> Result<TableIterator<T>>
    where
        T: BaseArrowRecord,
        U: TryInto<URI>,
        Error: From<U::Error>,
    {
        TableIterator::<T>::from_uri(uri, options)
    }

    /// Reads all typed `T` instances from any `URI` into `Vec<T>` (returning `Ok(Vec::new())` if
    /// the source or parent holder does not exist).
    pub async fn read_uri_vec_as<T, U>(uri: U, options: &TableReadOptions) -> Result<Vec<T>>
    where
        T: BaseArrowRecord,
        U: TryInto<URI>,
        Error: From<U::Error>,
    {
        TableStream::<T>::from_uri(uri, options).await?.collect_vec().await
    }

    /// Attempts to infer the Apache Arrow `Schema` of `uri`, returning `Ok(None)` when the source
    /// or its parent holder does not exist (`NotFound`).
    pub async fn try_infer_uri_schema<U>(uri: U) -> Result<Option<Arc<Schema>>>
    where
        U: TryInto<URI>,
        Error: From<U::Error>,
    {
        match Self::infer_uri_schema(uri).await {
            Ok(sch) => Ok(Some(sch)),
            Err(e) if is_not_found_error(&e) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Infers the Apache Arrow `Schema` of any `URI` (file, `.gz`, `.zip#entry`, Iceberg, or folder).
    pub async fn infer_uri_schema<U>(uri: U) -> Result<Arc<Schema>>
    where
        U: TryInto<URI>,
        Error: From<U::Error>,
    {
        let u: URI = uri.try_into().map_err(Error::from)?;
        if TableFormat::detect_from_uri(&u).is_some()
            || crate::compression::ZipUriSpec::is_zip_container_path(u.path())
        {
            let tbl = Table::open_uri(u).await?;
            return tbl.schema().await;
        }
        if !u.effective_target_path().ends_with('/') {
            if let Ok(mapped) = u.read_mmap().await {
                if !mapped.is_empty() {
                    let hint = u.effective_target_path();
                    let sch = Self::infer_bytes_schema(mapped.as_slice(), Some(&hint))?;
                    drop(mapped);
                    return Ok(sch);
                }
            }
        }
        let tbl = Table::open_uri(u).await?;
        tbl.schema().await
    }

    /// Infers the Apache Arrow `Schema` from raw (or compressed) in-memory `bytes`.
    pub fn infer_bytes_schema(raw_bytes: &[u8], path_hint: Option<&str>) -> Result<Arc<Schema>> {
        let decompressed = maybe_decompress_bytes(raw_bytes)?;
        let bytes: &[u8] = &decompressed;
        if is_arrow_ipc_stream_format(bytes) {
            let reader = arrow_ipc::reader::StreamReader::try_new(Cursor::new(bytes), None)
                .map_err(|e| Error::Cache(format!("Arrow IPC Stream schema read failed: {e}")))?;
            return Ok(Arc::new(upgrade_schema_timestamps_to_ns(
                reader.schema().as_ref(),
            )));
        }
        let fmt = sniff_table_format_from_bytes(bytes, path_hint)?;
        let mapped = MappedBytes::Owned(Bytes::copy_from_slice(bytes));
        infer_format_schema_from_mapped(fmt, &mapped, &FormatReadOptions::default())
    }

    /// Decodes raw (or Gzip/Zstd/LZ4-compressed) bytes into Arrow `RecordBatch`es with projection,
    /// filter, `limit`, and optional Arrow `Schema`/`Field` statistics metadata!
    pub fn read_bytes_batches(
        raw_bytes: &[u8],
        path_hint: Option<&str>,
        options: &TableReadOptions,
    ) -> Result<Vec<RecordBatch>> {
        if raw_bytes.is_empty() {
            return Ok(Vec::new());
        }
        let mapped = MappedBytes::Owned(Bytes::copy_from_slice(raw_bytes));
        Self::decode_mapped_with_options(&mapped, path_hint, options)
    }

    /// Wraps [`Self::read_mapped_stream`] over an async [`ByteStream`] (transparently decompressing
    /// and auto-detecting Arrow IPC File/Stream, Parquet, Avro, JSON, JSONL, CSV, or TSV).
    pub async fn read_byte_stream(
        byte_stream: ByteStream,
        path_hint: Option<&str>,
        options: &TableReadOptions,
    ) -> Result<RecordBatchStream> {
        let cfg = StreamBatchConfig::default();
        let raw = collect_stream(byte_stream, cfg.max_memory_bytes).await?;
        let mapped = MappedBytes::Owned(Bytes::from(raw));
        Self::read_mapped_stream(mapped, path_hint, options)
    }

    /// Streams Arrow `RecordBatch`es from an already-mapped [`MappedBytes`] buffer.
    pub fn read_mapped_stream(
        mapped: MappedBytes,
        path_hint: Option<&str>,
        raw_options: &TableReadOptions,
    ) -> Result<RecordBatchStream> {
        let (eff_options, needs_by_dedup) =
            crate::table::io_modes::prepare_read_options_for_by(None, raw_options)?;
        let batches = Self::decode_mapped_with_options(&mapped, path_hint, &eff_options)?;
        drop(mapped);
        if batches.is_empty() {
            return Ok(Box::pin(stream::empty()));
        }
        let raw_schema = batches[0].schema();
        let base_stream: RecordBatchStream = Box::pin(stream::iter(batches.into_iter().map(Ok)));
        let limited = if needs_by_dedup {
            crate::table::io_modes::wrap_stream_with_read_by_dedup(base_stream, raw_options)
        } else {
            match eff_options.limit {
                Some(lim) => slice_stream_limit_offset(base_stream, 0, Some(lim)),
                None => base_stream,
            }
        };
        if raw_options.collect_stats {
            let stats_schema = match &raw_options.projection {
                Some(cols) => resolve_projection_indices(&raw_schema, cols)?.0,
                None => raw_schema,
            };
            let ncols = stats_schema.fields().len();
            let fsources = stats_schema
                .fields()
                .iter()
                .map(|f| Some(f.name().clone()))
                .collect();
            let expr_tag = eff_options.filter.unwrap_or(Expression::Wildcard);
            Ok(wrap_stream_with_stats(
                limited,
                expr_tag,
                ncols,
                fsources,
                std::collections::HashMap::new(),
            ))
        } else {
            Ok(limited)
        }
    }

    fn decode_mapped_with_options(
        mapped: &MappedBytes,
        path_hint: Option<&str>,
        options: &TableReadOptions,
    ) -> Result<Vec<RecordBatch>> {
        let decompressed = maybe_decompress_bytes(mapped.as_slice())?;
        let bytes: &[u8] = &decompressed;
        if bytes.is_empty() {
            return Ok(Vec::new());
        }

        // Direct Arrow IPC Stream (`0xFFFFFFFF` continuation framing, e.g. inter-agent `@A2A` streams!)
        let raw_batches = if is_arrow_ipc_stream_format(bytes) {
            let init_reader = arrow_ipc::reader::StreamReader::try_new(Cursor::new(bytes), None)
                .map_err(|e| Error::Cache(format!("Arrow IPC Stream init failed: {e}")))?;
            let full_sch = Arc::new(upgrade_schema_timestamps_to_ns(
                init_reader.schema().as_ref(),
            ));
            let proj_idx = match &options.projection {
                Some(cols) => Some(resolve_projection_indices(&full_sch, cols)?.1),
                None => None,
            };
            let reader = arrow_ipc::reader::StreamReader::try_new(Cursor::new(bytes), proj_idx)
                .map_err(|e| Error::Cache(format!("Arrow IPC Stream projected init failed: {e}")))?;
            let mut out = Vec::new();
            for item in reader {
                let rb = item
                    .map_err(|e| Error::Cache(format!("Arrow IPC Stream batch read failed: {e}")))?;
                if rb.num_rows() > 0 {
                    let up = upgrade_batch_timestamps_to_ns(&rb)?;
                    out.extend(chunk_record_batch(&up, options.batch_size.max(1)));
                }
            }
            out
        } else {
            let fmt = sniff_table_format_from_bytes(bytes, path_hint)?;
            let eff_mapped = match decompressed {
                std::borrow::Cow::Borrowed(_) => mapped.clone(),
                std::borrow::Cow::Owned(v) => MappedBytes::Owned(Bytes::from(v)),
            };
            let full_sch = infer_format_schema_from_mapped(fmt, &eff_mapped, &options.format)?;
            let proj_idx = match &options.projection {
                Some(cols) => {
                    // If filter references unprojected columns, decode all then project after filtering
                    if options.filter.is_some() {
                        None
                    } else {
                        Some(resolve_projection_indices(&full_sch, cols)?.1)
                    }
                }
                None => None,
            };
            decode_format_batches(
                fmt,
                &eff_mapped,
                Some(&full_sch),
                proj_idx.as_deref(),
                options.batch_size.max(1),
                &options.format,
            )?
        };

        if raw_batches.is_empty() {
            return Ok(Vec::new());
        }

        let mut filtered = Vec::with_capacity(raw_batches.len());
        let mut count = 0usize;
        for b in raw_batches {
            let fb = if let Some(ref pred) = options.filter {
                let x = filter_record_batch(pred, &b)?;
                if x.num_rows() == 0 {
                    continue;
                }
                x
            } else {
                b
            };

            let final_b = if let Some(ref cols) = options.projection {
                if options.filter.is_some() {
                    let (target_sch, _) = resolve_projection_indices(fb.schema().as_ref(), cols)?;
                    align_existing_batch_to_schema(&fb, &target_sch)?
                } else {
                    fb
                }
            } else {
                fb
            };

            if let Some(lim) = options.limit {
                if count + final_b.num_rows() >= lim {
                    let take = lim - count;
                    if take > 0 {
                        filtered.push(final_b.slice(0, take));
                    }
                    break;
                }
            }
            count += final_b.num_rows();
            filtered.push(final_b);
        }

        Ok(filtered)
    }
}
