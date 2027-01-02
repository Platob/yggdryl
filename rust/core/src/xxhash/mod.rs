//! High-Throughput SIMD-Accelerated XXH3 & XXH64 Hashing (`xxh3_64`, `xxh3_128`, `xxh64`),
//! Streaming [`Xxh3StreamHasher`] / [`hash_byte_stream_xxh3`], and Vectorized Apache Arrow
//! Column & Composite Row Hashing ([`hash_arrow_array_xxh3`], [`hash_record_batch_rows_xxh3`]).
//!
//! Portable across both native (`x86_64` AVX2/SSE2, `aarch64` NEON) and `wasm32-wasip1` targets.

use std::fmt;
use std::hash::Hasher;

use arrow_array::builder::UInt64Builder;
use arrow_array::{
    Array, BinaryArray, BooleanArray, Date32Array, Date64Array, FixedSizeBinaryArray,
    FixedSizeListArray, Float32Array, Float64Array, Int8Array, Int16Array, Int32Array, Int64Array,
    LargeBinaryArray, LargeListArray, LargeStringArray, ListArray, RecordBatch, StringArray,
    StructArray, TimestampMicrosecondArray, TimestampMillisecondArray, TimestampNanosecondArray,
    TimestampSecondArray, UInt8Array, UInt16Array, UInt32Array, UInt64Array,
};
use arrow_schema::{DataType, TimeUnit};
use futures_util::StreamExt;
use xxhash_rust::xxh3::Xxh3;

use crate::error::{Error, Result};
use crate::iceberg::{NANOS_PER_MICRO, NANOS_PER_MILLI, NANOS_PER_SEC};
use crate::table::resolve_column_index;
use crate::uri::ByteStream;

/// Canonical quiet `f32` `NaN` bit representation so all `NaN` payloads hash identically.
const CANONICAL_F32_NAN_BITS: u32 = 0x7FC0_0000;

/// Canonical quiet `f64` `NaN` bit representation so all `NaN` payloads hash identically.
const CANONICAL_F64_NAN_BITS: u64 = 0x7FF8_0000_0000_0000;

/// Distinct domain tag mixed into null column slots during composite row/struct/list hashing.
const NULL_SLOT_TAG_MIX: u64 = 0x4E55_4C4C_5F54_4147;

/// Computes an unseeded 64-bit XXH3 digest over `bytes`.
#[inline]
pub fn xxh3_64(bytes: &[u8]) -> u64 {
    xxhash_rust::xxh3::xxh3_64(bytes)
}

/// Computes a seeded 64-bit XXH3 digest over `bytes` with `seed`.
#[inline]
pub fn xxh3_64_seeded(bytes: &[u8], seed: u64) -> u64 {
    xxhash_rust::xxh3::xxh3_64_with_seed(bytes, seed)
}

/// Computes an unseeded 128-bit XXH3 digest over `bytes`.
#[inline]
pub fn xxh3_128(bytes: &[u8]) -> u128 {
    xxhash_rust::xxh3::xxh3_128(bytes)
}

/// Computes a seeded 128-bit XXH3 digest over `bytes` with `seed`.
#[inline]
pub fn xxh3_128_seeded(bytes: &[u8], seed: u64) -> u128 {
    xxhash_rust::xxh3::xxh3_128_with_seed(bytes, seed)
}

/// Computes a 64-bit classic XXH64 digest over `bytes` with `seed`.
#[inline]
pub fn xxh64(bytes: &[u8], seed: u64) -> u64 {
    xxhash_rust::xxh64::xxh64(bytes, seed)
}

/// Formats the unseeded 64-bit XXH3 digest of `bytes` as a 16-character lowercase hex string.
#[inline]
pub fn xxh3_64_hex(bytes: &[u8]) -> String {
    format!("{:016x}", xxh3_64(bytes))
}

/// Formats the unseeded 128-bit XXH3 digest of `bytes` as a 32-character lowercase hex string.
#[inline]
pub fn xxh3_128_hex(bytes: &[u8]) -> String {
    format!("{:032x}", xxh3_128(bytes))
}

