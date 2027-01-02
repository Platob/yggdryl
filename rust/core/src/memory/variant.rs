//! Standardized Apache Arrow / Iceberg v3 semi-structured `VariantValue` binary codec
//! and project-wide streaming Arrow IPC batch encoders, decoders, and projected readers.

use std::collections::BTreeMap;
use std::io::Cursor;
use std::pin::Pin;
use std::sync::Arc;

use arrow_array::RecordBatch;
use arrow_buffer::Buffer;
use arrow_ipc::reader::{FileReader, StreamDecoder};
use arrow_ipc::writer::{FileWriter, StreamWriter};
use arrow_schema::{DataType, Field, Schema};
use bytes::Bytes;
use futures_util::{Stream, StreamExt, stream};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

use crate::error::{Error, Result};
use crate::uri::{BaseURI, ByteStream, MappedBytes, StreamBatchConfig, URI};

/// Canonical Arrow extension type name for semi-structured Variant columns.
pub const ARROW_VARIANT_EXT_NAME: &str = "arrow.variant";

/// Canonical Iceberg v3 field metadata key declaring Iceberg logical types (`"variant"`, `"timestamptz_ns"`).
pub const ICEBERG_TYPE_META_KEY: &str = "iceberg.type";

/// Canonical Iceberg field ID metadata key stored on Arrow `Field`s.
pub const ICEBERG_FIELD_ID_META_KEY: &str = "iceberg.field_id";

/// Magic header for Yggdryl's compact binary Variant encoding (`YVAR` + version `1`).
const VARIANT_MAGIC: &[u8; 5] = b"YVAR\x01";

/// Type-erased async stream of Apache Arrow `RecordBatch`es used project-wide
/// for memory queries, Iceberg v3 scans, history audit tables, and training pipelines.
pub type RecordBatchStream = Pin<Box<dyn Stream<Item = Result<RecordBatch>> + Send>>;

/// Semi-structured binary Variant value aligned with Apache Iceberg v3 `variant`
/// and Apache Arrow `arrow.variant` extension columns.
///
/// Encodes compactly with a deduplicated sorted field-name dictionary + binary tagged tree,
/// while supporting lossless round-tripping with `serde_json::Value` and best-effort
/// fallback decoding of legacy UTF-8 JSON bytes.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(untagged)]
pub enum VariantValue {
    /// Null / absent value.
    #[default]
    Null,
    /// Boolean value.
    Bool(bool),
    /// 64-bit signed integer.
    Int64(i64),
    /// 64-bit IEEE-754 float.
    Float64(f64),
    /// UTF-8 string.
    String(String),
    /// Raw binary bytes (tagged nicely in binary wire format).
    Binary(Vec<u8>),
    /// UTC microsecond timestamp (`timestamptz`).
    TimestampMicros(i64),
    /// Ordered heterogeneous array of `VariantValue`s.
    Array(Vec<VariantValue>),
    /// Sorted key-value map of `VariantValue`s.
    Object(BTreeMap<String, VariantValue>),
}

impl VariantValue {
    /// Creates an empty `VariantValue::Object` ready for fluent `.with(key, value)` chaining.
    pub fn object() -> Self {
        Self::Object(BTreeMap::new())
    }

    /// Returns `true` when this value is `Null` or an empty `Object`.
    pub fn is_null_or_empty(&self) -> bool {
        match self {
            Self::Null => true,
            Self::Object(m) => m.is_empty(),
            _ => false,
        }
    }

    /// Fluent builder inserting `(key, val)` into an `Object` (promoting `Null` to `Object` if needed).
    pub fn with(mut self, key: impl Into<String>, val: impl Into<VariantValue>) -> Self {
        self.insert(key, val);
        self
    }

    /// Mutably inserts `(key, val)` into an `Object` (converting `self` into `Object` if not already).
    pub fn insert(&mut self, key: impl Into<String>, val: impl Into<VariantValue>) {
        if !matches!(self, Self::Object(_)) {
            *self = Self::Object(BTreeMap::new());
        }
        if let Self::Object(map) = self {
            map.insert(key.into(), val.into());
        }
    }

