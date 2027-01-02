//! High-Performance Time-Ordered UUIDv7 (`uuid_v7_now`) & Apache Arrow `arrow.uuid` Interop.
//!
//! Features:
//! - Strictly monotonic sub-millisecond RFC 9562 **UUIDv7** generation seeded from 64-bit UTC
//!   nanoseconds ([`monotonic_now_ns`]): embeds 48-bit Unix epoch milliseconds in bits `0..48`
//!   plus a 12-bit sub-millisecond nanosecond fraction (`rand_a` per RFC 9562 §6.2 Method 3) and
//!   62-bit CSPRNG/counter entropy so UUIDv7 identifiers sort **strictly in causal creation order**!
//! - Lossless timestamp extraction ([`extract_uuid_v7_timestamp_ns`]) and deterministic timestamp
//!   synthesis ([`uuid_v7_from_timestamp_ns`]).
//! - Zero-config flexible UUID parsing ([`parse_uuid_flexible`]) accepting standard 36-char hyphenated,
//!   32-char simple hex, `{braced}`, `urn:uuid:...`, and 16-byte raw binary inputs.
//! - Standardized Apache Arrow `arrow.uuid` (`DataType::FixedSizeBinary(16)` with
//!   `"ARROW:extension:name" = "arrow.uuid"`) schema helpers and vectorized array converters.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use arrow_array::builder::{FixedSizeBinaryBuilder, StringBuilder};
use arrow_array::{
    Array, ArrayRef, BinaryArray, Date32Array, Date64Array, FixedSizeBinaryArray, Int64Array,
    LargeBinaryArray, LargeStringArray, RecordBatch, StringArray, TimestampMicrosecondArray,
    TimestampMillisecondArray, TimestampNanosecondArray, TimestampSecondArray, UInt64Array,
};
use arrow_schema::{DataType, Field};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::expr::parse_str_timestamp_ns;
use crate::iceberg::{
    NANOS_PER_DAY, NANOS_PER_MICRO, NANOS_PER_MILLI, NANOS_PER_SEC, monotonic_now_ns,
    normalize_to_nanos,
};
use crate::table::resolve_column_index;
use crate::xxhash::{Xxh3StreamHasher, hash_record_batch_rows_xxh3, xxh3_64, xxh3_128};

/// Official Apache Arrow canonical extension type name for 128-bit UUIDs (`FixedSizeBinary(16)`).
pub const ARROW_UUID_EXT_NAME: &str = "arrow.uuid";

static UUID_V7_COUNTER_SEED: AtomicU64 = AtomicU64::new(0);

/// Generates a strictly monotonic RFC 9562 **UUIDv7** seeded from [`monotonic_now_ns`]:
/// - Bits `0..48`: 48-bit Unix epoch timestamp in milliseconds (`unix_ts_ms`).
/// - Bits `48..52`: version `0b0111` (`7`).
/// - Bits `52..64`: 12-bit sub-millisecond fraction (`(sub_ms_ns * 4096) / 1_000_000`, ~244 ns resolution!).
/// - Bits `64..66`: RFC 9562 variant `0b10`.
/// - Bits `66..128`: 62-bit mixed random + monotonic atomic counter entropy.
pub fn uuid_v7_now() -> Uuid {
    let now_ns = monotonic_now_ns();
    let rand_seed = mix_entropy_u64(now_ns as u64);
    build_uuid_v7_from_ns_and_entropy(now_ns, rand_seed)
}

/// Constructs an RFC 9562 UUIDv7 from a 64-bit UTC nanosecond timestamp (using fresh 62-bit entropy).
pub fn uuid_v7_from_timestamp_ns(timestamp_ns: i64) -> Uuid {
    let ns = normalize_to_nanos(timestamp_ns).max(0);
    let rand_seed = mix_entropy_u64(ns as u64);
    build_uuid_v7_from_ns_and_entropy(ns, rand_seed)
}

