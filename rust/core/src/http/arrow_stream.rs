//! High-Performance HTTP <-> Apache Arrow IPC Streaming (`application/vnd.apache.arrow.stream`
//! & `application/vnd.apache.arrow.file`) with `< 65 KB` (`MAX_METADATA_BYTES`) `Headers` <->
//! `Schema::metadata()` Preservation and Incremental `ByteStream` -> `RecordBatchStream` Decoding.

use std::collections::{HashMap, VecDeque};
use std::io::Cursor;
use std::sync::Arc;

use arrow_array::{RecordBatch, RecordBatchOptions};
use arrow_buffer::Buffer;
use arrow_ipc::reader::{FileReader, StreamDecoder, StreamReader};
use arrow_ipc::writer::StreamWriter;
use arrow_schema::Schema;
use bytes::Bytes;
use futures_util::{StreamExt, stream};

use crate::error::{Error, Result};
use crate::http::headers::{Headers, MAX_METADATA_BYTES};
use crate::http::types::HttpResponse;
use crate::memory::RecordBatchStream;
use crate::uri::ByteStream;

/// IANA MIME `Content-Type` for Apache Arrow IPC Streaming format.
pub const ARROW_IPC_STREAM_CONTENT_TYPE: &str = "application/vnd.apache.arrow.stream";

/// IANA MIME `Content-Type` for Apache Arrow IPC File format (`ARROW1` magic).
pub const ARROW_IPC_FILE_CONTENT_TYPE: &str = "application/vnd.apache.arrow.file";

/// Encodes `batches` into an Apache Arrow IPC Stream (`application/vnd.apache.arrow.stream`)
/// `Bytes` buffer, merging `extra_headers` into `Schema::metadata()` deterministically compacted
/// to `<= MAX_METADATA_BYTES` (`< 65 KB`).
pub fn encode_batches_to_arrow_stream_bytes(
    batches: &[RecordBatch],
    extra_headers: Option<&Headers>,
) -> Result<Bytes> {
    let base_schema = batches
        .first()
        .map(RecordBatch::schema)
        .unwrap_or_else(|| Arc::new(Schema::empty()));

    let mut merged_meta: HashMap<String, String> = base_schema.metadata().clone().into();
    if let Some(hdrs) = extra_headers {
        for (k, v) in hdrs.to_arrow_metadata_bounded(MAX_METADATA_BYTES) {
            merged_meta.insert(k, v);
        }
    }
    let compacted_meta = Headers::compact_arrow_metadata_map(&merged_meta, MAX_METADATA_BYTES);
    let final_schema = Arc::new(base_schema.as_ref().clone().with_metadata(compacted_meta));

    let mut buf = Vec::new();
    {
        let mut writer = StreamWriter::try_new(&mut buf, &final_schema)
            .map_err(|e| Error::Network(format!("Arrow IPC StreamWriter init failed: {e}")))?;
        for batch in batches {
            let options = RecordBatchOptions::new().with_row_count(Some(batch.num_rows()));
            let rebound = RecordBatch::try_new_with_options(
                Arc::clone(&final_schema),
                batch.columns().to_vec(),
                &options,
            )
            .map_err(|e| {
                Error::Config(format!(
                    "Arrow RecordBatch schema mismatch while encoding IPC stream: {e}"
                ))
            })?;
            writer
                .write(&rebound)
                .map_err(|e| Error::Network(format!("Arrow IPC StreamWriter write failed: {e}")))?;
        }
        writer
            .finish()
            .map_err(|e| Error::Network(format!("Arrow IPC StreamWriter finish failed: {e}")))?;
    }

    Ok(Bytes::from(buf))
}

/// Decodes an Apache Arrow IPC Stream payload (with automatic `ARROW1` Arrow IPC File fallback
/// via `FileReader`) into `(Arc<Schema>, Vec<RecordBatch>, Headers)`.
pub fn decode_arrow_stream_bytes(
    payload: &[u8],
) -> Result<(Arc<Schema>, Vec<RecordBatch>, Headers)> {
    if payload.is_empty() {
        return Err(Error::Network(
            "cannot decode empty Arrow IPC response payload".to_string(),
        ));
    }

    let starts_with_arrow_file_magic = payload.len() >= 6 && &payload[..6] == b"ARROW1";

    if starts_with_arrow_file_magic {
        if let Ok(file_res) = decode_via_file_reader(payload) {
            return Ok(file_res);
        }
    }

    match decode_via_stream_reader(payload) {
        Ok(stream_res) => Ok(stream_res),
        Err(stream_err) => {
            if !starts_with_arrow_file_magic {
                if let Ok(file_res) = decode_via_file_reader(payload) {
                    return Ok(file_res);
                }
            }
            Err(stream_err)
        }
    }
}

fn decode_via_stream_reader(payload: &[u8]) -> Result<(Arc<Schema>, Vec<RecordBatch>, Headers)> {
    let reader = StreamReader::try_new(Cursor::new(payload), None)
        .map_err(|e| Error::Network(format!("Arrow IPC StreamReader init error: {e}")))?;
    let schema = reader.schema();
    let headers = Headers::from_arrow_metadata(schema.metadata());
    let mut batches = Vec::new();
    for item in reader {
        let batch = item
            .map_err(|e| Error::Network(format!("Arrow IPC StreamReader batch error: {e}")))?;
        batches.push(batch);
    }
    Ok((schema, batches, headers))
}