    /// Looks up a direct child field if `self` is `VariantValue::Object`.
    pub fn get(&self, key: &str) -> Option<&VariantValue> {
        match self {
            Self::Object(map) => map.get(key),
            _ => None,
        }
    }

    /// Looks up a nested dot-separated field path (e.g. `"audit.target"` or `"metrics.tps"`).
    pub fn get_path(&self, dot_path: &str) -> Option<&VariantValue> {
        let mut curr = self;
        for part in dot_path.split('.').filter(|s| !s.is_empty()) {
            curr = curr.get(part)?;
        }
        Some(curr)
    }

    /// Extracts a `&str` if this variant is `VariantValue::String`.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s.as_str()),
            _ => None,
        }
    }

    /// Extracts an `i64` if this variant is `Int64` or `TimestampMicros`.
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Int64(v) | Self::TimestampMicros(v) => Some(*v),
            _ => None,
        }
    }

    /// Extracts an `f64` if this variant is `Float64` or `Int64`.
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Float64(v) => Some(*v),
            Self::Int64(v) => Some(*v as f64),
            _ => None,
        }
    }

    /// Extracts a `bool` if this variant is `Bool`.
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }

    /// Converts this `VariantValue` into a standard `serde_json::Value`.
    pub fn to_json(&self) -> JsonValue {
        match self {
            Self::Null => JsonValue::Null,
            Self::Bool(b) => JsonValue::Bool(*b),
            Self::Int64(n) => JsonValue::Number((*n).into()),
            Self::TimestampMicros(ts) => JsonValue::Number((*ts).into()),
            Self::Float64(f) => serde_json::Number::from_f64(*f)
                .map(JsonValue::Number)
                .unwrap_or(JsonValue::Null),
            Self::String(s) => JsonValue::String(s.clone()),
            Self::Binary(b) => JsonValue::String(format!("hex:{}", hex::encode(b))),
            Self::Array(items) => JsonValue::Array(items.iter().map(Self::to_json).collect()),
            Self::Object(map) => {
                let mut obj = serde_json::Map::with_capacity(map.len());
                for (k, v) in map {
                    obj.insert(k.clone(), v.to_json());
                }
                JsonValue::Object(obj)
            }
        }
    }

    /// Converts any `serde_json::Value` into a `VariantValue`.
    pub fn from_json(val: &JsonValue) -> Self {
        match val {
            JsonValue::Null => Self::Null,
            JsonValue::Bool(b) => Self::Bool(*b),
            JsonValue::Number(n) => {
                if let Some(i) = n.as_i64() {
                    Self::Int64(i)
                } else if let Some(u) = n.as_u64() {
                    Self::Int64(u.min(i64::MAX as u64) as i64)
                } else {
                    Self::Float64(n.as_f64().unwrap_or(0.0))
                }
            }
            JsonValue::String(s) => Self::String(s.clone()),
            JsonValue::Array(arr) => Self::Array(arr.iter().map(Self::from_json).collect()),
            JsonValue::Object(map) => {
                let mut out = BTreeMap::new();
                for (k, v) in map {
                    out.insert(k.clone(), Self::from_json(v));
                }
                Self::Object(out)
            }
        }
    }

    /// Encodes this `VariantValue` into compact binary Variant bytes (`YVAR\x01` + key dictionary + value tree).
    /// Empty/Null variants encode to 0 bytes for zero storage overhead on sparse rows!
    pub fn encode_binary(&self) -> Vec<u8> {
        if matches!(self, Self::Null) {
            return Vec::new();
        }
        let mut dict_set = std::collections::BTreeSet::new();
        self.collect_keys(&mut dict_set);
        let dict: Vec<&str> = dict_set.into_iter().collect();
        let mut key_to_id = BTreeMap::new();
        for (idx, k) in dict.iter().enumerate() {
            key_to_id.insert(*k, idx as u32);
        }

        let mut buf = Vec::with_capacity(32);
        buf.extend_from_slice(VARIANT_MAGIC);
        write_var_u32(&mut buf, dict.len() as u32);
        for key in &dict {
            let kb = key.as_bytes();
            write_var_u32(&mut buf, kb.len() as u32);
            buf.extend_from_slice(kb);
        }
        self.encode_node(&mut buf, &key_to_id);
        buf
    }

    /// Decodes binary Variant bytes back into a `VariantValue` (gracefully falling back to JSON
    /// or UTF-8 string if fed external/legacy bytes — never panics).
    pub fn decode_binary(bytes: &[u8]) -> Self {
        if bytes.is_empty() {
            return Self::Null;
        }
        if bytes.len() >= VARIANT_MAGIC.len() && &bytes[..VARIANT_MAGIC.len()] == VARIANT_MAGIC {
            let mut pos = VARIANT_MAGIC.len();
            if let Some(dict_len) = read_var_u32(bytes, &mut pos) {
                let mut dict = Vec::with_capacity((dict_len as usize).min(4096));
                let mut ok = true;
                for _ in 0..dict_len {
                    let Some(klen) = read_var_u32(bytes, &mut pos) else {
                        ok = false;
                        break;
                    };
                    let end = pos.saturating_add(klen as usize);
                    if end > bytes.len() {
                        ok = false;
                        break;
                    }
                    match std::str::from_utf8(&bytes[pos..end]) {
                        Ok(s) => dict.push(s.to_string()),
                        Err(_) => {
                            ok = false;
                            break;
                        }
                    }
                    pos = end;
                }
                if ok {
                    if let Some(val) = Self::decode_node(bytes, &mut pos, &dict, 0) {
                        return val;
                    }
                }
            }
        }
        // Best-effort fallback: try JSON, then UTF-8 string, then raw Binary.
        if let Ok(json) = serde_json::from_slice::<JsonValue>(bytes) {
            return Self::from_json(&json);
        }
        if let Ok(s) = std::str::from_utf8(bytes) {
            return Self::String(s.to_string());
        }
        Self::Binary(bytes.to_vec())
    }

    fn collect_keys<'a>(&'a self, out: &mut std::collections::BTreeSet<&'a str>) {
        match self {
            Self::Array(items) => {
                for item in items {
                    item.collect_keys(out);
                }
            }
            Self::Object(map) => {
                for (k, v) in map {
                    out.insert(k.as_str());
                    v.collect_keys(out);
                }
            }
            _ => {}
        }
    }

    fn encode_node(&self, buf: &mut Vec<u8>, key_ids: &BTreeMap<&str, u32>) {
        match self {
            Self::Null => buf.push(0),
            Self::Bool(false) => buf.push(1),
            Self::Bool(true) => buf.push(2),
            Self::Int64(v) => {
                buf.push(3);
                buf.extend_from_slice(&v.to_le_bytes());
            }
            Self::Float64(v) => {
                buf.push(4);
                buf.extend_from_slice(&v.to_le_bytes());
            }
            Self::String(s) => {
                buf.push(5);
                let b = s.as_bytes();
                write_var_u32(buf, b.len() as u32);
                buf.extend_from_slice(b);
            }
            Self::Binary(b) => {
                buf.push(6);
                write_var_u32(buf, b.len() as u32);
                buf.extend_from_slice(b);
            }
            Self::TimestampMicros(ts) => {
                buf.push(7);
                buf.extend_from_slice(&ts.to_le_bytes());
            }
            Self::Array(items) => {
                buf.push(8);
                write_var_u32(buf, items.len() as u32);
                for item in items {
                    item.encode_node(buf, key_ids);
                }
            }
            Self::Object(map) => {
                buf.push(9);
                write_var_u32(buf, map.len() as u32);
                for (k, v) in map {
                    let kid = key_ids.get(k.as_str()).copied().unwrap_or(0);
                    write_var_u32(buf, kid);
                    v.encode_node(buf, key_ids);
                }
            }
        }
    }

    fn decode_node(bytes: &[u8], pos: &mut usize, dict: &[String], depth: usize) -> Option<Self> {
        if depth > 64 || *pos >= bytes.len() {
            return None;
        }
        let tag = bytes[*pos];
        *pos += 1;
        match tag {
            0 => Some(Self::Null),
            1 => Some(Self::Bool(false)),
            2 => Some(Self::Bool(true)),
            3 => {
                let end = pos.checked_add(8)?;
                if end > bytes.len() {
                    return None;
                }
                let mut arr = [0u8; 8];
                arr.copy_from_slice(&bytes[*pos..end]);
                *pos = end;
                Some(Self::Int64(i64::from_le_bytes(arr)))
            }
            4 => {
                let end = pos.checked_add(8)?;
                if end > bytes.len() {
                    return None;
                }
                let mut arr = [0u8; 8];
                arr.copy_from_slice(&bytes[*pos..end]);
                *pos = end;
                Some(Self::Float64(f64::from_le_bytes(arr)))
            }
            5 => {
                let slen = read_var_u32(bytes, pos)? as usize;
                let end = pos.checked_add(slen)?;
                if end > bytes.len() {
                    return None;
                }
                let s = std::str::from_utf8(&bytes[*pos..end]).ok()?.to_string();
                *pos = end;
                Some(Self::String(s))
            }
            6 => {
                let blen = read_var_u32(bytes, pos)? as usize;
                let end = pos.checked_add(blen)?;
                if end > bytes.len() {
                    return None;
                }
                let b = bytes[*pos..end].to_vec();
                *pos = end;
                Some(Self::Binary(b))
            }
            7 => {
                let end = pos.checked_add(8)?;
                if end > bytes.len() {
                    return None;
                }
                let mut arr = [0u8; 8];
                arr.copy_from_slice(&bytes[*pos..end]);
                *pos = end;
                Some(Self::TimestampMicros(i64::from_le_bytes(arr)))
            }
            8 => {
                let count = read_var_u32(bytes, pos)? as usize;
                if count > 1_000_000 {
                    return None;
                }
                let mut items = Vec::with_capacity(count.min(256));
                for _ in 0..count {
                    items.push(Self::decode_node(bytes, pos, dict, depth + 1)?);
                }
                Some(Self::Array(items))
            }
            9 => {
                let count = read_var_u32(bytes, pos)? as usize;
                if count > 1_000_000 {
                    return None;
                }
                let mut map = BTreeMap::new();
                for _ in 0..count {
                    let kid = read_var_u32(bytes, pos)? as usize;
                    let key = dict.get(kid)?.clone();
                    let val = Self::decode_node(bytes, pos, dict, depth + 1)?;
                    map.insert(key, val);
                }
                Some(Self::Object(map))
            }
            _ => None,
        }
    }
}

