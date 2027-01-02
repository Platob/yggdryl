//! Adaptive Auto-Compressed Apache Arrow IPC Inter-Agent (`@A2A`) & Wire Transport (`AdaptiveArrowIpc`).
//!
//! Automatically inspects outgoing Arrow `RecordBatch`es to choose the **fastest & lightest**
//! standardized Apache Arrow IPC representation with zero user configuration:
//! 1. **Tiny payloads (`< 1 KiB`)**: Raw uncompressed Arrow IPC Stream (zero codec startup overhead).
//! 2. **Numeric / low-latency payloads (`1 KiB .. 64 KiB` or `prefer_low_latency`)**: Native Arrow IPC
//!    body buffer compression with **`CompressionType::LZ4_FRAME`** (`arrow-ipc` `"lz4"`).
//! 3. **Text / semi-structured / larger wire payloads (`>= 32 KiB` with `Utf8`/`Binary`)**: Native Arrow IPC
//!    body buffer compression with **`CompressionType::ZSTD`** (`arrow-ipc` `"zstd"`).
//! 4. **Heavy local inter-agent tables (`>= dram_offload_threshold_bytes` when `allow_dram_handle == true`)**:
//!    Zero-copy / auto-spilling **`DramPool` `URI` handle** (`mem://...` or `.dram` `mmap` `file://...`),
//!    shrinking multi-megabyte inter-agent `@A2A` wire messages to ~120 bytes!

use std::io::Cursor;
use std::sync::Arc;

use arrow_array::RecordBatch;
use arrow_ipc::CompressionType;
use arrow_ipc::writer::{IpcWriteOptions, StreamWriter};
use arrow_schema::DataType;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::table::display::{ArrowDisplay, DisplayOptions};
use crate::table::parallel::{estimate_batch_memory_bytes, global_spill_dram_pool};
use crate::table::schema_ops::upgrade_batch_timestamps_to_ns;
use crate::uri::{BaseURI, URI};

/// Arrow IPC body compression strategy chosen by [`AdaptiveArrowIpc`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IpcWireCodec {
    /// Uncompressed Arrow IPC Stream (`None`).
    Uncompressed,
    /// Native Arrow IPC `CompressionType::LZ4_FRAME` body buffer compression.
    Lz4Frame,
    /// Native Arrow IPC `CompressionType::ZSTD` body buffer compression.
    Zstd,
    /// Zero-copy / auto-spilled `DramPool` `URI` reference carrying LZ4-compressed Arrow IPC Stream.
    DramUri,
}

impl IpcWireCodec {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Uncompressed => "raw",
            Self::Lz4Frame => "lz4",
            Self::Zstd => "zstd",
            Self::DramUri => "dram_uri",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "raw" | "none" | "uncompressed" => Ok(Self::Uncompressed),
            "lz4" | "lz4_frame" => Ok(Self::Lz4Frame),
            "zstd" => Ok(Self::Zstd),
            "dram" | "dram_uri" | "uri" => Ok(Self::DramUri),
            other => Err(Error::Config(format!("unknown IpcWireCodec '{other}'"))),
        }
    }

    /// Returns the generic [`crate::media::MediaType`] describing this wire representation.
    pub fn media_type(self) -> crate::media::MediaType {
        use crate::media::{MediaType, MimeType};
        match self {
            Self::Uncompressed => MediaType::new(MimeType::ApplicationVndApacheArrowStream),
            Self::Lz4Frame => MediaType::with_compressions(
                MimeType::ApplicationVndApacheArrowStream,
                vec![MimeType::ApplicationXLz4],
            ),
            Self::Zstd => MediaType::with_compressions(
                MimeType::ApplicationVndApacheArrowStream,
                vec![MimeType::ApplicationZstd],
            ),
            Self::DramUri => MediaType::with_compressions(
                MimeType::ApplicationVndYggdrylDram,
                vec![MimeType::ApplicationXLz4],
            ),
        }
    }
}

/// Tuning options for [`AdaptiveArrowIpc`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArrowIpcWireOptions {
    /// Optional explicit codec override (`None` = zero-config adaptive selection based on size & dtypes).
    pub explicit_codec: Option<IpcWireCodec>,
    /// Favor ultra-fast `LZ4_FRAME` over `ZSTD` even on large text tables (default: `false`).
    pub prefer_low_latency: bool,
    /// Allow storing payloads `>= dram_offload_threshold_bytes` in the shared `DramPool` and sending
    /// a compact `URI` handle across local `@A2A` agents (default: `true`).
    pub allow_dram_handle: bool,
    /// Threshold in bytes above which local `@A2A` messages spill to `DramPool` `URI` handle (default: `256 KiB`).
    pub dram_offload_threshold_bytes: usize,
    /// Maximum preview rows embedded in `preview` for immediate human/LLM inspection without full decode (default: `5`).
    pub preview_rows: usize,
}

