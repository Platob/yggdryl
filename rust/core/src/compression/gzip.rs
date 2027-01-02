//! High-Performance SIMD-Accelerated (`zlib-rs`) Gzip & Deflate Implementations:
//! - Single-stream & Rayon-parallel multi-member RFC-1952 Gzip compression (`compress_gzip`, `compress_gzip_parallel`)
//! - Multi-member Gzip decompression with safe zip-bomb-bounded ISIZE capacity hinting (`decompress_gzip`)
//! - True O(1)-memory incremental async `ByteStream` Gzip encoder & multi-member decoder (`gzip_encode_stream`, `gzip_decode_stream`).

use std::io::{Read, Write};

use bytes::Bytes;
use flate2::read::{DeflateDecoder, MultiGzDecoder};
use flate2::write::{DeflateEncoder, GzEncoder};
use flate2::{Compression, Crc, Decompress, FlushDecompress, Status};
use futures_util::{StreamExt, stream};
#[cfg(not(target_arch = "wasm32"))]
use rayon::prelude::*;

use crate::compression::{CompressionLevel, CompressionOptions};
use crate::error::{Error, Result};
use crate::uri::ByteStream;

/// RFC-1952 Gzip 2-byte magic header (`0x1f`, `0x8b`).
pub const GZIP_MAGIC: [u8; 2] = [0x1f, 0x8b];

/// Returns `true` if `bytes` begins with the RFC-1952 Gzip magic header (`0x1f 0x8b`).
#[inline]
pub fn is_gzip_magic(bytes: &[u8]) -> bool {
    bytes.len() >= 2 && bytes[0] == GZIP_MAGIC[0] && bytes[1] == GZIP_MAGIC[1]
}

pub(crate) fn to_flate2_level(level: CompressionLevel) -> Compression {
    match level {
        CompressionLevel::Fastest => Compression::fast(),
        CompressionLevel::Default => Compression::default(),
        CompressionLevel::Best => Compression::best(),
        CompressionLevel::Custom(n) => Compression::new(n.min(9)),
    }
}

/// Compresses `data` into RFC-1952 Gzip format, automatically switching to Rayon-parallel
/// multi-member Gzip compression when `data.len() >= options.parallel_chunk_bytes`!
pub fn compress_gzip(data: &[u8], options: &CompressionOptions) -> Result<Vec<u8>> {
    let chunk_size = options.parallel_chunk_bytes.max(32 * 1024);
    let threads = options.effective_threads();
    if threads > 1 && data.len() >= chunk_size.saturating_mul(2) {
        return compress_gzip_parallel(data, options.level, chunk_size, threads);
    }
    compress_gzip_single_member(data, options.level)
}

/// Compresses a single buffer into one RFC-1952 Gzip member using SIMD-accelerated `zlib-rs`.
pub fn compress_gzip_single_member(data: &[u8], level: CompressionLevel) -> Result<Vec<u8>> {
    let est_cap = (data.len() / 2).max(64) + 32;
    let mut encoder = GzEncoder::new(Vec::with_capacity(est_cap), to_flate2_level(level));
    encoder
        .write_all(data)
        .map_err(|e| Error::Io(std::io::Error::other(format!("gzip compress write failed: {e}"))))?;
    encoder
        .finish()
        .map_err(|e| Error::Io(std::io::Error::other(format!("gzip compress finish failed: {e}"))))
}