/// Incremental streaming XXH3 hasher producing bit-identical 64-bit and 128-bit digests
/// to one-shot [`xxh3_64_seeded`] and [`xxh3_128_seeded`] across arbitrary chunk boundaries.
#[derive(Clone)]
pub struct Xxh3StreamHasher {
    inner: Box<Xxh3>,
    bytes_hashed: u64,
    seed: u64,
}

impl Xxh3StreamHasher {
    /// Creates a new unseeded (`seed = 0`) streaming XXH3 hasher.
    pub fn new() -> Self {
        Self {
            inner: Box::new(Xxh3::new()),
            bytes_hashed: 0,
            seed: 0,
        }
    }

    /// Creates a new streaming XXH3 hasher initialized with `seed`.
    pub fn with_seed(seed: u64) -> Self {
        let inner = if seed == 0 {
            Box::new(Xxh3::new())
        } else {
            Box::new(Xxh3::with_seed(seed))
        };
        Self {
            inner,
            bytes_hashed: 0,
            seed,
        }
    }

    /// Feeds `chunk` into the incremental XXH3 state.
    #[inline]
    pub fn update(&mut self, chunk: &[u8]) {
        if !chunk.is_empty() {
            self.inner.update(chunk);
            self.bytes_hashed = self.bytes_hashed.saturating_add(chunk.len() as u64);
        }
    }

    /// Finalizes and returns the 64-bit XXH3 digest without consuming or resetting the state.
    #[inline]
    pub fn finish_64(&self) -> u64 {
        self.inner.digest()
    }

    /// Finalizes and returns the 128-bit XXH3 digest without consuming or resetting the state.
    #[inline]
    pub fn finish_128(&self) -> u128 {
        self.inner.digest128()
    }

    /// Total number of bytes fed via [`Self::update`] since creation or last [`Self::reset`].
    #[inline]
    pub fn bytes_hashed(&self) -> u64 {
        self.bytes_hashed
    }

    /// Seed value this streaming hasher was initialized with.
    #[inline]
    pub fn seed(&self) -> u64 {
        self.seed
    }

    /// Resets the streaming state back to zero bytes while preserving the configured seed.
    pub fn reset(&mut self) {
        self.inner.reset();
        self.bytes_hashed = 0;
    }
}

impl Default for Xxh3StreamHasher {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for Xxh3StreamHasher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Xxh3StreamHasher")
            .field("seed", &self.seed)
            .field("bytes_hashed", &self.bytes_hashed)
            .finish()
    }
}

impl Hasher for Xxh3StreamHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.finish_64()
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        self.update(bytes);
    }
}

/// Incrementally hashes an async [`ByteStream`] with XXH3 (`seed`) without buffering the full
/// stream in memory, returning `(hash64, hash128, total_bytes)`.
pub async fn hash_byte_stream_xxh3(mut stream: ByteStream, seed: u64) -> Result<(u64, u128, u64)> {
    let mut hasher = Xxh3StreamHasher::with_seed(seed);
    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res?;
        hasher.update(&chunk);
    }
    Ok((
        hasher.finish_64(),
        hasher.finish_128(),
        hasher.bytes_hashed(),
    ))
}

// =============================================================================
// Vectorized Apache Arrow Array & RecordBatch Row Hashing
// =============================================================================

#[inline]
fn canonical_f32_bits(v: f32) -> u32 {
    if v == 0.0 {
        0.0f32.to_bits()
    } else if v.is_nan() {
        CANONICAL_F32_NAN_BITS
    } else {
        v.to_bits()
    }
}

#[inline]
fn canonical_f64_bits(v: f64) -> u64 {
    if v == 0.0 {
        0.0f64.to_bits()
    } else if v.is_nan() {
        CANONICAL_F64_NAN_BITS
    } else {
        v.to_bits()
    }
}