impl Default for ArrowIpcWireOptions {
    fn default() -> Self {
        Self {
            explicit_codec: None,
            prefer_low_latency: false,
            allow_dram_handle: true,
            dram_offload_threshold_bytes: 256 * 1024,
            preview_rows: 5,
        }
    }
}

impl ArrowIpcWireOptions {
    /// Forces self-contained inline Arrow IPC bytes (never emitting a local `DramPool` `URI` handle),
    /// suitable for cross-machine network RPC or disk persistence.
    pub fn inline_only() -> Self {
        Self {
            allow_dram_handle: false,
            ..Default::default()
        }
    }
}

/// Self-describing tabular Arrow IPC envelope exchanged across agents & tools.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArrowWireEnvelope {
    pub codec: IpcWireCodec,
    pub row_count: usize,
    pub column_count: usize,
    pub uncompressed_bytes: usize,
    pub wire_bytes_len: usize,
    /// Inline Arrow IPC Stream bytes (empty when `codec == IpcWireCodec::DramUri`).
    pub inline_ipc: Vec<u8>,
    /// `DramPool` `URI` string when `codec == IpcWireCodec::DramUri`.
    pub dram_uri: Option<String>,
    /// Token-minimal compact preview (`DisplayStyle::Compact`) for instant LLM reasoning.
    pub preview: String,
}

impl ArrowWireEnvelope {
    /// Returns the generic [`crate::media::MediaType`] of this tabular wire envelope.
    pub fn media_type(&self) -> crate::media::MediaType {
        self.codec.media_type()
    }
}

/// Adaptive Arrow IPC encoder/decoder optimizing inter-agent (`@A2A`) & shell tabular transfers.
pub struct AdaptiveArrowIpc;

impl AdaptiveArrowIpc {
    /// Automatically selects the optimal [`IpcWireCodec`] for `batches` based on byte size and Arrow column types!
    pub fn select_optimal_codec(
        batches: &[RecordBatch],
        options: &ArrowIpcWireOptions,
    ) -> IpcWireCodec {
        if let Some(explicit) = options.explicit_codec {
            return explicit;
        }
        let total_bytes: usize = batches.iter().map(estimate_batch_memory_bytes).sum();
        if total_bytes < 1024 {
            return IpcWireCodec::Uncompressed;
        }
        if options.allow_dram_handle && total_bytes >= options.dram_offload_threshold_bytes {
            return IpcWireCodec::DramUri;
        }
        if options.prefer_low_latency {
            return IpcWireCodec::Lz4Frame;
        }

        // Inspect schema: text/JSON/binary-heavy tables compress ~2-4x smaller with ZSTD at > 32 KiB;
        // numeric/timestamp tables fly fastest with LZ4_FRAME!
        let has_variable_width_text = batches.first().is_some_and(|b| {
            b.schema().fields().iter().any(|f| {
                matches!(
                    f.data_type(),
                    DataType::Utf8
                        | DataType::LargeUtf8
                        | DataType::Binary
                        | DataType::LargeBinary
                )
            })
        });

        if has_variable_width_text && total_bytes >= 32 * 1024 {
            #[cfg(not(target_arch = "wasm32"))]
            {
                IpcWireCodec::Zstd
            }
            #[cfg(target_arch = "wasm32")]
            {
                IpcWireCodec::Lz4Frame
            }
        } else {
            IpcWireCodec::Lz4Frame
        }
    }

    /// Encodes `batches` into standardized Apache Arrow IPC Stream bytes with native `LZ4_FRAME`,
    /// `ZSTD`, or uncompressed framing (preserving 100% of Arrow `Schema` & `Field` metadata!).
    pub fn encode_ipc_stream_bytes(batches: &[RecordBatch], codec: IpcWireCodec) -> Result<Vec<u8>> {
        if batches.is_empty() {
            return Ok(Vec::new());
        }
        let schema = batches.last().unwrap().schema();
        let write_opts = match codec {
            IpcWireCodec::Uncompressed => IpcWriteOptions::default(),
            IpcWireCodec::Lz4Frame | IpcWireCodec::DramUri => IpcWriteOptions::default()
                .try_with_compression(Some(CompressionType::LZ4_FRAME))
                .map_err(|e| Error::Cache(format!("Arrow IPC LZ4_FRAME init failed: {e}")))?,
            IpcWireCodec::Zstd => {
                #[cfg(not(target_arch = "wasm32"))]
                {
                    IpcWriteOptions::default()
                        .try_with_compression(Some(CompressionType::ZSTD))
                        .map_err(|e| Error::Cache(format!("Arrow IPC ZSTD init failed: {e}")))?
                }
                #[cfg(target_arch = "wasm32")]
                {
                    IpcWriteOptions::default()
                        .try_with_compression(Some(CompressionType::LZ4_FRAME))
                        .map_err(|e| Error::Cache(format!("Arrow IPC LZ4_FRAME fallback init failed: {e}")))?
                }
            }
        };

        let mut buf = Vec::with_capacity(1024);
        {
            let mut writer =
                StreamWriter::try_new_with_options(&mut buf, schema.as_ref(), write_opts)
                    .map_err(|e| Error::Cache(format!("Arrow IPC StreamWriter init failed: {e}")))?;
            for b in batches {
                if b.num_rows() > 0 {
                    writer
                        .write(b)
                        .map_err(|e| Error::Cache(format!("Arrow IPC StreamWriter write failed: {e}")))?;
                }
            }
            writer
                .finish()
                .map_err(|e| Error::Cache(format!("Arrow IPC StreamWriter finish failed: {e}")))?;
        }
        Ok(buf)
    }

