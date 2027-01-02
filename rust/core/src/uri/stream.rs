//! Generic streaming byte I/O (`ByteStream`, `StreamBatchConfig`) and unified zero-copy
//! `MappedBytes` (`memmap2::Mmap` on Disk, `Arc<Vec<u8>>` in RAM, `Bytes` for network streams).

use std::ops::Deref;
use std::pin::Pin;
use std::sync::Arc;

use bytes::{Bytes, BytesMut};
use futures_util::{Stream, StreamExt, stream};
#[cfg(not(target_arch = "wasm32"))]
use memmap2::Mmap;
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// Type-erased async stream of byte chunks yielded by `BaseURI::read_stream`
/// and consumed by `BaseURI::write_stream`.
pub type ByteStream = Pin<Box<dyn Stream<Item = Result<Bytes>> + Send>>;

/// Batching and memory-control configuration for generic streaming reads and writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamBatchConfig {
    /// Target chunk size in bytes per stream batch (default: 256 KiB).
    pub batch_bytes: usize,
    /// Hint for number of batches prefetched / buffered ahead (default: 4).
    pub prefetch_batches: usize,
    /// Prefer OS memory mapping (`mmap`) for disk-backed reads when available (default: true).
    pub use_mmap: bool,
    /// Flush underlying disk writers every `N` batches during streaming writes (default: 8).
    pub flush_every_batches: usize,
    /// Optional upper bound in bytes for buffered in-memory writes (default: None = unlimited).
    pub max_memory_bytes: Option<usize>,
}

impl Default for StreamBatchConfig {
    fn default() -> Self {
        Self {
            batch_bytes: 256 * 1024,
            prefetch_batches: 4,
            use_mmap: true,
            flush_every_batches: 8,
            max_memory_bytes: None,
        }
    }
}

impl StreamBatchConfig {
    /// Compact 16 KiB batch configuration suited for low-memory / fine-grained streaming.
    pub fn small() -> Self {
        Self {
            batch_bytes: 16 * 1024,
            prefetch_batches: 2,
            use_mmap: true,
            flush_every_batches: 4,
            max_memory_bytes: None,
        }
    }

    /// High-throughput 4 MiB batch configuration suited for model weight tensors and Arrow IPC files.
    pub fn large() -> Self {
        Self {
            batch_bytes: 4 * 1024 * 1024,
            prefetch_batches: 4,
            use_mmap: true,
            flush_every_batches: 4,
            max_memory_bytes: None,
        }
    }

    /// Fluent builder setting target batch chunk size in bytes.
    pub fn with_batch_bytes(mut self, bytes: usize) -> Self {
        self.batch_bytes = bytes;
        self
    }

    /// Fluent builder setting prefetch batch count.
    pub fn with_prefetch_batches(mut self, batches: usize) -> Self {
        self.prefetch_batches = batches;
        self
    }

    /// Fluent builder toggling OS `mmap` acceleration for local disk reads.
    pub fn with_mmap(mut self, use_mmap: bool) -> Self {
        self.use_mmap = use_mmap;
        self
    }

    /// Fluent builder setting periodic writer flush interval in batches.
    pub fn with_flush_every(mut self, batches: usize) -> Self {
        self.flush_every_batches = batches;
        self
    }

    /// Fluent builder capping in-memory buffered stream writes.
    pub fn with_max_memory_bytes(mut self, limit: Option<usize>) -> Self {
        self.max_memory_bytes = limit;
        self
    }

    /// Permissively clamps configuration parameters into safe runtime bounds.
    pub fn sanitized(&self) -> Self {
        Self {
            batch_bytes: self.batch_bytes.clamp(1024, 64 * 1024 * 1024),
            prefetch_batches: self.prefetch_batches.clamp(1, 64),
            use_mmap: self.use_mmap,
            flush_every_batches: self.flush_every_batches.clamp(1, 1024),
            max_memory_bytes: self.max_memory_bytes.map(|m| m.max(1024)),
        }
    }
}

/// Zero-copy unified byte view returned by `BaseURI::read_mmap`:
/// - `Mmap`: OS virtual-memory mapping for disk files (`Lrl`)
/// - `Shared`: zero-copy `Arc<Vec<u8>>` for in-process RAM (`Mrl`)
/// - `Owned`: `Bytes` fallback for network or 0-byte resources
#[derive(Clone)]
pub enum MappedBytes {
    /// OS memory-mapped disk file (zero-copy).
    #[cfg(not(target_arch = "wasm32"))]
    Mmap(Arc<Mmap>),
    /// Shared RAM store allocation (zero-copy).
    Shared(Arc<Vec<u8>>),
    /// Owned `Bytes` buffer.
    Owned(Bytes),
}