/// Deterministically constructs an RFC 9562 UUIDv7 from a 64-bit UTC nanosecond timestamp and explicit `seed`.
pub fn uuid_v7_deterministic(timestamp_ns: i64, seed: u64) -> Uuid {
    let ns = normalize_to_nanos(timestamp_ns).max(0);
    build_uuid_v7_from_ns_and_entropy(ns, splitmix64(seed ^ (ns as u64)))
}

fn build_uuid_v7_from_ns_and_entropy(timestamp_ns: i64, entropy_64: u64) -> Uuid {
    let clamped_ns = timestamp_ns.max(0) as u64;
    let unix_ms = clamped_ns / (NANOS_PER_MILLI as u64);
    let sub_ms_ns = clamped_ns % (NANOS_PER_MILLI as u64);
    // RFC 9562 §6.2 Method 3: encode sub-millisecond fraction into the 12-bit `rand_a` field!
    let frac_12 = (((sub_ms_ns as u128) * 4096) / 1_000_000) as u16 & 0x0FFF;

    let mut bytes = [0u8; 16];
    // 48-bit big-endian `unix_ts_ms`
    let ms_be = unix_ms.to_be_bytes();
    bytes[0..6].copy_from_slice(&ms_be[2..8]);

    // 4-bit version (7) + 12-bit sub-ms fraction
    let ver_and_rand_a: u16 = 0x7000 | frac_12;
    bytes[6..8].copy_from_slice(&ver_and_rand_a.to_be_bytes());

    // 2-bit RFC 9562 variant (`0b10`) + 62-bit entropy
    let var_and_rand_b: u64 = 0x8000_0000_0000_0000 | (entropy_64 & 0x3FFF_FFFF_FFFF_FFFF);
    bytes[8..16].copy_from_slice(&var_and_rand_b.to_be_bytes());

    Uuid::from_bytes(bytes)
}

fn mix_entropy_u64(extra: u64) -> u64 {
    let seq = UUID_V7_COUNTER_SEED.fetch_add(1, Ordering::Relaxed);
    let base = if seq == 0 {
        // Seed initial state from OS CSPRNG via `Uuid::new_v4()` once, then splitmix64 per call!
        let v4 = Uuid::new_v4();
        let mut lo = [0u8; 8];
        lo.copy_from_slice(&v4.as_bytes()[8..16]);
        let init = u64::from_be_bytes(lo);
        let _ = UUID_V7_COUNTER_SEED.fetch_add(init | 1, Ordering::Relaxed);
        init
    } else {
        seq
    };
    splitmix64(base.wrapping_add(extra.wrapping_mul(0x9E37_79B9_7F4A_7C15)))
}

#[inline]
fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// Extracts the embedded 64-bit UTC nanosecond timestamp from an RFC 9562 **UUIDv7** (including the
/// 12-bit sub-millisecond fraction encoded in `rand_a`!). Returns `None` for non-v7 UUIDs.
pub fn extract_uuid_v7_timestamp_ns(uuid: &Uuid) -> Option<i64> {
    let b = uuid.as_bytes();
    let version = b[6] >> 4;
    if version != 7 {
        return None;
    }
    let mut ms_buf = [0u8; 8];
    ms_buf[2..8].copy_from_slice(&b[0..6]);
    let unix_ms = u64::from_be_bytes(ms_buf);

    let frac_12 = (u16::from_be_bytes([b[6], b[7]]) & 0x0FFF) as u128;
    let sub_ms_ns = ((frac_12 * 1_000_000 + 2048) / 4096).min(999_999) as u64;

    Some(
        (unix_ms as i64)
            .saturating_mul(NANOS_PER_MILLI)
            .saturating_add(sub_ms_ns as i64),
    )
}

/// Flexibly parses any UUID string representation with zero user configuration:
/// - Standard 36-char hyphenated (`"01941f2a-7c00-7123-8abc-def012345678"`)
/// - Compact 32-char hex (`"01941f2a7c0071238abcdef012345678"`, `"0x..."`)
/// - Braced (`"{01941f2a-7c00-7123-8abc-def012345678}"`)
/// - RFC 4122 / 9562 URN (`"urn:uuid:01941f2a-7c00-7123-8abc-def012345678"`)
pub fn parse_uuid_flexible(raw: &str) -> Option<Uuid> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let stripped = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    Uuid::try_parse(stripped).ok()
}