    /// Decodes standardized Apache Arrow IPC Stream bytes (`raw`, `LZ4_FRAME`, or `ZSTD`) back into `RecordBatch`es.
    pub fn decode_ipc_stream_bytes(ipc_bytes: &[u8]) -> Result<Vec<RecordBatch>> {
        if ipc_bytes.is_empty() {
            return Ok(Vec::new());
        }
        let reader = arrow_ipc::reader::StreamReader::try_new(Cursor::new(ipc_bytes), None)
            .map_err(|e| Error::Cache(format!("Arrow IPC StreamReader init failed: {e}")))?;
        let mut out = Vec::new();
        for item in reader {
            let rb = item
                .map_err(|e| Error::Cache(format!("Arrow IPC StreamReader decode failed: {e}")))?;
            if rb.num_rows() > 0 {
                out.push(upgrade_batch_timestamps_to_ns(&rb)?);
            }
        }
        Ok(out)
    }

    /// Encodes `batches` into an [`ArrowWireEnvelope`] (automatically selecting uncompressed, `LZ4_FRAME`,
    /// `ZSTD`, or zero-copy `DramPool` `URI` handle!).
    pub async fn encode_batches(
        batches: &[RecordBatch],
        options: &ArrowIpcWireOptions,
    ) -> Result<ArrowWireEnvelope> {
        let row_count: usize = batches.iter().map(|b| b.num_rows()).sum();
        let column_count = batches.first().map_or(0, |b| b.num_columns());
        let uncompressed_bytes: usize = batches.iter().map(estimate_batch_memory_bytes).sum();

        let preview = if options.preview_rows > 0 && !batches.is_empty() {
            ArrowDisplay::render_batches(batches, &DisplayOptions::agent_compact(options.preview_rows))
        } else {
            format!("({row_count} rows × {column_count} cols)")
        };

        if batches.is_empty() || row_count == 0 {
            return Ok(ArrowWireEnvelope {
                codec: IpcWireCodec::Uncompressed,
                row_count: 0,
                column_count,
                uncompressed_bytes: 0,
                wire_bytes_len: 0,
                inline_ipc: Vec::new(),
                dram_uri: None,
                preview,
            });
        }

        let mut chosen = Self::select_optimal_codec(batches, options);
        let ipc_bytes = Self::encode_ipc_stream_bytes(batches, chosen)?;

        if chosen == IpcWireCodec::DramUri {
            if let Ok(pool) = global_spill_dram_pool() {
                let key = format!("a2a_ipc_{}", Uuid::new_v4().simple());
                if let Ok(uri) = pool.put(&key, &ipc_bytes, Some(1800)).await {
                    let uri_str = uri.to_string();
                    return Ok(ArrowWireEnvelope {
                        codec: IpcWireCodec::DramUri,
                        row_count,
                        column_count,
                        uncompressed_bytes,
                        wire_bytes_len: uri_str.len(),
                        inline_ipc: Vec::new(),
                        dram_uri: Some(uri_str),
                        preview,
                    });
                }
            }
            // Graceful fallback to inline LZ4_FRAME if DramPool unavailable
            chosen = IpcWireCodec::Lz4Frame;
        }

        let wire_len = ipc_bytes.len();
        Ok(ArrowWireEnvelope {
            codec: chosen,
            row_count,
            column_count,
            uncompressed_bytes,
            wire_bytes_len: wire_len,
            inline_ipc: ipc_bytes,
            dram_uri: None,
            preview,
        })
    }