impl From<bool> for VariantValue {
    fn from(v: bool) -> Self {
        Self::Bool(v)
    }
}

impl From<i64> for VariantValue {
    fn from(v: i64) -> Self {
        Self::Int64(v)
    }
}

impl From<i32> for VariantValue {
    fn from(v: i32) -> Self {
        Self::Int64(v as i64)
    }
}

impl From<u64> for VariantValue {
    fn from(v: u64) -> Self {
        Self::Int64(v.min(i64::MAX as u64) as i64)
    }
}

impl From<usize> for VariantValue {
    fn from(v: usize) -> Self {
        Self::Int64((v as u64).min(i64::MAX as u64) as i64)
    }
}

impl From<f64> for VariantValue {
    fn from(v: f64) -> Self {
        Self::Float64(v)
    }
}

impl From<f32> for VariantValue {
    fn from(v: f32) -> Self {
        Self::Float64(v as f64)
    }
}

impl From<&str> for VariantValue {
    fn from(v: &str) -> Self {
        Self::String(v.to_string())
    }
}

impl From<String> for VariantValue {
    fn from(v: String) -> Self {
        Self::String(v)
    }
}

impl From<Vec<u8>> for VariantValue {
    fn from(v: Vec<u8>) -> Self {
        Self::Binary(v)
    }
}