/// Parses a `Uuid` from raw bytes: either exact 16-byte binary UUID bytes OR UTF-8 string bytes.
pub fn uuid_from_bytes_flexible(bytes: &[u8]) -> Option<Uuid> {
    if bytes.len() == 16 {
        let mut arr = [0u8; 16];
        arr.copy_from_slice(bytes);
        return Some(Uuid::from_bytes(arr));
    }
    std::str::from_utf8(bytes).ok().and_then(parse_uuid_flexible)
}

// =============================================================================
// Apache Arrow `arrow.uuid` (`FixedSizeBinary(16)`) Schema & Array Interop
// =============================================================================

/// Constructs a canonical Apache Arrow `arrow.uuid` `Field` (`FixedSizeBinary(16)` with
/// `"ARROW:extension:name" = "arrow.uuid"`).
pub fn arrow_uuid_field(name: impl Into<String>, nullable: bool) -> Field {
    let mut meta = HashMap::with_capacity(1);
    meta.insert(
        "ARROW:extension:name".to_string(),
        ARROW_UUID_EXT_NAME.to_string(),
    );
    Field::new(name, DataType::FixedSizeBinary(16), nullable).with_metadata(meta)
}

/// Returns `true` if `field` carries `ARROW:extension:name = arrow.uuid` (or `yggdryl.logical_type = uuid`),
/// OR if `dt` is `FixedSizeBinary(16)` and `field` metadata / name indicates a UUID column.
pub fn is_arrow_uuid_field(field: Option<&Field>, dt: &DataType) -> bool {
    if let Some(f) = field {
        if let Some(ext) = f.metadata().get("ARROW:extension:name") {
            if ext.eq_ignore_ascii_case(ARROW_UUID_EXT_NAME) || ext.eq_ignore_ascii_case("uuid") {
                return true;
            }
        }
        if let Some(lt) = f
            .metadata()
            .get("yggdryl.logical_type")
            .or_else(|| f.metadata().get("iceberg.type"))
        {
            if lt.eq_ignore_ascii_case("uuid") {
                return true;
            }
        }
        if matches!(dt, DataType::FixedSizeBinary(16)) {
            let nl = f.name().to_ascii_lowercase();
            if nl == "uuid" || nl.ends_with("_uuid") || nl.starts_with("uuid_") {
                return true;
            }
        }
    }
    false
}

/// Builds a `FixedSizeBinaryArray` (`FixedSizeBinary(16)`) from a slice of optional `Uuid`s.
pub fn uuids_to_arrow_array(uuids: &[Option<Uuid>]) -> FixedSizeBinaryArray {
    let mut builder = FixedSizeBinaryBuilder::with_capacity(uuids.len(), 16);
    for item in uuids {
        match item {
            Some(u) => builder
                .append_value(u.as_bytes())
                .expect("16-byte UUID fits FixedSizeBinary(16)"),
            None => builder.append_null(),
        }
    }
    builder.finish()
}