impl std::fmt::Debug for MappedBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            #[cfg(not(target_arch = "wasm32"))]
            Self::Mmap(m) => f
                .debug_struct("MappedBytes::Mmap")
                .field("len", &m.len())
                .finish(),
            Self::Shared(s) => f
                .debug_struct("MappedBytes::Shared")
                .field("len", &s.len())
                .finish(),
            Self::Owned(b) => f
                .debug_struct("MappedBytes::Owned")
                .field("len", &b.len())
                .finish(),
        }
    }
}

impl MappedBytes {
    /// Returns the underlying byte slice.
    pub fn as_slice(&self) -> &[u8] {
        match self {
            #[cfg(not(target_arch = "wasm32"))]
            Self::Mmap(m) => m.as_ref(),
            Self::Shared(s) => s.as_slice(),
            Self::Owned(b) => b.as_ref(),
        }
    }

    /// Number of bytes accessible through this mapping.
    pub fn len(&self) -> usize {
        self.as_slice().len()
    }

    /// Returns `true` if empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns `true` when backed by an OS disk `mmap`.
    pub fn is_mmap(&self) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        {
            matches!(self, Self::Mmap(_))
        }
        #[cfg(target_arch = "wasm32")]
        {
            false
        }
    }

    /// Returns `true` when backed by zero-copy `RamStore` memory.
    pub fn is_ram(&self) -> bool {
        matches!(self, Self::Shared(_))
    }

    /// Materializes an owned `Vec<u8>` copy.
    pub fn to_vec(&self) -> Vec<u8> {
        self.as_slice().to_vec()
    }

    /// Converts this mapping into a batched `ByteStream` respecting `config.batch_bytes`.
    pub fn into_stream(self, config: &StreamBatchConfig) -> ByteStream {
        let cfg = config.sanitized();
        let batch = cfg.batch_bytes;
        let total = self.len();
        Box::pin(stream::unfold((self, 0usize), move |(mapped, offset)| async move {
            if offset >= total {
                return None;
            }
            let end = (offset + batch).min(total);
            let chunk = match &mapped {
                MappedBytes::Owned(b) => b.slice(offset..end),
                #[cfg(not(target_arch = "wasm32"))]
                MappedBytes::Mmap(m) => Bytes::copy_from_slice(&m[offset..end]),
                MappedBytes::Shared(s) => Bytes::copy_from_slice(&s[offset..end]),
            };
            Some((Ok(chunk), (mapped, end)))
        }))
    }
}

impl Deref for MappedBytes {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

impl AsRef<[u8]> for MappedBytes {
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

/// Creates a batched `ByteStream` from any owned `Bytes` / `Vec<u8>` / `&[u8]`.
pub fn stream_from_bytes(data: impl Into<Bytes>, config: &StreamBatchConfig) -> ByteStream {
    MappedBytes::Owned(data.into()).into_stream(config)
}

/// Creates a batched `ByteStream` from a shared `Arc<Vec<u8>>`.
pub fn stream_from_shared(data: Arc<Vec<u8>>, config: &StreamBatchConfig) -> ByteStream {
    MappedBytes::Shared(data).into_stream(config)
}

/// Drains a `ByteStream` into a contiguous `Vec<u8>`, enforcing optional `max_bytes` cap.
pub async fn collect_stream(mut stream: ByteStream, max_bytes: Option<usize>) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res?;
        if let Some(limit) = max_bytes {
            if out.len().saturating_add(chunk.len()) > limit {
                return Err(Error::InsufficientResources(format!(
                    "byte stream exceeded max_memory_bytes limit ({limit} bytes)"
                )));
            }
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// Re-batches any arbitrary chunk stream (such as a `reqwest` HTTP stream) into uniform
/// `config.batch_bytes` chunks.
pub fn rebatch_stream<S, E>(inner: S, config: &StreamBatchConfig) -> ByteStream
where
    S: Stream<Item = std::result::Result<Bytes, E>> + Send + Unpin + 'static,
    E: Into<Error> + Send + 'static,
{
    let batch = config.sanitized().batch_bytes;
    Box::pin(stream::unfold(
        (inner, BytesMut::with_capacity(batch), false),
        move |(mut src, mut buf, mut done)| async move {
            loop {
                if buf.len() >= batch {
                    let chunk = buf.split_to(batch).freeze();
                    return Some((Ok(chunk), (src, buf, done)));
                }
                if done {
                    if !buf.is_empty() {
                        let tail = buf.split().freeze();
                        return Some((Ok(tail), (src, buf, true)));
                    }
                    return None;
                }
                match src.next().await {
                    Some(Ok(bytes)) => buf.extend_from_slice(&bytes),
                    Some(Err(err)) => return Some((Err(err.into()), (src, buf, true))),
                    None => done = true,
                }
            }
        },
    ))
}