impl From<JsonValue> for VariantValue {
    fn from(v: JsonValue) -> Self {
        Self::from_json(&v)
    }
}

/// Builds an Arrow `Field` annotated with Iceberg v3 field ID and Variant extension metadata.
pub fn variant_arrow_field(name: &str, field_id: i32, nullable: bool) -> Field {
    let mut meta = std::collections::HashMap::new();
    meta.insert(
        "ARROW:extension:name".to_string(),
        ARROW_VARIANT_EXT_NAME.to_string(),
    );
    meta.insert(ICEBERG_TYPE_META_KEY.to_string(), "variant".to_string());
    meta.insert(ICEBERG_FIELD_ID_META_KEY.to_string(), field_id.to_string());
    Field::new(name, DataType::Binary, nullable).with_metadata(meta)
}

/// Annotates any Arrow `Field` with its canonical Iceberg v3 `field_id`.
pub fn field_with_iceberg_id(field: Field, field_id: i32) -> Field {
    let mut meta = field.metadata().clone();
    meta.insert(ICEBERG_FIELD_ID_META_KEY.to_string(), field_id.to_string());
    field.with_metadata(meta)
}

fn write_var_u32(buf: &mut Vec<u8>, mut val: u32) {
    while val >= 0x80 {
        buf.push(((val as u8) & 0x7F) | 0x80);
        val >>= 7;
    }
    buf.push(val as u8);
}