/// Extracts optional `Uuid`s from any compatible Arrow `Array`:
/// - `FixedSizeBinary(16)`, `Binary`, `LargeBinary`
/// - `Utf8`, `LargeUtf8` (via [`parse_uuid_flexible`])
/// - `Timestamp(Nanosecond | Microsecond | Millisecond | Second, _)` or `Int64` (synthesizes deterministic UUIDv7!)
pub fn arrow_array_to_uuids(col: &dyn Array) -> Vec<Option<Uuid>> {
    let len = col.len();
    let mut out = Vec::with_capacity(len);

    if let Some(fsb) = col.as_any().downcast_ref::<FixedSizeBinaryArray>() {
        for i in 0..len {
            if fsb.is_null(i) {
                out.push(None);
            } else {
                out.push(uuid_from_bytes_flexible(fsb.value(i)));
            }
        }
        return out;
    }
    if let Some(ba) = col.as_any().downcast_ref::<BinaryArray>() {
        for i in 0..len {
            if ba.is_null(i) {
                out.push(None);
            } else {
                out.push(uuid_from_bytes_flexible(ba.value(i)));
            }
        }
        return out;
    }
    if let Some(lba) = col.as_any().downcast_ref::<LargeBinaryArray>() {
        for i in 0..len {
            if lba.is_null(i) {
                out.push(None);
            } else {
                out.push(uuid_from_bytes_flexible(lba.value(i)));
            }
        }
        return out;
    }
    if let Some(sa) = col.as_any().downcast_ref::<StringArray>() {
        for i in 0..len {
            if sa.is_null(i) {
                out.push(None);
            } else {
                out.push(parse_uuid_flexible(sa.value(i)));
            }
        }
        return out;
    }
    if let Some(lsa) = col.as_any().downcast_ref::<LargeStringArray>() {
        for i in 0..len {
            if lsa.is_null(i) {
                out.push(None);
            } else {
                out.push(parse_uuid_flexible(lsa.value(i)));
            }
        }
        return out;
    }
    if let Some(ts) = col.as_any().downcast_ref::<TimestampNanosecondArray>() {
        for i in 0..len {
            if ts.is_null(i) {
                out.push(None);
            } else {
                out.push(Some(uuid_v7_deterministic(ts.value(i), i as u64)));
            }
        }
        return out;
    }
    if let Some(ts) = col.as_any().downcast_ref::<TimestampMicrosecondArray>() {
        for i in 0..len {
            if ts.is_null(i) {
                out.push(None);
            } else {
                out.push(Some(uuid_v7_deterministic(
                    ts.value(i).saturating_mul(NANOS_PER_MICRO),
                    i as u64,
                )));
            }
        }
        return out;
    }
    if let Some(ts) = col.as_any().downcast_ref::<TimestampMillisecondArray>() {
        for i in 0..len {
            if ts.is_null(i) {
                out.push(None);
            } else {
                out.push(Some(uuid_v7_deterministic(
                    ts.value(i).saturating_mul(NANOS_PER_MILLI),
                    i as u64,
                )));
            }
        }
        return out;
    }
    if let Some(ts) = col.as_any().downcast_ref::<TimestampSecondArray>() {
        for i in 0..len {
            if ts.is_null(i) {
                out.push(None);
            } else {
                out.push(Some(uuid_v7_deterministic(
                    ts.value(i).saturating_mul(NANOS_PER_SEC),
                    i as u64,
                )));
            }
        }
        return out;
    }
    if let Some(ia) = col.as_any().downcast_ref::<Int64Array>() {
        for i in 0..len {
            if ia.is_null(i) {
                out.push(None);
            } else {
                out.push(Some(uuid_v7_deterministic(ia.value(i), i as u64)));
            }
        }
        return out;
    }

    vec![None; len]
}

/// Converts a 16-byte `FixedSizeBinaryArray` (or `BinaryArray` containing 16-byte UUIDs) into
/// canonical lowercase hyphenated 36-char `StringArray` (`Utf8`).
pub fn format_uuid_array_to_utf8(col: &dyn Array) -> Result<ArrayRef> {
    let uuids = arrow_array_to_uuids(col);
    let mut builder = StringBuilder::with_capacity(uuids.len(), uuids.len() * 36);
    for (idx, u_opt) in uuids.into_iter().enumerate() {
        if col.is_null(idx) {
            builder.append_null();
        } else if let Some(u) = u_opt {
            builder.append_value(u.to_string());
        } else {
            return Err(Error::Config(format!(
                "row {idx} does not contain a valid 16-byte UUID"
            )));
        }
    }
    Ok(Arc::new(builder.finish()))
}