fn decode_via_file_reader(payload: &[u8]) -> Result<(Arc<Schema>, Vec<RecordBatch>, Headers)> {
    let reader = FileReader::try_new(Cursor::new(payload), None)
        .map_err(|e| Error::Network(format!("Arrow IPC FileReader init error: {e}")))?;
    let schema = reader.schema();
    let headers = Headers::from_arrow_metadata(schema.metadata());
    let mut batches = Vec::with_capacity(reader.num_batches());
    for item in reader {
        let batch =
            item.map_err(|e| Error::Network(format!("Arrow IPC FileReader batch error: {e}")))?;
        batches.push(batch);
    }
    Ok((schema, batches, headers))
}

/// Validates a `2xx` [`HttpResponse`], transparently decompresses any `Content-Encoding`,
/// decodes its Apache Arrow IPC Stream (or `ARROW1` File) batches, and returns merged `< 65 KB`
/// [`Headers`] combining HTTP response headers with Arrow `Schema::metadata()`.
pub async fn stream_response_to_arrow_batches(
    resp: HttpResponse,
) -> Result<(Headers, Vec<RecordBatch>)> {
    let resp = resp.ensure_success()?;
    let decoded = resp.decompressed_bytes()?;
    let (_schema, batches, schema_headers) = decode_arrow_stream_bytes(&decoded)?;

    let mut merged = resp.headers;
    for (k, v) in schema_headers.iter() {
        merged.insert(k, v);
    }
    merged.compact_to_max_bytes(MAX_METADATA_BYTES);
    Ok((merged, batches))
}

/// Incrementally decodes a chunked [`ByteStream`] (`application/vnd.apache.arrow.stream`, with
/// automatic `ARROW1` File fallback) into a live [`RecordBatchStream`] using `StreamDecoder`.
pub fn decode_byte_stream_to_arrow_stream(byte_stream: ByteStream) -> RecordBatchStream {
    enum DecoderMode {
        Sniffing(Vec<u8>),
        Streaming(StreamDecoder),
        BufferingFile(Vec<u8>),
    }

    struct ArrowStreamState {
        src: ByteStream,
        mode: DecoderMode,
        ready: VecDeque<RecordBatch>,
        eof: bool,
    }

    fn feed_stream_decoder(
        decoder: &mut StreamDecoder,
        bytes: Vec<u8>,
        ready: &mut VecDeque<RecordBatch>,
    ) -> Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        let mut buffer = Buffer::from_vec(bytes);
        while !buffer.is_empty() {
            match decoder.decode(&mut buffer) {
                Ok(Some(batch)) => ready.push_back(batch),
                Ok(None) => break,
                Err(e) => {
                    return Err(Error::Network(format!(
                        "Arrow IPC StreamDecoder error: {e}"
                    )));
                }
            }
        }
        Ok(())
    }

    let init = ArrowStreamState {
        src: byte_stream,
        mode: DecoderMode::Sniffing(Vec::with_capacity(16)),
        ready: VecDeque::new(),
        eof: false,
    };

    Box::pin(stream::unfold(init, |mut st| async move {
        loop {
            if let Some(batch) = st.ready.pop_front() {
                return Some((Ok(batch), st));
            }
            if st.eof {
                return None;
            }

            match st.src.next().await {
                Some(Ok(chunk)) => {
                    if chunk.is_empty() {
                        continue;
                    }
                    match &mut st.mode {
                        DecoderMode::Sniffing(prefix) => {
                            prefix.extend_from_slice(&chunk);
                            if prefix.len() >= 6 {
                                let buf = std::mem::take(prefix);
                                if &buf[..6] == b"ARROW1" {
                                    st.mode = DecoderMode::BufferingFile(buf);
                                } else {
                                    let mut dec = StreamDecoder::new();
                                    if let Err(e) = feed_stream_decoder(&mut dec, buf, &mut st.ready)
                                    {
                                        st.eof = true;
                                        return Some((Err(e), st));
                                    }
                                    st.mode = DecoderMode::Streaming(dec);
                                }
                            }
                        }
                        DecoderMode::Streaming(dec) => {
                            if let Err(e) =
                                feed_stream_decoder(dec, Vec::from(chunk), &mut st.ready)
                            {
                                st.eof = true;
                                return Some((Err(e), st));
                            }
                        }
                        DecoderMode::BufferingFile(acc) => {
                            acc.extend_from_slice(&chunk);
                        }
                    }
                }
                Some(Err(err)) => {
                    st.eof = true;
                    return Some((Err(err), st));
                }
                None => {
                    st.eof = true;
                    match &mut st.mode {
                        DecoderMode::Sniffing(prefix) => {
                            if !prefix.is_empty() {
                                let buf = std::mem::take(prefix);
                                match decode_arrow_stream_bytes(&buf) {
                                    Ok((_, batches, _)) => st.ready.extend(batches),
                                    Err(e) => return Some((Err(e), st)),
                                }
                            }
                        }
                        DecoderMode::Streaming(dec) => {
                            if let Err(e) = dec.finish() {
                                return Some((
                                    Err(Error::Network(format!(
                                        "Arrow IPC StreamDecoder finish error: {e}"
                                    ))),
                                    st,
                                ));
                            }
                        }
                        DecoderMode::BufferingFile(acc) => {
                            let buf = std::mem::take(acc);
                            match decode_via_file_reader(&buf) {
                                Ok((_, batches, _)) => st.ready.extend(batches),
                                Err(e) => return Some((Err(e), st)),
                            }
                        }
                    }
                }
            }
        }
    }))
}