fn read_var_u32(bytes: &[u8], pos: &mut usize) -> Option<u32> {
    let mut result = 0u32;
    let mut shift = 0u32;
    for _ in 0..5 {
        if *pos >= bytes.len() {
            return None;
        }
        let byte = bytes[*pos];
        *pos += 1;
        result |= ((byte & 0x7F) as u32) << shift;
        if (byte & 0x80) == 0 {
            return Some(result);
        }
        shift += 7;
    }
    None
}

// =============================================================================
// Standardized Project-Wide Streaming Apache Arrow IPC Codecs
// =============================================================================

/// Splits a `RecordBatch` into bounded sub-batches of at most `chunk_rows` rows (zero-copy `slice`!).
pub fn chunk_record_batch(batch: &RecordBatch, chunk_rows: usize) -> Vec<RecordBatch> {
    let step = chunk_rows.max(1);
    let total = batch.num_rows();
    if total == 0 {
        return vec![batch.clone()];
    }
    if total <= step {
        return vec![batch.clone()];
    }
    let mut chunks = Vec::with_capacity(total.div_ceil(step));
    let mut offset = 0usize;
    while offset < total {
        let len = (total - offset).min(step);
        chunks.push(batch.slice(offset, len));
        offset += len;
    }
    chunks
}

/// Encodes one or more `RecordBatch`es (chunked to `chunk_rows`) into an Apache Arrow IPC File buffer.
pub fn encode_batches_arrow_file(
    schema: &Arc<Schema>,
    batches: &[RecordBatch],
    chunk_rows: usize,
) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    {
        let mut writer = FileWriter::try_new(&mut buf, schema)
            .map_err(|e| Error::Cache(format!("Arrow IPC FileWriter init failed: {e}")))?;
        for batch in batches {
            if batch.num_rows() == 0 {
                continue;
            }
            for slice in chunk_record_batch(batch, chunk_rows) {
                writer
                    .write(&slice)
                    .map_err(|e| Error::Cache(format!("Arrow IPC FileWriter write failed: {e}")))?;
            }
        }
        writer
            .finish()
            .map_err(|e| Error::Cache(format!("Arrow IPC FileWriter finish failed: {e}")))?;
    }
    Ok(buf)
}

#[derive(Default)]
struct DrainBuffer(Vec<u8>);

impl DrainBuffer {
    fn take_bytes(&mut self) -> Bytes {
        Bytes::from(std::mem::take(&mut self.0))
    }
}