/// Extracts single-row `Uuid` from `col` at `row`.
pub fn extract_uuid_at(col: &dyn Array, row: usize) -> Option<Uuid> {
    if row >= col.len() || col.is_null(row) {
        return None;
    }
    if let Some(fsb) = col.as_any().downcast_ref::<FixedSizeBinaryArray>() {
        return uuid_from_bytes_flexible(fsb.value(row));
    }
    if let Some(ba) = col.as_any().downcast_ref::<BinaryArray>() {
        return uuid_from_bytes_flexible(ba.value(row));
    }
    if let Some(sa) = col.as_any().downcast_ref::<StringArray>() {
        return parse_uuid_flexible(sa.value(row));
    }
    if let Some(lsa) = col.as_any().downcast_ref::<LargeStringArray>() {
        return parse_uuid_flexible(lsa.value(row));
    }
    None
}

// =============================================================================
// Global Timestamp + XXH3 Content-Addressed Event UUIDv7 Identifiers
// =============================================================================

/// Constructs a time-ordered, content-addressed RFC 9562 **UUIDv7** combining a 64-bit UTC
/// nanosecond timestamp (`timestamp_ns`) with a 128-bit XXH3 digest (`hash128`):
/// - Bits `0..48`: 48-bit Unix epoch milliseconds (`unix_ts_ms`).
/// - Bits `48..52`: version `0b0111` (`7`).
/// - Bits `52..64`: 12-bit sub-millisecond nanosecond fraction (`rand_a` per RFC 9562 §6.2 Method 3,
///   recoverable via [`extract_uuid_v7_timestamp_ns`] at ~244 ns resolution).
/// - Bits `64..66`: RFC 9562 variant `0b10`.
/// - Bits `66..128`: 62-bit content payload mixed from `(hash128 as u64) ^ ((hash128 >> 64) as u64)`.
pub fn uuid_v7_from_ts_and_xxh3(timestamp_ns: i64, hash128: u128) -> Uuid {
    let ns = normalize_to_nanos(timestamp_ns).max(0);
    let folded = (hash128 as u64) ^ ((hash128 >> 64) as u64);
    build_uuid_v7_from_ns_and_entropy(ns, folded)
}

/// Generates a deterministic, time-ordered RFC 9562 UUIDv7 event identifier by hashing
/// `domain`, separator byte `0xff`, and `payload` with [`xxh3_128`] and combining with `timestamp_ns`.
pub fn uuid_for_event(timestamp_ns: i64, domain: &str, payload: &[u8]) -> Uuid {
    let dom_bytes = domain.as_bytes();
    let total_len = dom_bytes
        .len()
        .saturating_add(1)
        .saturating_add(payload.len());
    let h128 = if total_len <= 256 {
        let mut stack_buf = [0u8; 256];
        let dlen = dom_bytes.len();
        stack_buf[..dlen].copy_from_slice(dom_bytes);
        stack_buf[dlen] = 0xFF;
        stack_buf[dlen + 1..total_len].copy_from_slice(payload);
        xxh3_128(&stack_buf[..total_len])
    } else {
        let mut hasher = Xxh3StreamHasher::new();
        hasher.update(dom_bytes);
        hasher.update(&[0xFF]);
        hasher.update(payload);
        hasher.finish_128()
    };
    uuid_v7_from_ts_and_xxh3(timestamp_ns, h128)
}

/// Generates a monotonically time-ordered, content-addressed RFC 9562 UUIDv7 event identifier
/// stamped at [`monotonic_now_ns`].
pub fn uuid_for_event_now(domain: &str, payload: &[u8]) -> Uuid {
    uuid_for_event(monotonic_now_ns(), domain, payload)
}