    /// Decodes an [`ArrowWireEnvelope`] back into Arrow `RecordBatch`es (fetching zero-copy via
    /// `URI::read_mmap` when `codec == IpcWireCodec::DramUri`!).
    pub async fn decode_envelope(envelope: &ArrowWireEnvelope) -> Result<Vec<RecordBatch>> {
        if envelope.row_count == 0 {
            return Ok(Vec::new());
        }
        if envelope.codec == IpcWireCodec::DramUri {
            let uri_str = envelope.dram_uri.as_deref().ok_or_else(|| {
                Error::Agent("ArrowWireEnvelope missing dram_uri for DramUri codec".to_string())
            })?;
            let uri = URI::parse(uri_str)?;
            let mapped = uri.read_mmap().await?;
            let batches = Self::decode_ipc_stream_bytes(mapped.as_slice())?;
            drop(mapped);
            return Ok(batches);
        }
        Self::decode_ipc_stream_bytes(&envelope.inline_ipc)
    }

    /// Encodes `batches` into a single-line `@A2A`-safe wire string:
    /// `@ARROW1~<codec>~<rows>~<cols>~<hex_or_uri>~<single_line_preview>`
    /// (Notice `~` delimiter avoids any collision with `@A2A`'s `|` field separator!).
    pub async fn encode_a2a_wire_payload(
        batches: &[RecordBatch],
        options: &ArrowIpcWireOptions,
    ) -> Result<String> {
        let env = Self::encode_batches(batches, options).await?;
        let data_token = match env.codec {
            IpcWireCodec::DramUri => env.dram_uri.unwrap_or_default(),
            _ => hex::encode(&env.inline_ipc),
        };
        let flat_preview = env
            .preview
            .replace('~', "-")
            .replace('|', "/")
            .replace(['\r', '\n'], " ; ");
        Ok(format!(
            "@ARROW1~{}~{}~{}~{}~{}",
            env.codec.as_str(),
            env.row_count,
            env.column_count,
            data_token,
            flat_preview
        ))
    }

    /// Decodes a single-line `@ARROW1~...` wire payload back into `(Vec<RecordBatch>, IpcWireCodec, String)`.
    pub async fn decode_a2a_wire_payload(
        payload: &str,
    ) -> Result<(Vec<RecordBatch>, IpcWireCodec, String)> {
        let trimmed = payload.trim();
        let parts: Vec<&str> = trimmed.splitn(6, '~').collect();
        if parts.len() < 6 || parts[0] != "@ARROW1" {
            return Err(Error::Agent(
                "payload is not an @ARROW1 tabular wire frame".to_string(),
            ));
        }
        let codec = IpcWireCodec::parse(parts[1])?;
        let row_count = parts[2].parse::<usize>().unwrap_or(0);
        let column_count = parts[3].parse::<usize>().unwrap_or(0);
        let data_token = parts[4];
        let preview = parts[5].to_string();

        let env = if codec == IpcWireCodec::DramUri {
            ArrowWireEnvelope {
                codec,
                row_count,
                column_count,
                uncompressed_bytes: 0,
                wire_bytes_len: data_token.len(),
                inline_ipc: Vec::new(),
                dram_uri: Some(data_token.to_string()),
                preview: preview.clone(),
            }
        } else {
            let inline_ipc = if data_token.is_empty() {
                Vec::new()
            } else {
                hex::decode(data_token).map_err(|e| {
                    Error::Agent(format!("invalid @ARROW1 hex IPC payload: {e}"))
                })?
            };
            ArrowWireEnvelope {
                codec,
                row_count,
                column_count,
                uncompressed_bytes: 0,
                wire_bytes_len: inline_ipc.len(),
                inline_ipc,
                dram_uri: None,
                preview: preview.clone(),
            }
        };

        let batches = Self::decode_envelope(&env).await?;
        Ok((batches, codec, preview))
    }
}

/// Helper checking whether an `@A2A` payload string carries an `@ARROW1~...` tabular frame.
#[inline]
pub fn is_arrow_a2a_payload(payload: &str) -> bool {
    payload.trim_start().starts_with("@ARROW1~")
}

/// Synchronously encodes small/inline `RecordBatch`es for non-async call sites.
pub fn encode_inline_arrow_ipc_auto(
    batches: &[RecordBatch],
    prefer_low_latency: bool,
) -> Result<(Vec<u8>, IpcWireCodec)> {
    let mut opts = ArrowIpcWireOptions::inline_only();
    opts.prefer_low_latency = prefer_low_latency;
    let codec = AdaptiveArrowIpc::select_optimal_codec(batches, &opts);
    let bytes = AdaptiveArrowIpc::encode_ipc_stream_bytes(batches, codec)?;
    Ok((bytes, codec))
}

/// Re-exports `Arc` convenience for zero-copy batch sharing across local agents.
pub type SharedArrowBatches = Arc<Vec<RecordBatch>>;