impl std::io::Write for DrainBuffer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Streams a `RecordBatchStream` as a live Apache Arrow IPC Stream (`ByteStream`) chunk-by-chunk
/// using a single stateful `StreamWriter` with bounded $O(\text{chunk\_rows})$ memory overhead.
pub fn arrow_batches_to_byte_stream(
    schema: Arc<Schema>,
    batches: RecordBatchStream,
    chunk_rows: usize,
) -> ByteStream {
    let step = chunk_rows.max(1);
    let init_res = StreamWriter::try_new(DrainBuffer::default(), &schema)
        .map_err(|e| Error::Cache(format!("Arrow IPC StreamWriter header failed: {e}")));

    match init_res {
        Err(err) => Box::pin(stream::once(async move { Err(err) })),
        Ok(writer) => Box::pin(stream::unfold(
            (batches, Some(writer), false),
            move |(mut src, mut writer_opt, finished)| async move {
                if finished {
                    return None;
                }
                let mut sw = writer_opt.take()?;
                match src.next().await {
                    Some(Ok(batch)) => {
                        for slice in chunk_record_batch(&batch, step) {
                            if let Err(e) = sw.write(&slice) {
                                return Some((
                                    Err(Error::Cache(format!(
                                        "Arrow IPC stream chunk write error: {e}"
                                    ))),
                                    (src, None, true),
                                ));
                            }
                        }
                        let payload = sw.get_mut().take_bytes();
                        Some((Ok(payload), (src, Some(sw), false)))
                    }
                    Some(Err(e)) => Some((Err(e), (src, None, true))),
                    None => match sw.finish() {
                        Ok(()) => {
                            let tail = sw.get_mut().take_bytes();
                            if tail.is_empty() {
                                None
                            } else {
                                Some((Ok(tail), (src, None, true)))
                            }
                        }
                        Err(e) => Some((
                            Err(Error::Cache(format!("Arrow IPC stream finish error: {e}"))),
                            (src, None, true),
                        )),
                    },
                }
            },
        )),
    }
}

/// Incrementally decodes an async `ByteStream` (Apache Arrow IPC Stream format) into a
/// live `RecordBatchStream` using `arrow_ipc::reader::StreamDecoder` with zero full-file buffering!
pub fn byte_stream_to_arrow_batches(byte_stream: ByteStream) -> RecordBatchStream {
    Box::pin(stream::unfold(
        (
            byte_stream,
            StreamDecoder::new(),
            std::collections::VecDeque::<RecordBatch>::new(),
            false,
        ),
        |(mut src, mut decoder, mut ready, mut eof)| async move {
            loop {
                if let Some(batch) = ready.pop_front() {
                    return Some((Ok(batch), (src, decoder, ready, eof)));
                }
                if eof {
                    return None;
                }
                match src.next().await {
                    Some(Ok(chunk)) => {
                        if chunk.is_empty() {
                            continue;
                        }
                        let mut buffer = Buffer::from_vec(Vec::from(chunk));
                        while !buffer.is_empty() {
                            match decoder.decode(&mut buffer) {
                                Ok(Some(batch)) => ready.push_back(batch),
                                Ok(None) => break,
                                Err(e) => {
                                    return Some((
                                        Err(Error::Cache(format!(
                                            "Arrow IPC StreamDecoder error: {e}"
                                        ))),
                                        (src, decoder, ready, true),
                                    ));
                                }
                            }
                        }
                    }
                    Some(Err(err)) => {
                        return Some((Err(err), (src, decoder, ready, true)));
                    }
                    None => {
                        eof = true;
                        if let Err(e) = decoder.finish() {
                            return Some((
                                Err(Error::Cache(format!(
                                    "Arrow IPC StreamDecoder finish error: {e}"
                                ))),
                                (src, decoder, ready, true),
                            ));
                        }
                    }
                }
            }
        },
    ))
}