#[inline]
fn mix_column_seed(base_seed: u64, slot_index: u64) -> u64 {
    let mut x = base_seed.wrapping_add(slot_index.wrapping_add(1).wrapping_mul(0x9E37_79B9_7F4A_7C15));
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

macro_rules! hash_primitive_array {
    ($arr:expr, $seed:expr, $map_fn:expr) => {{
        let arr = $arr;
        let len = arr.len();
        if arr.null_count() == 0 {
            let mut out = Vec::with_capacity(len);
            for &v in arr.values() {
                let bytes = ($map_fn)(v);
                out.push(xxh3_64_seeded(&bytes, $seed));
            }
            Ok(UInt64Array::from(out))
        } else {
            let mut builder = UInt64Builder::with_capacity(len);
            for i in 0..len {
                if arr.is_null(i) {
                    builder.append_null();
                } else {
                    let bytes = ($map_fn)(arr.value(i));
                    builder.append_value(xxh3_64_seeded(&bytes, $seed));
                }
            }
            Ok(builder.finish())
        }
    }};
}

/// Computes a vectorized per-element 64-bit XXH3 hash over any Apache Arrow [`Array`].
///
/// - Preserves nullability (`array.is_null(i)` -> `None` in the returned [`UInt64Array`]).
/// - Canonicalizes floating-point `-0.0 -> +0.0` and distinct `NaN` bit patterns so semantically
///   equal IEEE-754 floats always produce identical digests.
/// - Normalizes `Timestamp(Second | Millisecond | Microsecond | Nanosecond, _)` values to 64-bit
///   nanoseconds (`i64`) so identical instants hash identically across timestamp precisions.
/// - Recursively vector-hashes nested `List`, `LargeList`, `FixedSizeList`, and `Struct` arrays,
///   with a fallback via `arrow_cast::cast(array, &DataType::Utf8)` for exotic Arrow types.
pub fn hash_arrow_array_xxh3(array: &dyn Array, seed: u64) -> Result<UInt64Array> {
    let len = array.len();
    if len == 0 {
        return Ok(UInt64Array::from(Vec::<u64>::new()));
    }

    match array.data_type() {
        DataType::Null => {
            let mut builder = UInt64Builder::with_capacity(len);
            for _ in 0..len {
                builder.append_null();
            }
            Ok(builder.finish())
        }
        DataType::Boolean => {
            let arr = array
                .as_any()
                .downcast_ref::<BooleanArray>()
                .ok_or_else(|| Error::Engine("failed to downcast BooleanArray".to_string()))?;
            if arr.null_count() == 0 {
                let mut out = Vec::with_capacity(len);
                for i in 0..len {
                    out.push(xxh3_64_seeded(&[u8::from(arr.value(i))], seed));
                }
                Ok(UInt64Array::from(out))
            } else {
                let mut builder = UInt64Builder::with_capacity(len);
                for i in 0..len {
                    if arr.is_null(i) {
                        builder.append_null();
                    } else {
                        builder.append_value(xxh3_64_seeded(&[u8::from(arr.value(i))], seed));
                    }
                }
                Ok(builder.finish())
            }
        }
        DataType::Int8 => {
            let arr = array
                .as_any()
                .downcast_ref::<Int8Array>()
                .ok_or_else(|| Error::Engine("failed to downcast Int8Array".to_string()))?;
            hash_primitive_array!(arr, seed, |v: i8| v.to_le_bytes())
        }
        DataType::Int16 => {
            let arr = array
                .as_any()
                .downcast_ref::<Int16Array>()
                .ok_or_else(|| Error::Engine("failed to downcast Int16Array".to_string()))?;
            hash_primitive_array!(arr, seed, |v: i16| v.to_le_bytes())
        }
        DataType::Int32 => {
            let arr = array
                .as_any()
                .downcast_ref::<Int32Array>()
                .ok_or_else(|| Error::Engine("failed to downcast Int32Array".to_string()))?;
            hash_primitive_array!(arr, seed, |v: i32| v.to_le_bytes())
        }
        DataType::Int64 => {
            let arr = array
                .as_any()
                .downcast_ref::<Int64Array>()
                .ok_or_else(|| Error::Engine("failed to downcast Int64Array".to_string()))?;
            hash_primitive_array!(arr, seed, |v: i64| v.to_le_bytes())
        }
        DataType::UInt8 => {
            let arr = array
                .as_any()
                .downcast_ref::<UInt8Array>()
                .ok_or_else(|| Error::Engine("failed to downcast UInt8Array".to_string()))?;
            hash_primitive_array!(arr, seed, |v: u8| v.to_le_bytes())
        }
        DataType::UInt16 => {
            let arr = array
                .as_any()
                .downcast_ref::<UInt16Array>()
                .ok_or_else(|| Error::Engine("failed to downcast UInt16Array".to_string()))?;
            hash_primitive_array!(arr, seed, |v: u16| v.to_le_bytes())
        }
        DataType::UInt32 => {
            let arr = array
                .as_any()
                .downcast_ref::<UInt32Array>()
                .ok_or_else(|| Error::Engine("failed to downcast UInt32Array".to_string()))?;
            hash_primitive_array!(arr, seed, |v: u32| v.to_le_bytes())
        }
        DataType::UInt64 => {
            let arr = array
                .as_any()
                .downcast_ref::<UInt64Array>()
                .ok_or_else(|| Error::Engine("failed to downcast UInt64Array".to_string()))?;
            hash_primitive_array!(arr, seed, |v: u64| v.to_le_bytes())
        }
        DataType::Float32 => {
            let arr = array
                .as_any()
                .downcast_ref::<Float32Array>()
                .ok_or_else(|| Error::Engine("failed to downcast Float32Array".to_string()))?;
            hash_primitive_array!(arr, seed, |v: f32| canonical_f32_bits(v).to_le_bytes())
        }
        DataType::Float64 => {
            let arr = array
                .as_any()
                .downcast_ref::<Float64Array>()
                .ok_or_else(|| Error::Engine("failed to downcast Float64Array".to_string()))?;
            hash_primitive_array!(arr, seed, |v: f64| canonical_f64_bits(v).to_le_bytes())
        }
        DataType::Timestamp(TimeUnit::Nanosecond, _) => {
            let arr = array
                .as_any()
                .downcast_ref::<TimestampNanosecondArray>()
                .ok_or_else(|| {
                    Error::Engine("failed to downcast TimestampNanosecondArray".to_string())
                })?;
            hash_primitive_array!(arr, seed, |v: i64| v.to_le_bytes())
        }
        DataType::Timestamp(TimeUnit::Microsecond, _) => {
            let arr = array
                .as_any()
                .downcast_ref::<TimestampMicrosecondArray>()
                .ok_or_else(|| {
                    Error::Engine("failed to downcast TimestampMicrosecondArray".to_string())
                })?;
            hash_primitive_array!(arr, seed, |v: i64| {
                v.saturating_mul(NANOS_PER_MICRO).to_le_bytes()
            })
        }
        DataType::Timestamp(TimeUnit::Millisecond, _) => {
            let arr = array
                .as_any()
                .downcast_ref::<TimestampMillisecondArray>()
                .ok_or_else(|| {
                    Error::Engine("failed to downcast TimestampMillisecondArray".to_string())
                })?;
            hash_primitive_array!(arr, seed, |v: i64| {
                v.saturating_mul(NANOS_PER_MILLI).to_le_bytes()
            })
        }
        DataType::Timestamp(TimeUnit::Second, _) => {
            let arr = array
                .as_any()
                .downcast_ref::<TimestampSecondArray>()
                .ok_or_else(|| {
                    Error::Engine("failed to downcast TimestampSecondArray".to_string())
                })?;
            hash_primitive_array!(arr, seed, |v: i64| {
                v.saturating_mul(NANOS_PER_SEC).to_le_bytes()
            })
        }
        DataType::Date32 => {
            let arr = array
                .as_any()
                .downcast_ref::<Date32Array>()
                .ok_or_else(|| Error::Engine("failed to downcast Date32Array".to_string()))?;
            hash_primitive_array!(arr, seed, |v: i32| v.to_le_bytes())
        }
        DataType::Date64 => {
            let arr = array
                .as_any()
                .downcast_ref::<Date64Array>()
                .ok_or_else(|| Error::Engine("failed to downcast Date64Array".to_string()))?;
            hash_primitive_array!(arr, seed, |v: i64| v.to_le_bytes())
        }
        DataType::Utf8 => {
            let arr = array
                .as_any()
                .downcast_ref::<StringArray>()
                .ok_or_else(|| Error::Engine("failed to downcast StringArray".to_string()))?;
            if arr.null_count() == 0 {
                let mut out = Vec::with_capacity(len);
                for i in 0..len {
                    out.push(xxh3_64_seeded(arr.value(i).as_bytes(), seed));
                }
                Ok(UInt64Array::from(out))
            } else {
                let mut builder = UInt64Builder::with_capacity(len);
                for i in 0..len {
                    if arr.is_null(i) {
                        builder.append_null();
                    } else {
                        builder.append_value(xxh3_64_seeded(arr.value(i).as_bytes(), seed));
                    }
                }
                Ok(builder.finish())
            }
        }
        DataType::LargeUtf8 => {
            let arr = array
                .as_any()
                .downcast_ref::<LargeStringArray>()
                .ok_or_else(|| Error::Engine("failed to downcast LargeStringArray".to_string()))?;
            if arr.null_count() == 0 {
                let mut out = Vec::with_capacity(len);
                for i in 0..len {
                    out.push(xxh3_64_seeded(arr.value(i).as_bytes(), seed));
                }
                Ok(UInt64Array::from(out))
            } else {
                let mut builder = UInt64Builder::with_capacity(len);
                for i in 0..len {
                    if arr.is_null(i) {
                        builder.append_null();
                    } else {
                        builder.append_value(xxh3_64_seeded(arr.value(i).as_bytes(), seed));
                    }
                }
                Ok(builder.finish())
            }
        }
        DataType::Binary => {
            let arr = array
                .as_any()
                .downcast_ref::<BinaryArray>()
                .ok_or_else(|| Error::Engine("failed to downcast BinaryArray".to_string()))?;
            if arr.null_count() == 0 {
                let mut out = Vec::with_capacity(len);
                for i in 0..len {
                    out.push(xxh3_64_seeded(arr.value(i), seed));
                }
                Ok(UInt64Array::from(out))
            } else {
                let mut builder = UInt64Builder::with_capacity(len);
                for i in 0..len {
                    if arr.is_null(i) {
                        builder.append_null();
                    } else {
                        builder.append_value(xxh3_64_seeded(arr.value(i), seed));
                    }
                }
                Ok(builder.finish())
            }
        }
        DataType::LargeBinary => {
            let arr = array
                .as_any()
                .downcast_ref::<LargeBinaryArray>()
                .ok_or_else(|| Error::Engine("failed to downcast LargeBinaryArray".to_string()))?;
            if arr.null_count() == 0 {
                let mut out = Vec::with_capacity(len);
                for i in 0..len {
                    out.push(xxh3_64_seeded(arr.value(i), seed));
                }
                Ok(UInt64Array::from(out))
            } else {
                let mut builder = UInt64Builder::with_capacity(len);
                for i in 0..len {
                    if arr.is_null(i) {
                        builder.append_null();
                    } else {
                        builder.append_value(xxh3_64_seeded(arr.value(i), seed));
                    }
                }
                Ok(builder.finish())
            }
        }
        DataType::FixedSizeBinary(_) => {
            let arr = array
                .as_any()
                .downcast_ref::<FixedSizeBinaryArray>()
                .ok_or_else(|| {
                    Error::Engine("failed to downcast FixedSizeBinaryArray".to_string())
                })?;
            if arr.null_count() == 0 {
                let mut out = Vec::with_capacity(len);
                for i in 0..len {
                    out.push(xxh3_64_seeded(arr.value(i), seed));
                }
                Ok(UInt64Array::from(out))
            } else {
                let mut builder = UInt64Builder::with_capacity(len);
                for i in 0..len {
                    if arr.is_null(i) {
                        builder.append_null();
                    } else {
                        builder.append_value(xxh3_64_seeded(arr.value(i), seed));
                    }
                }
                Ok(builder.finish())
            }
        }
        DataType::List(_) => {
            let list = array
                .as_any()
                .downcast_ref::<ListArray>()
                .ok_or_else(|| Error::Engine("failed to downcast ListArray".to_string()))?;
            let elem_seed = mix_column_seed(seed, 0x4C49_5354);
            let child_hashes = hash_arrow_array_xxh3(list.values().as_ref(), elem_seed)?;
            let offsets = list.value_offsets();
            let null_sentinel = mix_column_seed(seed, NULL_SLOT_TAG_MIX);
            let mut builder = UInt64Builder::with_capacity(len);
            let mut scratch = Vec::new();
            for (i, win) in offsets.windows(2).enumerate() {
                if list.is_null(i) {
                    builder.append_null();
                } else {
                    let start = win[0].max(0) as usize;
                    let end = win[1].max(0) as usize;
                    builder.append_value(hash_child_slice(
                        &child_hashes,
                        start,
                        end,
                        seed,
                        null_sentinel,
                        &mut scratch,
                    ));
                }
            }
            Ok(builder.finish())
        }
        DataType::LargeList(_) => {
            let list = array
                .as_any()
                .downcast_ref::<LargeListArray>()
                .ok_or_else(|| Error::Engine("failed to downcast LargeListArray".to_string()))?;
            let elem_seed = mix_column_seed(seed, 0x4C4C_5354);
            let child_hashes = hash_arrow_array_xxh3(list.values().as_ref(), elem_seed)?;
            let offsets = list.value_offsets();
            let null_sentinel = mix_column_seed(seed, NULL_SLOT_TAG_MIX);
            let mut builder = UInt64Builder::with_capacity(len);
            let mut scratch = Vec::new();
            for (i, win) in offsets.windows(2).enumerate() {
                if list.is_null(i) {
                    builder.append_null();
                } else {
                    let start = win[0].max(0) as usize;
                    let end = win[1].max(0) as usize;
                    builder.append_value(hash_child_slice(
                        &child_hashes,
                        start,
                        end,
                        seed,
                        null_sentinel,
                        &mut scratch,
                    ));
                }
            }
            Ok(builder.finish())
        }
        DataType::FixedSizeList(_, _) => {
            let list = array
                .as_any()
                .downcast_ref::<FixedSizeListArray>()
                .ok_or_else(|| {
                    Error::Engine("failed to downcast FixedSizeListArray".to_string())
                })?;
            let elem_seed = mix_column_seed(seed, 0x4653_4C54);
            let child_hashes = hash_arrow_array_xxh3(list.values().as_ref(), elem_seed)?;
            let stride = list.value_length().max(0) as usize;
            let null_sentinel = mix_column_seed(seed, NULL_SLOT_TAG_MIX);
            let mut builder = UInt64Builder::with_capacity(len);
            let mut scratch = Vec::with_capacity(8 + stride * 9);
            for i in 0..len {
                if list.is_null(i) {
                    builder.append_null();
                } else {
                    let start = list.value_offset_at(i);
                    let end = start.saturating_add(stride);
                    builder.append_value(hash_child_slice(
                        &child_hashes,
                        start,
                        end,
                        seed,
                        null_sentinel,
                        &mut scratch,
                    ));
                }
            }
            Ok(builder.finish())
        }
        DataType::Struct(_) => {
            let st = array
                .as_any()
                .downcast_ref::<StructArray>()
                .ok_or_else(|| Error::Engine("failed to downcast StructArray".to_string()))?;
            let child_hashes: Vec<UInt64Array> = st
                .columns()
                .iter()
                .enumerate()
                .map(|(idx, col)| {
                    hash_arrow_array_xxh3(col.as_ref(), mix_column_seed(seed, idx as u64))
                })
                .collect::<Result<Vec<_>>>()?;
            let mut builder = UInt64Builder::with_capacity(len);
            let mut row_buf = vec![0u8; child_hashes.len() * 9];
            for row in 0..len {
                if st.is_null(row) {
                    builder.append_null();
                } else {
                    builder.append_value(combine_row_column_hashes(
                        &child_hashes,
                        row,
                        seed,
                        &mut row_buf,
                    ));
                }
            }
            Ok(builder.finish())
        }
        other => {
            let casted = arrow_cast::cast(array, &DataType::Utf8).map_err(|e| {
                Error::Engine(format!(
                    "hash_arrow_array_xxh3 fallback cast to Utf8 failed for {other:?}: {e}"
                ))
            })?;
            hash_arrow_array_xxh3(casted.as_ref(), seed)
        }
    }
}

#[inline]
fn hash_child_slice(
    child_hashes: &UInt64Array,
    start: usize,
    end: usize,
    seed: u64,
    null_sentinel: u64,
    scratch: &mut Vec<u8>,
) -> u64 {
    let clamped_end = end.min(child_hashes.len());
    let clamped_start = start.min(clamped_end);
    let count = clamped_end - clamped_start;
    scratch.clear();
    scratch.reserve(8 + count * 9);
    scratch.extend_from_slice(&(count as u64).to_le_bytes());
    for idx in clamped_start..clamped_end {
        if child_hashes.is_null(idx) {
            scratch.push(0x00);
            scratch.extend_from_slice(&null_sentinel.to_le_bytes());
        } else {
            scratch.push(0x01);
            scratch.extend_from_slice(&child_hashes.value(idx).to_le_bytes());
        }
    }
    xxh3_64_seeded(scratch, seed)
}

#[inline]
fn combine_row_column_hashes(
    col_hashes: &[UInt64Array],
    row: usize,
    seed: u64,
    row_buf: &mut [u8],
) -> u64 {
    for (slot, col_arr) in col_hashes.iter().enumerate() {
        let off = slot * 9;
        if col_arr.is_null(row) {
            row_buf[off] = 0x00;
            let sentinel = mix_column_seed(seed, (slot as u64) ^ NULL_SLOT_TAG_MIX);
            row_buf[off + 1..off + 9].copy_from_slice(&sentinel.to_le_bytes());
        } else {
            row_buf[off] = 0x01;
            row_buf[off + 1..off + 9].copy_from_slice(&col_arr.value(row).to_le_bytes());
        }
    }
    xxh3_64_seeded(row_buf, seed)
}

/// Computes a deterministic non-null composite 64-bit XXH3 row digest for every row
/// `0..batch.num_rows()` across `columns` (resolved via Yggdryl's 3-pass exact ->
/// case-insensitive -> `snake_case` resolver when `Some`, or all columns when `None`).
///
/// Null cells mix a distinct `0x00` tag + slot sentinel (versus `0x01` + column digest for
/// non-null cells) so every row produces a deterministic, non-null `u64` digest.
pub fn hash_record_batch_rows_xxh3(
    batch: &RecordBatch,
    columns: Option<&[String]>,
    seed: u64,
) -> Result<UInt64Array> {
    let schema = batch.schema();
    let col_indices: Vec<usize> = match columns {
        Some(names) => {
            let mut resolved = Vec::with_capacity(names.len());
            for name in names {
                let idx = resolve_column_index(schema.as_ref(), name).ok_or_else(|| {
                    Error::Config(format!(
                        "hash_record_batch_rows_xxh3: column '{name}' not found in schema (fields: [{}])",
                        schema
                            .fields()
                            .iter()
                            .map(|f| f.name().as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ))
                })?;
                resolved.push(idx);
            }
            resolved
        }
        None => (0..batch.num_columns()).collect(),
    };

    let nrows = batch.num_rows();
    if nrows == 0 {
        return Ok(UInt64Array::from(Vec::<u64>::new()));
    }
    if col_indices.is_empty() {
        let empty_digest = xxh3_64_seeded(&[], seed);
        return Ok(UInt64Array::from(vec![empty_digest; nrows]));
    }

    let col_hashes: Vec<UInt64Array> = col_indices
        .iter()
        .enumerate()
        .map(|(slot, &col_idx)| {
            hash_arrow_array_xxh3(
                batch.column(col_idx).as_ref(),
                mix_column_seed(seed, slot as u64),
            )
        })
        .collect::<Result<Vec<_>>>()?;

    let mut out = Vec::with_capacity(nrows);
    let mut row_buf = vec![0u8; col_hashes.len() * 9];
    for row in 0..nrows {
        out.push(combine_row_column_hashes(&col_hashes, row, seed, &mut row_buf));
    }
    Ok(UInt64Array::from(out))
}