/// Parallel `pigz`-compatible multi-member RFC-1952 Gzip compressor:
/// splits `data` into `chunk_bytes` blocks, compresses all blocks concurrently across Rayon
/// worker threads (or sequentially on single-threaded `wasm32`), and concatenates valid Gzip
/// members (100% compatible with standard `gunzip` and [`decompress_gzip`]).
pub fn compress_gzip_parallel(
    data: &[u8],
    level: CompressionLevel,
    chunk_bytes: usize,
    max_threads: usize,
) -> Result<Vec<u8>> {
    if data.is_empty() {
        return compress_gzip_single_member(data, level);
    }
    let block_size = chunk_bytes.max(16 * 1024);
    let chunks: Vec<&[u8]> = data.chunks(block_size).collect();
    if chunks.len() <= 1 || max_threads <= 1 {
        return compress_gzip_single_member(data, level);
    }

    let flate_lvl = to_flate2_level(level);

    #[cfg(not(target_arch = "wasm32"))]
    let members = {
        let compress_fn = || -> Result<Vec<Vec<u8>>> {
            chunks
                .par_iter()
                .map(|slice| {
                    let cap = (slice.len() / 2).max(64) + 32;
                    let mut enc = GzEncoder::new(Vec::with_capacity(cap), flate_lvl);
                    enc.write_all(slice)?;
                    enc.finish()
                })
                .collect::<std::io::Result<Vec<Vec<u8>>>>()
                .map_err(Error::Io)
        };

        if max_threads < rayon::current_num_threads() {
            match rayon::ThreadPoolBuilder::new()
                .num_threads(max_threads.max(1))
                .build()
            {
                Ok(pool) => pool.install(compress_fn)?,
                Err(_) => compress_fn()?,
            }
        } else {
            compress_fn()?
        }
    };

    #[cfg(target_arch = "wasm32")]
    let members = {
        chunks
            .into_iter()
            .map(|slice| {
                let cap = (slice.len() / 2).max(64) + 32;
                let mut enc = GzEncoder::new(Vec::with_capacity(cap), flate_lvl);
                enc.write_all(slice)?;
                enc.finish()
            })
            .collect::<std::io::Result<Vec<Vec<u8>>>>()
            .map_err(Error::Io)?
    };

    let total_len: usize = members.iter().map(Vec::len).sum();
    let mut out = Vec::with_capacity(total_len);
    for m in members {
        out.extend_from_slice(&m);
    }
    Ok(out)
}

/// Decompresses RFC-1952 Gzip bytes (supporting single-member AND concatenated/appended
/// multi-member `.gz` payloads seamlessly).
pub fn decompress_gzip(data: &[u8]) -> Result<Vec<u8>> {
    if data.is_empty() {
        return Ok(Vec::new());
    }
    if !is_gzip_magic(data) {
        return Err(Error::Config(
            "invalid Gzip header (expected magic bytes 0x1f 0x8b)".to_string(),
        ));
    }

    // Hint output capacity safely from trailing 4-byte ISIZE (clamped to 16x input or 64 MiB initial
    // reservation so untrusted trailers can never trigger huge upfront allocations).
    let hinted_cap = if data.len() >= 18 {
        let tail = &data[data.len() - 4..];
        let isize_hint = u32::from_le_bytes([tail[0], tail[1], tail[2], tail[3]]) as usize;
        isize_hint
            .max(data.len().saturating_mul(2))
            .min(data.len().saturating_mul(16).max(64 * 1024))
            .min(64 * 1024 * 1024)
    } else {
        data.len().saturating_mul(2).max(256)
    };

    let mut out = Vec::with_capacity(hinted_cap);
    let mut decoder = MultiGzDecoder::new(data);
    decoder
        .read_to_end(&mut out)
        .map_err(|e| Error::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, format!("gzip decompress failed: {e}"))))?;
    Ok(out)
}

/// Compresses raw Deflate bytes (RFC-1951).
pub fn compress_deflate(data: &[u8], level: CompressionLevel) -> Result<Vec<u8>> {
    let mut enc = DeflateEncoder::new(
        Vec::with_capacity((data.len() / 2).max(64)),
        to_flate2_level(level),
    );
    enc.write_all(data)?;
    Ok(enc.finish()?)
}

/// Decompresses raw Deflate bytes (RFC-1951).
pub fn decompress_deflate(data: &[u8]) -> Result<Vec<u8>> {
    if data.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::with_capacity(data.len().saturating_mul(2).min(64 * 1024 * 1024));
    let mut dec = DeflateDecoder::new(data);
    dec.read_to_end(&mut out)?;
    Ok(out)
}

// =============================================================================
// True O(1)-Memory Incremental Async Streaming Gzip Encoder & Multi-Member Decoder
// =============================================================================