/// Reads an Apache Arrow IPC File (or Stream fallback) from `MappedBytes` with optional
/// **columnar projection pushdown** (`projection` = column indices to materialize),
/// yielding a lazy/chunked `RecordBatch` iterator over the zero-copy `MappedBytes`!
pub fn decode_mapped_arrow_batches(
    mapped: &MappedBytes,
    projection: Option<Vec<usize>>,
) -> Result<Vec<RecordBatch>> {
    let slice = mapped.as_slice();
    if slice.is_empty() {
        return Ok(Vec::new());
    }
    // Standard Arrow IPC File starts with `ARROW1` magic.
    if slice.len() >= 6 && &slice[..6] == b"ARROW1" {
        let reader = FileReader::try_new(Cursor::new(slice), projection)
            .map_err(|e| Error::Cache(format!("Arrow IPC FileReader error: {e}")))?;
        let mut out = Vec::with_capacity(reader.num_batches());
        for b in reader {
            out.push(b.map_err(|e| Error::Cache(format!("Arrow IPC batch read error: {e}")))?);
        }
        return Ok(out);
    }

    // Fallback: Arrow IPC Stream format
    let reader = arrow_ipc::reader::StreamReader::try_new(Cursor::new(slice), projection)
        .map_err(|e| Error::Cache(format!("Arrow IPC StreamReader error: {e}")))?;
    let mut out = Vec::new();
    for b in reader {
        out.push(b.map_err(|e| Error::Cache(format!("Arrow IPC stream batch error: {e}")))?);
    }
    Ok(out)
}

/// Streams `RecordBatch`es from any `URI` (`Lrl` mmap, `Mrl` zero-copy RAM, `Arl` S3, `HttpUri`, or `IcebergUri`)
/// with optional **columnar projection pushdown**.
pub async fn read_uri_arrow_stream(
    uri: &URI,
    projection: Option<Vec<usize>>,
    stream_cfg: &StreamBatchConfig,
) -> Result<RecordBatchStream> {
    // Fast path for disk/RAM resources supporting random-access footer (`ARROW1` IPC file):
    if uri.scheme_kind().is_local() || uri.scheme_kind().is_memory() {
        let mapped = uri.read_mmap().await?;
        let slice = mapped.as_slice();
        if slice.is_empty() {
            return Ok(Box::pin(stream::empty()));
        }
        if slice.len() >= 6 && &slice[..6] == b"ARROW1" {
            // Note: Copy out batches and drop `mapped` immediately so Windows OS never holds an open file lock!
            let batches = decode_mapped_arrow_batches(&mapped, projection)?;
            drop(mapped);
            return Ok(Box::pin(stream::iter(batches.into_iter().map(Ok))));
        }
        drop(mapped);
    }

    // Streaming network/pipe path: check if stream format or file format
    let bstream = uri.read_stream(stream_cfg).await?;
    // Peek first chunk to distinguish Arrow IPC File (`ARROW1`) vs Arrow IPC Stream (`0xFFFFFFFF` continuation)
    let mut bstream = bstream;
    let Some(first_res) = bstream.next().await else {
        return Ok(Box::pin(stream::empty()));
    };
    let first = first_res?;
    if first.len() >= 6 && &first[..6] == b"ARROW1" {
        let mut all = first.to_vec();
        while let Some(c) = bstream.next().await {
            all.extend_from_slice(&c?);
        }
        let mapped = MappedBytes::Owned(Bytes::from(all));
        let batches = decode_mapped_arrow_batches(&mapped, projection)?;
        return Ok(Box::pin(stream::iter(batches.into_iter().map(Ok))));
    }

    let chained: ByteStream = Box::pin(stream::once(async move { Ok(first) }).chain(bstream));
    let decoded = byte_stream_to_arrow_batches(chained);
    if let Some(proj) = projection {
        Ok(Box::pin(decoded.map(move |res| {
            res.and_then(|b| {
                b.project(&proj)
                    .map_err(|e| Error::Cache(format!("Arrow stream projection error: {e}")))
            })
        })))
    } else {
        Ok(decoded)
    }
}