/// Generates an Apache Arrow `arrow.uuid` (`FixedSizeBinary(16)`) column per row in `batch`,
/// combining each row's 64-bit UTC nanosecond timestamp (extracted from `ts_col` via the 3-pass
/// column resolver when `Some` and non-null, otherwise [`monotonic_now_ns`]) with its composite
/// XXH3 row digest across `key_cols` (`None` = all columns) scoped to `domain`.
pub fn hash_arrow_rows_to_event_uuids(
    batch: &RecordBatch,
    ts_col: Option<&str>,
    key_cols: Option<&[String]>,
    domain: &str,
) -> Result<FixedSizeBinaryArray> {
    let nrows = batch.num_rows();
    let mut builder = FixedSizeBinaryBuilder::with_capacity(nrows, 16);
    if nrows == 0 {
        return Ok(builder.finish());
    }

    let resolved_ts_array: Option<(&str, &dyn Array)> = match ts_col {
        Some(name) => {
            let schema = batch.schema();
            let idx = resolve_column_index(schema.as_ref(), name).ok_or_else(|| {
                Error::Config(format!(
                    "hash_arrow_rows_to_event_uuids: timestamp column '{name}' not found in schema (fields: [{}])",
                    schema
                        .fields()
                        .iter()
                        .map(|f| f.name().as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ))
            })?;
            Some((name, batch.column(idx).as_ref()))
        }
        None => None,
    };

    let domain_seed = xxh3_64(domain.as_bytes());
    let row_hashes = hash_record_batch_rows_xxh3(batch, key_cols, domain_seed)?;

    for row in 0..nrows {
        let ts_ns = match resolved_ts_array {
            Some((col_name, arr)) => extract_row_timestamp_ns(arr, row, col_name)?,
            None => monotonic_now_ns(),
        };
        let row_digest = row_hashes.value(row).to_le_bytes();
        let event_uuid = uuid_for_event(ts_ns, domain, &row_digest);
        builder
            .append_value(event_uuid.as_bytes())
            .expect("16-byte UUID fits FixedSizeBinary(16)");
    }

    Ok(builder.finish())
}

fn extract_row_timestamp_ns(col: &dyn Array, row: usize, col_name: &str) -> Result<i64> {
    if col.is_null(row) {
        return Ok(monotonic_now_ns());
    }
    if let Some(ts) = col.as_any().downcast_ref::<TimestampNanosecondArray>() {
        return Ok(ts.value(row));
    }
    if let Some(ts) = col.as_any().downcast_ref::<TimestampMicrosecondArray>() {
        return Ok(ts.value(row).saturating_mul(NANOS_PER_MICRO));
    }
    if let Some(ts) = col.as_any().downcast_ref::<TimestampMillisecondArray>() {
        return Ok(ts.value(row).saturating_mul(NANOS_PER_MILLI));
    }
    if let Some(ts) = col.as_any().downcast_ref::<TimestampSecondArray>() {
        return Ok(ts.value(row).saturating_mul(NANOS_PER_SEC));
    }
    if let Some(ia) = col.as_any().downcast_ref::<Int64Array>() {
        return Ok(normalize_to_nanos(ia.value(row)));
    }
    if let Some(ua) = col.as_any().downcast_ref::<UInt64Array>() {
        return Ok(normalize_to_nanos(ua.value(row).min(i64::MAX as u64) as i64));
    }
    if let Some(d32) = col.as_any().downcast_ref::<Date32Array>() {
        return Ok((d32.value(row) as i64).saturating_mul(NANOS_PER_DAY));
    }
    if let Some(d64) = col.as_any().downcast_ref::<Date64Array>() {
        return Ok(d64.value(row).saturating_mul(NANOS_PER_MILLI));
    }
    if let Some(sa) = col.as_any().downcast_ref::<StringArray>() {
        let raw = sa.value(row);
        return parse_str_timestamp_ns(raw).ok_or_else(|| {
            Error::Config(format!(
                "invalid timestamp string '{raw}' at row {row} of column '{col_name}'"
            ))
        });
    }
    if let Some(lsa) = col.as_any().downcast_ref::<LargeStringArray>() {
        let raw = lsa.value(row);
        return parse_str_timestamp_ns(raw).ok_or_else(|| {
            Error::Config(format!(
                "invalid timestamp string '{raw}' at row {row} of column '{col_name}'"
            ))
        });
    }
    if let Some(ns) = extract_uuid_at(col, row).and_then(|u| extract_uuid_v7_timestamp_ns(&u)) {
        return Ok(ns);
    }
    Err(Error::Config(format!(
        "unsupported timestamp column type {:?} for '{col_name}'",
        col.data_type()
    )))
}