struct GzipEncodeStreamState {
    input: ByteStream,
    encoder: Option<GzEncoder<Vec<u8>>>,
    batch_bytes: usize,
    finished: bool,
}

/// Incrementally compresses an async `ByteStream` into an RFC-1952 Gzip `ByteStream`
/// with bounded `O(batch_bytes)` RAM usage.
pub fn gzip_encode_stream(
    input: ByteStream,
    level: CompressionLevel,
    batch_bytes: usize,
) -> ByteStream {
    let target = batch_bytes.clamp(4 * 1024, 16 * 1024 * 1024);
    let enc = GzEncoder::new(Vec::with_capacity(target), to_flate2_level(level));
    let state = GzipEncodeStreamState {
        input,
        encoder: Some(enc),
        batch_bytes: target,
        finished: false,
    };

    Box::pin(stream::unfold(state, |mut st| async move {
        if st.finished {
            return None;
        }
        loop {
            match st.input.next().await {
                Some(Ok(chunk)) => {
                    if chunk.is_empty() {
                        continue;
                    }
                    let enc = st.encoder.as_mut()?;
                    if let Err(e) = enc.write_all(&chunk) {
                        st.finished = true;
                        return Some((Err(Error::Io(e)), st));
                    }
                    if enc.get_ref().len() >= st.batch_bytes {
                        let out_bytes = Bytes::from(std::mem::replace(
                            enc.get_mut(),
                            Vec::with_capacity(st.batch_bytes),
                        ));
                        return Some((Ok(out_bytes), st));
                    }
                }
                Some(Err(err)) => {
                    st.finished = true;
                    return Some((Err(err), st));
                }
                None => {
                    st.finished = true;
                    let enc = st.encoder.take()?;
                    match enc.finish() {
                        Ok(final_buf) if !final_buf.is_empty() => {
                            return Some((Ok(Bytes::from(final_buf)), st));
                        }
                        Ok(_) => return None,
                        Err(e) => return Some((Err(Error::Io(e)), st)),
                    }
                }
            }
        }
    }))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GzipStreamPhase {
    Header,
    DeflateBody,
    Trailer,
    Done,
}

struct GzipDecodeStreamState {
    input: ByteStream,
    in_buf: Vec<u8>,
    in_pos: usize,
    eof: bool,
    phase: GzipStreamPhase,
    decompress: Decompress,
    crc: Crc,
    saw_any_member: bool,
    batch_bytes: usize,
}

impl GzipDecodeStreamState {
    fn available(&self) -> &[u8] {
        &self.in_buf[self.in_pos..]
    }

    fn consume(&mut self, n: usize) {
        self.in_pos += n;
        if self.in_pos >= 64 * 1024 && self.in_pos * 2 >= self.in_buf.len() {
            self.in_buf.drain(..self.in_pos);
            self.in_pos = 0;
        } else if self.in_pos == self.in_buf.len() {
            self.in_buf.clear();
            self.in_pos = 0;
        }
    }

    /// Parses an RFC-1952 Gzip member header from `self.available()`.
    /// Returns `Ok(Some(header_len))` when complete, `Ok(None)` when more input bytes are needed.
    fn try_parse_gzip_header(&self) -> Result<Option<usize>> {
        let buf = self.available();
        if buf.len() < 10 {
            return Ok(None);
        }
        if buf[0] != 0x1f || buf[1] != 0x8b {
            return Err(Error::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "invalid Gzip member magic bytes: [{:#04x}, {:#04x}]",
                    buf[0], buf[1]
                ),
            )));
        }
        if buf[2] != 8 {
            return Err(Error::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("unsupported Gzip compression method {} (expected 8=Deflate)", buf[2]),
            )));
        }
        let flg = buf[3];
        let mut idx = 10usize;

        // FEXTRA
        if (flg & 0x04) != 0 {
            if buf.len() < idx + 2 {
                return Ok(None);
            }
            let xlen = u16::from_le_bytes([buf[idx], buf[idx + 1]]) as usize;
            idx += 2;
            if buf.len() < idx + xlen {
                return Ok(None);
            }
            idx += xlen;
        }
        // FNAME (NUL-terminated)
        if (flg & 0x08) != 0 {
            match buf[idx..].iter().position(|&b| b == 0) {
                Some(nul_off) => idx += nul_off + 1,
                None => return Ok(None),
            }
        }
        // FCOMMENT (NUL-terminated)
        if (flg & 0x10) != 0 {
            match buf[idx..].iter().position(|&b| b == 0) {
                Some(nul_off) => idx += nul_off + 1,
                None => return Ok(None),
            }
        }
        // FHCRC (2-byte header CRC16)
        if (flg & 0x02) != 0 {
            if buf.len() < idx + 2 {
                return Ok(None);
            }
            idx += 2;
        }
        Ok(Some(idx))
    }
}

/// Incrementally decompresses an async RFC-1952 Gzip `ByteStream` (supporting both single-member
/// and concatenated multi-member `.gz` streams with full CRC32 + ISIZE verification!) in bounded
/// `O(batch_bytes)` RAM!
pub fn gzip_decode_stream(input: ByteStream, batch_bytes: usize) -> ByteStream {
    let target = batch_bytes.clamp(4 * 1024, 16 * 1024 * 1024);
    let state = GzipDecodeStreamState {
        input,
        in_buf: Vec::with_capacity(target),
        in_pos: 0,
        eof: false,
        phase: GzipStreamPhase::Header,
        decompress: Decompress::new(false), // Raw deflate body inside RFC-1952 wrapper
        crc: Crc::new(),
        saw_any_member: false,
        batch_bytes: target,
    };

    Box::pin(stream::unfold(state, |mut st| async move {
        if st.phase == GzipStreamPhase::Done {
            return None;
        }

        let mut out_buf = Vec::with_capacity(st.batch_bytes);
        let mut scratch = vec![0u8; 32 * 1024];

        loop {
            match st.phase {
                GzipStreamPhase::Done => {
                    if !out_buf.is_empty() {
                        return Some((Ok(Bytes::from(out_buf)), st));
                    }
                    return None;
                }

                GzipStreamPhase::Header => {
                    if st.available().is_empty() && st.eof {
                        st.phase = GzipStreamPhase::Done;
                        if !out_buf.is_empty() {
                            return Some((Ok(Bytes::from(out_buf)), st));
                        }
                        return None;
                    }
                    match st.try_parse_gzip_header() {
                        Ok(Some(hdr_len)) => {
                            st.consume(hdr_len);
                            st.decompress.reset(false);
                            st.crc = Crc::new();
                            st.saw_any_member = true;
                            st.phase = GzipStreamPhase::DeflateBody;
                        }
                        Ok(None) => {
                            if st.eof {
                                if !st.saw_any_member && st.available().is_empty() {
                                    return None;
                                }
                                st.phase = GzipStreamPhase::Done;
                                return Some((
                                    Err(Error::Io(std::io::Error::new(
                                        std::io::ErrorKind::UnexpectedEof,
                                        "truncated Gzip header in stream",
                                    ))),
                                    st,
                                ));
                            }
                            match st.input.next().await {
                                Some(Ok(chunk)) => st.in_buf.extend_from_slice(&chunk),
                                Some(Err(e)) => {
                                    st.phase = GzipStreamPhase::Done;
                                    return Some((Err(e), st));
                                }
                                None => st.eof = true,
                            }
                        }
                        Err(e) => {
                            st.phase = GzipStreamPhase::Done;
                            return Some((Err(e), st));
                        }
                    }
                }

                GzipStreamPhase::DeflateBody => {
                    if st.available().is_empty() && !st.eof {
                        if out_buf.len() >= st.batch_bytes {
                            return Some((Ok(Bytes::from(out_buf)), st));
                        }
                        match st.input.next().await {
                            Some(Ok(chunk)) => {
                                st.in_buf.extend_from_slice(&chunk);
                                continue;
                            }
                            Some(Err(e)) => {
                                st.phase = GzipStreamPhase::Done;
                                return Some((Err(e), st));
                            }
                            None => st.eof = true,
                        }
                    }

                    let before_in = st.decompress.total_in();
                    let before_out = st.decompress.total_out();
                    let flush = if st.eof {
                        FlushDecompress::Finish
                    } else {
                        FlushDecompress::None
                    };
                    let avail = &st.in_buf[st.in_pos..];
                    let res = st.decompress.decompress(avail, &mut scratch, flush);
                    let consumed = (st.decompress.total_in() - before_in) as usize;
                    let produced = (st.decompress.total_out() - before_out) as usize;

                    if consumed > 0 {
                        st.consume(consumed);
                    }
                    if produced > 0 {
                        st.crc.update(&scratch[..produced]);
                        out_buf.extend_from_slice(&scratch[..produced]);
                    }

                    match res {
                        Ok(Status::StreamEnd) => {
                            st.phase = GzipStreamPhase::Trailer;
                        }
                        Ok(Status::Ok | Status::BufError) => {
                            if out_buf.len() >= st.batch_bytes {
                                return Some((Ok(Bytes::from(out_buf)), st));
                            }
                            if consumed == 0 && produced == 0 {
                                if st.eof {
                                    st.phase = GzipStreamPhase::Done;
                                    return Some((
                                        Err(Error::Io(std::io::Error::new(
                                            std::io::ErrorKind::UnexpectedEof,
                                            "truncated Gzip deflate stream before StreamEnd",
                                        ))),
                                        st,
                                    ));
                                }
                                match st.input.next().await {
                                    Some(Ok(chunk)) => st.in_buf.extend_from_slice(&chunk),
                                    Some(Err(e)) => {
                                        st.phase = GzipStreamPhase::Done;
                                        return Some((Err(e), st));
                                    }
                                    None => st.eof = true,
                                }
                            }
                        }
                        Err(e) => {
                            st.phase = GzipStreamPhase::Done;
                            return Some((
                                Err(Error::Io(std::io::Error::new(
                                    std::io::ErrorKind::InvalidData,
                                    format!("gzip stream inflate error: {e}"),
                                ))),
                                st,
                            ));
                        }
                    }
                }

                GzipStreamPhase::Trailer => {
                    if st.available().len() < 8 {
                        if st.eof {
                            st.phase = GzipStreamPhase::Done;
                            return Some((
                                Err(Error::Io(std::io::Error::new(
                                    std::io::ErrorKind::UnexpectedEof,
                                    "truncated 8-byte Gzip CRC32/ISIZE trailer",
                                ))),
                                st,
                            ));
                        }
                        match st.input.next().await {
                            Some(Ok(chunk)) => st.in_buf.extend_from_slice(&chunk),
                            Some(Err(e)) => {
                                st.phase = GzipStreamPhase::Done;
                                return Some((Err(e), st));
                            }
                            None => st.eof = true,
                        }
                        continue;
                    }

                    let avail = st.available();
                    let expected_crc = u32::from_le_bytes([avail[0], avail[1], avail[2], avail[3]]);
                    let expected_isize =
                        u32::from_le_bytes([avail[4], avail[5], avail[6], avail[7]]);
                    st.consume(8);

                    let actual_crc = st.crc.sum();
                    let actual_isize = st.crc.amount();
                    if actual_crc != expected_crc || actual_isize != expected_isize {
                        st.phase = GzipStreamPhase::Done;
                        return Some((
                            Err(Error::Io(std::io::Error::new(
                                std::io::ErrorKind::InvalidData,
                                format!(
                                    "gzip stream checksum mismatch: crc={actual_crc:#010x} (expected {expected_crc:#010x}), isize={actual_isize} (expected {expected_isize})"
                                ),
                            ))),
                            st,
                        ));
                    }

                    // Seamlessly loop back to `Header` to support multi-member concatenated `.gz` files!
                    st.phase = GzipStreamPhase::Header;
                    if out_buf.len() >= st.batch_bytes {
                        return Some((Ok(Bytes::from(out_buf)), st));
                    }
                }
            }
        }
    }))
}
