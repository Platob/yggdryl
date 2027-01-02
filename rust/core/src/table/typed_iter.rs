//! Typed Streaming `TableIterator<T>`, `TableStream<T>`, Zero-Macro Rust Type -> Arrow `Schema`
//! Inference, and Ergonomic `RecordBatch` / `[RecordBatch]` Extension Helpers.
//!
//! Capabilities:
//! - **Automatic Arrow `Schema` Inference from `T`**: Any Rust struct deriving `serde::Deserialize`
//!   has its exact field names, nullability (`Option<T>`), primitives, [`uuid::Uuid`] (`arrow.uuid`
//!   `FixedSizeBinary(16)`), `Vec<T>` (`DataType::List`), `[T; N]` (`DataType::FixedSizeList`),
//!   nested structs (`DataType::Struct`), and dynamic `VariantValue` / `serde_json::Value` fields
//!   inferred automatically and cached by `TypeId` — zero proc-macro boilerplate required!
//! - **Projected + Vectorized Streaming Auto-Cast**: Pushes down narrowed column projections (matched
//!   via the 3-pass exact -> case-insensitive -> `snake_case` resolver), fills missing columns cleanly,
//!   and vector-casts every `RecordBatch` in Arrow SIMD kernels before deserializing rows directly
//!   from Arrow arrays (with zero intermediate JSON string serialization).
//! - **Graceful Empty Semantics on Non-Existent Sources**: Whenever a table, file, parent holder
//!   directory, `.zip` archive, or `.zip#entry` does not exist (`NotFound`), `TableStream<T>`,
//!   `TableIterator<T>`, and `GenericArrowReader` yield `0` items cleanly instead of hard-failing.

use std::any::TypeId;
use std::collections::{HashMap, VecDeque};
use std::pin::Pin;
use std::sync::mpsc::Receiver;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::mpsc::sync_channel;
use std::sync::{Arc, LazyLock, RwLock};
use std::task::{Context, Poll};

use arrow_array::{
    Array, ArrayRef, BinaryArray, BooleanArray, FixedSizeBinaryArray, FixedSizeListArray,
    Float32Array, Float64Array, Int8Array, Int16Array, Int32Array, Int64Array, LargeBinaryArray,
    LargeListArray, LargeStringArray, ListArray, RecordBatch, StringArray, StructArray,
    TimestampMicrosecondArray, TimestampMillisecondArray, TimestampNanosecondArray,
    TimestampSecondArray, UInt8Array, UInt16Array, UInt32Array, UInt64Array,
};
use arrow_schema::{DataType, Field, Fields, Schema};
use chrono::{TimeZone, Utc};
use futures_util::{Stream, StreamExt, stream};
use serde::de::value::{BorrowedStrDeserializer, StrDeserializer};
use serde::de::{
    DeserializeOwned, DeserializeSeed, Deserializer, EnumAccess, IntoDeserializer, MapAccess,
    SeqAccess, VariantAccess, Visitor,
};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::expr::parse_str_timestamp_ns;
use crate::memory::{RecordBatchStream, VariantValue};
use crate::table::formats::is_not_found_error;
use crate::table::options::TableReadOptions;
use crate::table::schema_ops::{
    align_existing_batch_to_schema, evolve_and_align_batch, resolve_column_index,
    resolve_struct_field_index,
};
use crate::table::{BaseTable, GenericArrowReader, Table};
use crate::uri::URI;
use crate::uuid_ext::{
    arrow_uuid_field, extract_uuid_at, is_arrow_uuid_field, parse_uuid_flexible,
    uuid_from_bytes_flexible,
};

/// Global `TypeId -> Option<Arc<Schema>>` cache for zero-cost repeated `T` schema lookups.
static INFERRED_SCHEMA_CACHE: LazyLock<RwLock<HashMap<TypeId, Option<Arc<Schema>>>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

/// Dedicated background async runtime powering synchronous [`TableIterator<T>`] safely across
/// plain OS threads, Rayon workers, `#[tokio::test]` single-thread runtimes, and multi-thread Tokio runtimes.
#[cfg(not(target_arch = "wasm32"))]
static TYPED_ITER_ASYNC_RT: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("yggdryl-table-iter")
        .enable_all()
        .build()
        .expect("failed to initialize TableIterator background Tokio runtime")
});

#[cfg(target_arch = "wasm32")]
static TYPED_ITER_ASYNC_RT: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("failed to initialize TableIterator current-thread Tokio runtime")
});

// =============================================================================
// `BaseArrowRecord` Trait & `TypeId`-Cached Rust Type -> Arrow `Schema` Prober
// =============================================================================

/// Trait implemented automatically for every `T: DeserializeOwned + Send + 'static` enabling
/// Arrow `Schema` inference, vectorized batch alignment, and direct zero-JSON row deserialization.
pub trait BaseArrowRecord: Sized + Send + 'static {
    /// Returns the inferred target Apache Arrow `Schema` for `Self` when `Self` has a known
    /// structural schema (e.g. `#[derive(Deserialize)]` structs), or `None` for dynamic map/JSON
    /// types (`serde_json::Value`, `HashMap<String, V>`, `BTreeMap<String, V>`) where all table
    /// columns should be preserved.
    fn inferred_arrow_schema() -> Option<Arc<Schema>>;

    /// Deserializes a single row at `row_idx` directly from `batch`.
    fn from_arrow_row(batch: &RecordBatch, row_idx: usize) -> Result<Self>;

    /// Vector-casts/aligns `batch` to [`Self::inferred_arrow_schema`] (if structural) and
    /// deserializes all rows in `batch` into `Vec<Self>`.
    fn from_arrow_batch(batch: &RecordBatch) -> Result<Vec<Self>> {
        if batch.num_rows() == 0 {
            return Ok(Vec::new());
        }
        let aligned_cow = if let Some(target_schema) = Self::inferred_arrow_schema() {
            if batch.schema().as_ref() != target_schema.as_ref() {
                std::borrow::Cow::Owned(align_existing_batch_to_schema(batch, &target_schema)?)
            } else {
                std::borrow::Cow::Borrowed(batch)
            }
        } else {
            std::borrow::Cow::Borrowed(batch)
        };
        let b: &RecordBatch = &aligned_cow;
        let mut out = Vec::with_capacity(b.num_rows());
        for row_idx in 0..b.num_rows() {
            out.push(Self::from_arrow_row(b, row_idx)?);
        }
        Ok(out)
    }
}

impl<T> BaseArrowRecord for T
where
    T: DeserializeOwned + Send + 'static,
{
    fn inferred_arrow_schema() -> Option<Arc<Schema>> {
        infer_arrow_schema_for_type::<T>()
    }

    fn from_arrow_row(batch: &RecordBatch, row_idx: usize) -> Result<Self> {
        deserialize_row_as::<T>(batch, row_idx)
    }
}

/// Infers the optimal Apache Arrow [`Schema`] for any Rust type `T: DeserializeOwned + 'static`
/// by probing `T`'s generated `serde::Deserialize` visitor structure once and caching by [`TypeId`].
pub fn infer_arrow_schema_for_type<T>() -> Option<Arc<Schema>>
where
    T: DeserializeOwned + 'static,
{
    let tid = TypeId::of::<T>();
    if let Ok(guard) = INFERRED_SCHEMA_CACHE.read() {
        if let Some(cached) = guard.get(&tid) {
            return cached.clone();
        }
    }

    let mut top_probe = ProbedFieldSpec::default();
    let _ = T::deserialize(SchemaProbeDeserializer {
        out: &mut top_probe,
    });
    let inferred = match top_probe.struct_fields {
        Some(fields) if !fields.is_empty() => Some(Arc::new(Schema::new(fields))),
        _ => None,
    };

    if let Ok(mut guard) = INFERRED_SCHEMA_CACHE.write() {
        guard.insert(tid, inferred.clone());
    }
    inferred
}

/// Computes narrowed `TableReadOptions` tailored to `T`'s inferred Arrow `Schema` against an
/// existing table's `source_schema` (intersected via the 3-pass column name resolver so missing
/// optional/default fields on `T` never cause storage projection errors!).
pub fn optimize_read_options_for_type<T: BaseArrowRecord>(
    source_schema: Option<&Schema>,
    base_options: &TableReadOptions,
) -> (TableReadOptions, Option<Arc<Schema>>) {
    let target_schema = T::inferred_arrow_schema();
    if base_options.projection.is_some() {
        return (base_options.clone(), target_schema);
    }
    let (Some(ts), Some(src)) = (&target_schema, source_schema) else {
        return (base_options.clone(), target_schema);
    };

    let mut matched_source_cols: Vec<String> = Vec::with_capacity(ts.fields().len());
    for target_field in ts.fields() {
        if let Some(src_idx) = resolve_column_index(src, target_field.name()) {
            let actual_name = src.field(src_idx).name().clone();
            if !matched_source_cols.contains(&actual_name) {
                matched_source_cols.push(actual_name);
            }
        }
    }

    let mut opts = base_options.clone();
    if !matched_source_cols.is_empty() && matched_source_cols.len() < src.fields().len() {
        opts.projection = Some(matched_source_cols);
    }
    (opts, target_schema)
}

#[derive(Debug, Clone)]
struct ProbeError(String);

impl std::fmt::Display for ProbeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ProbeError {}

impl serde::de::Error for ProbeError {
    fn custom<T: std::fmt::Display>(msg: T) -> Self {
        Self(msg.to_string())
    }
}

#[derive(Debug, Clone, Default)]
struct ProbedFieldSpec {
    data_type: Option<DataType>,
    nullable: bool,
    is_uuid: bool,
    is_variant: bool,
    struct_fields: Option<Vec<Field>>,
}

impl ProbedFieldSpec {
    fn into_arrow_field(self, name: &str) -> Field {
        if self.is_uuid {
            return arrow_uuid_field(name, self.nullable);
        }
        if let Some(sf) = self.struct_fields {
            return Field::new(name, DataType::Struct(Fields::from(sf)), self.nullable);
        }
        if self.is_variant {
            let mut meta = HashMap::new();
            meta.insert("yggdryl.logical_type".to_string(), "variant".to_string());
            return Field::new(name, DataType::Binary, true).with_metadata(meta);
        }
        let dt = self.data_type.unwrap_or(DataType::Utf8);
        Field::new(name, dt, self.nullable)
    }
}

struct SchemaProbeDeserializer<'a> {
    out: &'a mut ProbedFieldSpec,
}

impl<'de, 'a> Deserializer<'de> for SchemaProbeDeserializer<'a> {
    type Error = ProbeError;

    fn is_human_readable(&self) -> bool {
        // Returning `false` causes `uuid::Uuid` to request `deserialize_bytes` (16 bytes)
        // while `String` / `DateTime<Utc>` still request `deserialize_string` / `deserialize_str`,
        // allowing exact zero-macro distinction between `Uuid` and `String`!
        false
    }

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        self.out.is_variant = true;
        self.out.nullable = true;
        self.out.data_type = Some(DataType::Binary);
        visitor.visit_unit()
    }

    fn deserialize_bool<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        self.out.data_type = Some(DataType::Boolean);
        visitor.visit_bool(false)
    }

    fn deserialize_i8<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        self.out.data_type = Some(DataType::Int8);
        visitor.visit_i8(0)
    }

    fn deserialize_i16<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        self.out.data_type = Some(DataType::Int16);
        visitor.visit_i16(0)
    }

    fn deserialize_i32<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        self.out.data_type = Some(DataType::Int32);
        visitor.visit_i32(0)
    }

    fn deserialize_i64<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        self.out.data_type = Some(DataType::Int64);
        visitor.visit_i64(0)
    }

    fn deserialize_u8<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        self.out.data_type = Some(DataType::UInt8);
        visitor.visit_u8(0)
    }

    fn deserialize_u16<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        self.out.data_type = Some(DataType::UInt16);
        visitor.visit_u16(0)
    }

    fn deserialize_u32<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        self.out.data_type = Some(DataType::UInt32);
        visitor.visit_u32(0)
    }

    fn deserialize_u64<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        self.out.data_type = Some(DataType::UInt64);
        visitor.visit_u64(0)
    }

    fn deserialize_f32<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        self.out.data_type = Some(DataType::Float32);
        visitor.visit_f32(0.0)
    }

    fn deserialize_f64<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        self.out.data_type = Some(DataType::Float64);
        visitor.visit_f64(0.0)
    }

    fn deserialize_char<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        self.out.data_type = Some(DataType::Utf8);
        visitor.visit_char('a')
    }

    fn deserialize_str<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        self.out.data_type = Some(DataType::Utf8);
        // Valid RFC-3339 timestamp string so `chrono::DateTime<Utc>` and `String` both succeed cleanly!
        visitor.visit_str("2026-01-01T00:00:00Z")
    }

    fn deserialize_string<V: Visitor<'de>>(
        self,
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        self.out.data_type = Some(DataType::Utf8);
        visitor.visit_string("2026-01-01T00:00:00Z".to_string())
    }

    fn deserialize_bytes<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        // `uuid::Uuid` with `is_human_readable() == false` calls `deserialize_bytes` expecting 16 bytes!
        self.out.is_uuid = true;
        self.out.data_type = Some(DataType::FixedSizeBinary(16));
        visitor.visit_bytes(&[0u8; 16])
    }

    fn deserialize_byte_buf<V: Visitor<'de>>(
        self,
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        self.out.data_type = Some(DataType::Binary);
        visitor.visit_byte_buf(vec![0u8; 16])
    }

    fn deserialize_option<V: Visitor<'de>>(
        self,
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        self.out.nullable = true;
        visitor.visit_some(SchemaProbeDeserializer { out: self.out })
    }

    fn deserialize_unit<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        self.out.data_type = Some(DataType::Null);
        self.out.nullable = true;
        visitor.visit_unit()
    }

    fn deserialize_unit_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        self.deserialize_unit(visitor)
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_seq<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        let mut elem_spec = ProbedFieldSpec::default();
        let val = visitor.visit_seq(OneElemSeqProbe {
            elem_spec: &mut elem_spec,
            yielded: false,
        })?;
        let item_field = elem_spec.into_arrow_field("item");
        self.out.data_type = Some(DataType::List(Arc::new(item_field)));
        Ok(val)
    }

    fn deserialize_tuple<V: Visitor<'de>>(
        self,
        len: usize,
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        let mut elem_specs = Vec::with_capacity(len);
        let val = visitor.visit_seq(FixedTupleProbe {
            remaining: len,
            specs: &mut elem_specs,
        })?;
        if elem_specs.is_empty() {
            self.out.data_type = Some(DataType::Null);
        } else {
            let first_field = elem_specs[0].clone().into_arrow_field("item");
            let homogeneous = elem_specs.iter().skip(1).all(|s| {
                let f = s.clone().into_arrow_field("item");
                f.data_type() == first_field.data_type() && f.metadata() == first_field.metadata()
            });
            if homogeneous {
                self.out.data_type = Some(DataType::FixedSizeList(
                    Arc::new(first_field),
                    len as i32,
                ));
            } else {
                let fields: Vec<Field> = elem_specs
                    .into_iter()
                    .enumerate()
                    .map(|(i, s)| s.into_arrow_field(&format!("f{i}")))
                    .collect();
                self.out.struct_fields = Some(fields);
            }
        }
        Ok(val)
    }

    fn deserialize_tuple_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        len: usize,
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        self.deserialize_tuple(len, visitor)
    }

    fn deserialize_map<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        // Dynamic map (`HashMap` / `BTreeMap` / `#[serde(flatten)]`): leave `struct_fields = None`
        // at top level so all columns are retained, and mark nested map fields as Variant binary!
        self.out.is_variant = true;
        self.out.nullable = true;
        self.out.data_type = Some(DataType::Binary);
        visitor.visit_map(EmptyMapProbe)
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        let mut probed_fields = Vec::with_capacity(fields.len());
        let val = visitor.visit_map(StructMapProbe {
            field_names: fields,
            idx: 0,
            out_fields: &mut probed_fields,
        })?;
        self.out.struct_fields = Some(probed_fields);
        Ok(val)
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _name: &'static str,
        variants: &'static [&'static str],
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        self.out.data_type = Some(DataType::Utf8);
        let first_variant = variants.first().copied().unwrap_or("");
        visitor.visit_enum(UnitEnumProbe {
            variant: first_variant,
        })
    }

    fn deserialize_identifier<V: Visitor<'de>>(
        self,
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        self.deserialize_str(visitor)
    }

    fn deserialize_ignored_any<V: Visitor<'de>>(
        self,
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        visitor.visit_unit()
    }
}

struct OneElemSeqProbe<'a> {
    elem_spec: &'a mut ProbedFieldSpec,
    yielded: bool,
}

impl<'de, 'a> SeqAccess<'de> for OneElemSeqProbe<'a> {
    type Error = ProbeError;

    fn next_element_seed<T: DeserializeSeed<'de>>(
        &mut self,
        seed: T,
    ) -> std::result::Result<Option<T::Value>, Self::Error> {
        if self.yielded {
            return Ok(None);
        }
        self.yielded = true;
        let v = seed.deserialize(SchemaProbeDeserializer {
            out: self.elem_spec,
        })?;
        Ok(Some(v))
    }
}

struct FixedTupleProbe<'a> {
    remaining: usize,
    specs: &'a mut Vec<ProbedFieldSpec>,
}

impl<'de, 'a> SeqAccess<'de> for FixedTupleProbe<'a> {
    type Error = ProbeError;

    fn next_element_seed<T: DeserializeSeed<'de>>(
        &mut self,
        seed: T,
    ) -> std::result::Result<Option<T::Value>, Self::Error> {
        if self.remaining == 0 {
            return Ok(None);
        }
        self.remaining -= 1;
        let mut spec = ProbedFieldSpec::default();
        let v = seed.deserialize(SchemaProbeDeserializer { out: &mut spec })?;
        self.specs.push(spec);
        Ok(Some(v))
    }
}

struct EmptyMapProbe;

impl<'de> MapAccess<'de> for EmptyMapProbe {
    type Error = ProbeError;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        _seed: K,
    ) -> std::result::Result<Option<K::Value>, Self::Error> {
        Ok(None)
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(
        &mut self,
        _seed: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        Err(ProbeError("empty map probe".to_string()))
    }
}

struct StructMapProbe<'a> {
    field_names: &'static [&'static str],
    idx: usize,
    out_fields: &'a mut Vec<Field>,
}

impl<'de, 'a> MapAccess<'de> for StructMapProbe<'a> {
    type Error = ProbeError;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> std::result::Result<Option<K::Value>, Self::Error> {
        if self.idx >= self.field_names.len() {
            return Ok(None);
        }
        let name = self.field_names[self.idx];
        let k = seed.deserialize(BorrowedStrDeserializer::<ProbeError>::new(name))?;
        Ok(Some(k))
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(
        &mut self,
        seed: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        let name = self.field_names[self.idx];
        self.idx += 1;
        let mut spec = ProbedFieldSpec::default();
        let val = seed.deserialize(SchemaProbeDeserializer { out: &mut spec })?;
        self.out_fields.push(spec.into_arrow_field(name));
        Ok(val)
    }
}

struct UnitEnumProbe {
    variant: &'static str,
}

impl<'de> EnumAccess<'de> for UnitEnumProbe {
    type Error = ProbeError;
    type Variant = Self;

    fn variant_seed<V: DeserializeSeed<'de>>(
        self,
        seed: V,
    ) -> std::result::Result<(V::Value, Self::Variant), Self::Error> {
        let v = seed.deserialize(BorrowedStrDeserializer::<ProbeError>::new(self.variant))?;
        Ok((v, self))
    }
}

impl<'de> VariantAccess<'de> for UnitEnumProbe {
    type Error = ProbeError;

    fn unit_variant(self) -> std::result::Result<(), Self::Error> {
        Ok(())
    }

    fn newtype_variant_seed<T: DeserializeSeed<'de>>(
        self,
        seed: T,
    ) -> std::result::Result<T::Value, Self::Error> {
        let mut dummy = ProbedFieldSpec::default();
        seed.deserialize(SchemaProbeDeserializer { out: &mut dummy })
    }

    fn tuple_variant<V: Visitor<'de>>(
        self,
        len: usize,
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        let mut dummy = ProbedFieldSpec::default();
        SchemaProbeDeserializer { out: &mut dummy }.deserialize_tuple(len, visitor)
    }

    fn struct_variant<V: Visitor<'de>>(
        self,
        fields: &'static [&'static str],
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        let mut dummy = ProbedFieldSpec::default();
        SchemaProbeDeserializer { out: &mut dummy }.deserialize_struct("", fields, visitor)
    }
}

// =============================================================================
// Direct Zero-JSON `ArrowRowDeserializer` & `ArrowCellDeserializer`
// =============================================================================

#[derive(Debug, Clone)]
struct DeError(String);

impl std::fmt::Display for DeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DeError {}

impl serde::de::Error for DeError {
    fn custom<T: std::fmt::Display>(msg: T) -> Self {
        Self(msg.to_string())
    }
}

/// Deserializes row `row_idx` directly from `batch` into `T: DeserializeOwned` without intermediate
/// JSON serialization, automatically applying the 3-pass column name resolver if `batch` was not pre-aligned!
pub fn deserialize_row_as<T: DeserializeOwned>(batch: &RecordBatch, row_idx: usize) -> Result<T> {
    if row_idx >= batch.num_rows() {
        return Err(Error::Config(format!(
            "row index {row_idx} out of bounds for RecordBatch with {} row(s)",
            batch.num_rows()
        )));
    }
    T::deserialize(ArrowRowDeserializer { batch, row_idx })
        .map_err(|e| Error::Cache(format!("Arrow row {row_idx} deserialization failed: {e}")))
}

/// Vector-casts/aligns `batch` to `T`'s inferred Arrow `Schema` (when structural) and deserializes
/// all rows into `Vec<T>`.
pub fn deserialize_batch_as<T: BaseArrowRecord>(batch: &RecordBatch) -> Result<Vec<T>> {
    T::from_arrow_batch(batch)
}

struct ArrowRowDeserializer<'a> {
    batch: &'a RecordBatch,
    row_idx: usize,
}

impl<'de, 'a> Deserializer<'de> for ArrowRowDeserializer<'a> {
    type Error = DeError;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        let schema = self.batch.schema();
        visitor.visit_map(ColumnsMapAccess {
            fields: schema.fields(),
            columns: self.batch.columns(),
            row_idx: self.row_idx,
            idx: 0,
        })
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        requested_fields: &'static [&'static str],
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        let schema = self.batch.schema();
        // Fast check: if `batch` is already pre-aligned to `requested_fields`, emit directly in O(1)!
        let exact_aligned = schema.fields().len() == requested_fields.len()
            && schema
                .fields()
                .iter()
                .zip(requested_fields.iter())
                .all(|(f, req)| f.name() == *req);

        if exact_aligned {
            visitor.visit_map(ColumnsMapAccess {
                fields: schema.fields(),
                columns: self.batch.columns(),
                row_idx: self.row_idx,
                idx: 0,
            })
        } else {
            visitor.visit_map(ResolvedStructMapAccess {
                requested_fields,
                actual_fields: schema.fields(),
                columns: self.batch.columns(),
                row_idx: self.row_idx,
                idx: 0,
                current_resolved_col: None,
            })
        }
    }

    fn deserialize_seq<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        let schema = self.batch.schema();
        visitor.visit_seq(ColumnsSeqAccess {
            fields: schema.fields(),
            columns: self.batch.columns(),
            row_idx: self.row_idx,
            idx: 0,
        })
    }

    fn deserialize_tuple<V: Visitor<'de>>(
        self,
        _len: usize,
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        if self.batch.num_columns() == 1 {
            let schema = self.batch.schema();
            return ArrowCellDeserializer {
                col: self.batch.column(0).as_ref(),
                field: Some(schema.field(0)),
                row_idx: self.row_idx,
            }
            .deserialize_tuple(_len, visitor);
        }
        self.deserialize_seq(visitor)
    }

    fn deserialize_tuple_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        len: usize,
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        self.deserialize_tuple(len, visitor)
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        if self.batch.num_columns() == 1 {
            let schema = self.batch.schema();
            return visitor.visit_newtype_struct(ArrowCellDeserializer {
                col: self.batch.column(0).as_ref(),
                field: Some(schema.field(0)),
                row_idx: self.row_idx,
            });
        }
        visitor.visit_newtype_struct(self)
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf option unit unit_struct map enum identifier ignored_any
    }
}

struct ColumnsMapAccess<'a> {
    fields: &'a Fields,
    columns: &'a [ArrayRef],
    row_idx: usize,
    idx: usize,
}

impl<'de, 'a> MapAccess<'de> for ColumnsMapAccess<'a> {
    type Error = DeError;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> std::result::Result<Option<K::Value>, Self::Error> {
        if self.idx >= self.fields.len() {
            return Ok(None);
        }
        let key = self.fields[self.idx].name().as_str();
        let k = seed.deserialize(StrDeserializer::<DeError>::new(key))?;
        Ok(Some(k))
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(
        &mut self,
        seed: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        let i = self.idx;
        self.idx += 1;
        seed.deserialize(ArrowCellDeserializer {
            col: self.columns[i].as_ref(),
            field: Some(self.fields[i].as_ref()),
            row_idx: self.row_idx,
        })
    }
}

/// 3-pass resolving `MapAccess` used when deserializing unaligned `RecordBatch`es or nested `StructArray`s
/// directly (exact -> case-insensitive -> `snake_case`, synthesizing default/null when missing!).
struct ResolvedStructMapAccess<'a> {
    requested_fields: &'static [&'static str],
    actual_fields: &'a Fields,
    columns: &'a [ArrayRef],
    row_idx: usize,
    idx: usize,
    current_resolved_col: Option<Option<usize>>,
}

impl<'de, 'a> MapAccess<'de> for ResolvedStructMapAccess<'a> {
    type Error = DeError;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> std::result::Result<Option<K::Value>, Self::Error> {
        if self.idx >= self.requested_fields.len() {
            return Ok(None);
        }
        let req_name = self.requested_fields[self.idx];
        let resolved = resolve_struct_field_index(self.actual_fields, req_name);
        self.current_resolved_col = Some(resolved);
        let k = seed.deserialize(BorrowedStrDeserializer::<DeError>::new(req_name))?;
        Ok(Some(k))
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(
        &mut self,
        seed: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        self.idx += 1;
        match self.current_resolved_col.take().flatten() {
            Some(col_idx) => seed.deserialize(ArrowCellDeserializer {
                col: self.columns[col_idx].as_ref(),
                field: Some(self.actual_fields[col_idx].as_ref()),
                row_idx: self.row_idx,
            }),
            None => seed.deserialize(MissingCellDefaultDeserializer),
        }
    }
}

struct ColumnsSeqAccess<'a> {
    fields: &'a Fields,
    columns: &'a [ArrayRef],
    row_idx: usize,
    idx: usize,
}

impl<'de, 'a> SeqAccess<'de> for ColumnsSeqAccess<'a> {
    type Error = DeError;

    fn next_element_seed<T: DeserializeSeed<'de>>(
        &mut self,
        seed: T,
    ) -> std::result::Result<Option<T::Value>, Self::Error> {
        if self.idx >= self.columns.len() {
            return Ok(None);
        }
        let i = self.idx;
        self.idx += 1;
        let val = seed.deserialize(ArrowCellDeserializer {
            col: self.columns[i].as_ref(),
            field: self.fields.get(i).map(|f| f.as_ref()),
            row_idx: self.row_idx,
        })?;
        Ok(Some(val))
    }
}

/// Synthesizes `None` for `Option<T>` and safe typed zero/empty defaults for non-nullable fields
/// whenever a requested struct field is absent from an unaligned `RecordBatch` or `StructArray`.
struct MissingCellDefaultDeserializer;

impl<'de> Deserializer<'de> for MissingCellDefaultDeserializer {
    type Error = DeError;

    fn is_human_readable(&self) -> bool {
        false
    }

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        visitor.visit_none()
    }

    fn deserialize_option<V: Visitor<'de>>(
        self,
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        visitor.visit_none()
    }

    fn deserialize_bool<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        visitor.visit_bool(false)
    }

    fn deserialize_i8<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        visitor.visit_i8(0)
    }

    fn deserialize_i16<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        visitor.visit_i16(0)
    }

    fn deserialize_i32<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        visitor.visit_i32(0)
    }

    fn deserialize_i64<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        visitor.visit_i64(0)
    }

    fn deserialize_u8<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        visitor.visit_u8(0)
    }

    fn deserialize_u16<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        visitor.visit_u16(0)
    }

    fn deserialize_u32<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        visitor.visit_u32(0)
    }

    fn deserialize_u64<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        visitor.visit_u64(0)
    }

    fn deserialize_f32<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        visitor.visit_f32(0.0)
    }

    fn deserialize_f64<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        visitor.visit_f64(0.0)
    }

    fn deserialize_str<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        visitor.visit_str("")
    }

    fn deserialize_string<V: Visitor<'de>>(
        self,
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        visitor.visit_string(String::new())
    }

    fn deserialize_bytes<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        visitor.visit_bytes(&[0u8; 16])
    }

    fn deserialize_byte_buf<V: Visitor<'de>>(
        self,
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        visitor.visit_byte_buf(Vec::new())
    }

    fn deserialize_seq<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        visitor.visit_seq(EmptySeqAccess)
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        let empty_fields = Fields::empty();
        visitor.visit_map(ResolvedStructMapAccess {
            requested_fields: fields,
            actual_fields: &empty_fields,
            columns: &[],
            row_idx: 0,
            idx: 0,
            current_resolved_col: None,
        })
    }

    serde::forward_to_deserialize_any! {
        i128 u128 char unit unit_struct newtype_struct tuple tuple_struct map enum identifier ignored_any
    }
}

struct EmptySeqAccess;

impl<'de> SeqAccess<'de> for EmptySeqAccess {
    type Error = DeError;

    fn next_element_seed<T: DeserializeSeed<'de>>(
        &mut self,
        _seed: T,
    ) -> std::result::Result<Option<T::Value>, Self::Error> {
        Ok(None)
    }
}

struct ArrowCellDeserializer<'a> {
    col: &'a dyn Array,
    field: Option<&'a Field>,
    row_idx: usize,
}

impl<'a> ArrowCellDeserializer<'a> {
    fn extract_i64(&self) -> std::result::Result<i64, DeError> {
        cell_as_i64(self.col, self.row_idx).ok_or_else(|| {
            DeError(format!(
                "cannot decode Arrow {:?} at row {} as integer",
                self.col.data_type(),
                self.row_idx
            ))
        })
    }

    fn extract_f64(&self) -> std::result::Result<f64, DeError> {
        cell_as_f64(self.col, self.row_idx).ok_or_else(|| {
            DeError(format!(
                "cannot decode Arrow {:?} at row {} as float",
                self.col.data_type(),
                self.row_idx
            ))
        })
    }

    fn extract_bool(&self) -> std::result::Result<bool, DeError> {
        cell_as_bool(self.col, self.row_idx).ok_or_else(|| {
            DeError(format!(
                "cannot decode Arrow {:?} at row {} as bool",
                self.col.data_type(),
                self.row_idx
            ))
        })
    }

    fn extract_string(&self) -> std::result::Result<String, DeError> {
        cell_as_string(self.col, self.field, self.row_idx).ok_or_else(|| {
            DeError(format!(
                "cannot decode Arrow {:?} at row {} as string",
                self.col.data_type(),
                self.row_idx
            ))
        })
    }
}

impl<'de, 'a> Deserializer<'de> for ArrowCellDeserializer<'a> {
    type Error = DeError;

    fn is_human_readable(&self) -> bool {
        // Zero-copy binary fast path for `FixedSizeBinary(16)` (`Uuid` reads raw `&[u8; 16]` directly!),
        // while keeping `true` for strings/timestamps/structs so `DateTime<Utc>` / `IpAddr` / enums use string paths!
        !matches!(self.col.data_type(), DataType::FixedSizeBinary(16))
    }

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        if self.col.is_null(self.row_idx) {
            return visitor.visit_none();
        }
        let i = self.row_idx;
        match self.col.data_type() {
            DataType::Null => visitor.visit_unit(),
            DataType::Boolean => visitor.visit_bool(
                self.col
                    .as_any()
                    .downcast_ref::<BooleanArray>()
                    .unwrap()
                    .value(i),
            ),
            DataType::Int8 => visitor.visit_i8(
                self.col
                    .as_any()
                    .downcast_ref::<Int8Array>()
                    .unwrap()
                    .value(i),
            ),
            DataType::Int16 => visitor.visit_i16(
                self.col
                    .as_any()
                    .downcast_ref::<Int16Array>()
                    .unwrap()
                    .value(i),
            ),
            DataType::Int32 => visitor.visit_i32(
                self.col
                    .as_any()
                    .downcast_ref::<Int32Array>()
                    .unwrap()
                    .value(i),
            ),
            DataType::Int64 => visitor.visit_i64(
                self.col
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .unwrap()
                    .value(i),
            ),
            DataType::UInt8 => visitor.visit_u8(
                self.col
                    .as_any()
                    .downcast_ref::<UInt8Array>()
                    .unwrap()
                    .value(i),
            ),
            DataType::UInt16 => visitor.visit_u16(
                self.col
                    .as_any()
                    .downcast_ref::<UInt16Array>()
                    .unwrap()
                    .value(i),
            ),
            DataType::UInt32 => visitor.visit_u32(
                self.col
                    .as_any()
                    .downcast_ref::<UInt32Array>()
                    .unwrap()
                    .value(i),
            ),
            DataType::UInt64 => visitor.visit_u64(
                self.col
                    .as_any()
                    .downcast_ref::<UInt64Array>()
                    .unwrap()
                    .value(i),
            ),
            DataType::Float32 => visitor.visit_f32(
                self.col
                    .as_any()
                    .downcast_ref::<Float32Array>()
                    .unwrap()
                    .value(i),
            ),
            DataType::Float64 => visitor.visit_f64(
                self.col
                    .as_any()
                    .downcast_ref::<Float64Array>()
                    .unwrap()
                    .value(i),
            ),
            DataType::Utf8 => visitor.visit_str(
                self.col
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .unwrap()
                    .value(i),
            ),
            DataType::LargeUtf8 => visitor.visit_str(
                self.col
                    .as_any()
                    .downcast_ref::<LargeStringArray>()
                    .unwrap()
                    .value(i),
            ),
            DataType::FixedSizeBinary(16) => {
                let arr = self
                    .col
                    .as_any()
                    .downcast_ref::<FixedSizeBinaryArray>()
                    .unwrap();
                if let Ok(u) = Uuid::from_slice(arr.value(i)) {
                    visitor.visit_string(u.to_string())
                } else {
                    visitor.visit_bytes(arr.value(i))
                }
            }
            DataType::Binary => {
                let bytes = self
                    .col
                    .as_any()
                    .downcast_ref::<BinaryArray>()
                    .unwrap()
                    .value(i);
                if bytes.starts_with(b"YVAR\x01") {
                    let var = VariantValue::decode_binary(bytes);
                    return forward_json_to_visitor(var.to_json(), visitor);
                }
                visitor.visit_bytes(bytes)
            }
            DataType::LargeBinary => {
                let bytes = self
                    .col
                    .as_any()
                    .downcast_ref::<LargeBinaryArray>()
                    .unwrap()
                    .value(i);
                if bytes.starts_with(b"YVAR\x01") {
                    let var = VariantValue::decode_binary(bytes);
                    return forward_json_to_visitor(var.to_json(), visitor);
                }
                visitor.visit_bytes(bytes)
            }
            DataType::Timestamp(_, _) => {
                let s = self.extract_string()?;
                visitor.visit_string(s)
            }
            DataType::List(item_field) => {
                let list = self.col.as_any().downcast_ref::<ListArray>().unwrap();
                let sub = list.value(i);
                visitor.visit_seq(ArrayElementsSeqAccess {
                    arr: sub.as_ref(),
                    field: Some(item_field.as_ref()),
                    idx: 0,
                    len: sub.len(),
                })
            }
            DataType::LargeList(item_field) => {
                let list = self.col.as_any().downcast_ref::<LargeListArray>().unwrap();
                let sub = list.value(i);
                visitor.visit_seq(ArrayElementsSeqAccess {
                    arr: sub.as_ref(),
                    field: Some(item_field.as_ref()),
                    idx: 0,
                    len: sub.len(),
                })
            }
            DataType::FixedSizeList(item_field, _) => {
                let list = self
                    .col
                    .as_any()
                    .downcast_ref::<FixedSizeListArray>()
                    .unwrap();
                let sub = list.value(i);
                visitor.visit_seq(ArrayElementsSeqAccess {
                    arr: sub.as_ref(),
                    field: Some(item_field.as_ref()),
                    idx: 0,
                    len: sub.len(),
                })
            }
            DataType::Struct(fields) => {
                let st = self.col.as_any().downcast_ref::<StructArray>().unwrap();
                visitor.visit_map(ColumnsMapAccess {
                    fields,
                    columns: st.columns(),
                    row_idx: i,
                    idx: 0,
                })
            }
            _ => {
                let s = self.extract_string()?;
                visitor.visit_string(s)
            }
        }
    }

    fn deserialize_option<V: Visitor<'de>>(
        self,
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        if self.col.is_null(self.row_idx) || matches!(self.col.data_type(), DataType::Null) {
            visitor.visit_none()
        } else {
            visitor.visit_some(self)
        }
    }

    fn deserialize_bool<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        if self.col.is_null(self.row_idx) {
            return visitor.visit_bool(false);
        }
        visitor.visit_bool(self.extract_bool()?)
    }

    fn deserialize_i8<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        if self.col.is_null(self.row_idx) {
            return visitor.visit_i8(0);
        }
        visitor.visit_i8(self.extract_i64()? as i8)
    }

    fn deserialize_i16<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        if self.col.is_null(self.row_idx) {
            return visitor.visit_i16(0);
        }
        visitor.visit_i16(self.extract_i64()? as i16)
    }

    fn deserialize_i32<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        if self.col.is_null(self.row_idx) {
            return visitor.visit_i32(0);
        }
        visitor.visit_i32(self.extract_i64()? as i32)
    }

    fn deserialize_i64<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        if self.col.is_null(self.row_idx) {
            return visitor.visit_i64(0);
        }
        visitor.visit_i64(self.extract_i64()?)
    }

    fn deserialize_u8<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        if self.col.is_null(self.row_idx) {
            return visitor.visit_u8(0);
        }
        visitor.visit_u8(self.extract_i64()?.max(0) as u8)
    }

    fn deserialize_u16<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        if self.col.is_null(self.row_idx) {
            return visitor.visit_u16(0);
        }
        visitor.visit_u16(self.extract_i64()?.max(0) as u16)
    }

    fn deserialize_u32<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        if self.col.is_null(self.row_idx) {
            return visitor.visit_u32(0);
        }
        visitor.visit_u32(self.extract_i64()?.max(0) as u32)
    }

    fn deserialize_u64<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        if self.col.is_null(self.row_idx) {
            return visitor.visit_u64(0);
        }
        if let Some(a) = self.col.as_any().downcast_ref::<UInt64Array>() {
            return visitor.visit_u64(a.value(self.row_idx));
        }
        visitor.visit_u64(self.extract_i64()?.max(0) as u64)
    }

    fn deserialize_f32<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        if self.col.is_null(self.row_idx) {
            return visitor.visit_f32(0.0);
        }
        visitor.visit_f32(self.extract_f64()? as f32)
    }

    fn deserialize_f64<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        if self.col.is_null(self.row_idx) {
            return visitor.visit_f64(0.0);
        }
        visitor.visit_f64(self.extract_f64()?)
    }

    fn deserialize_char<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        let s = self.extract_string()?;
        visitor.visit_char(s.chars().next().unwrap_or('\0'))
    }

    fn deserialize_str<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        if self.col.is_null(self.row_idx) {
            return visitor.visit_str("");
        }
        if let Some(a) = self.col.as_any().downcast_ref::<StringArray>() {
            return visitor.visit_str(a.value(self.row_idx));
        }
        if let Some(a) = self.col.as_any().downcast_ref::<LargeStringArray>() {
            return visitor.visit_str(a.value(self.row_idx));
        }
        visitor.visit_string(self.extract_string()?)
    }

    fn deserialize_string<V: Visitor<'de>>(
        self,
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        if self.col.is_null(self.row_idx) {
            return visitor.visit_string(String::new());
        }
        visitor.visit_string(self.extract_string()?)
    }

    fn deserialize_bytes<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        if self.col.is_null(self.row_idx) {
            return visitor.visit_bytes(&[]);
        }
        let i = self.row_idx;
        if let Some(a) = self.col.as_any().downcast_ref::<FixedSizeBinaryArray>() {
            return visitor.visit_bytes(a.value(i));
        }
        if let Some(a) = self.col.as_any().downcast_ref::<BinaryArray>() {
            return visitor.visit_bytes(a.value(i));
        }
        if let Some(a) = self.col.as_any().downcast_ref::<LargeBinaryArray>() {
            return visitor.visit_bytes(a.value(i));
        }
        if let Some(u) = extract_uuid_at(self.col, i) {
            return visitor.visit_bytes(u.as_bytes());
        }
        let s = self.extract_string()?;
        visitor.visit_bytes(s.as_bytes())
    }

    fn deserialize_byte_buf<V: Visitor<'de>>(
        self,
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        if self.col.is_null(self.row_idx) {
            return visitor.visit_byte_buf(Vec::new());
        }
        let i = self.row_idx;
        if let Some(a) = self.col.as_any().downcast_ref::<FixedSizeBinaryArray>() {
            return visitor.visit_byte_buf(a.value(i).to_vec());
        }
        if let Some(a) = self.col.as_any().downcast_ref::<BinaryArray>() {
            return visitor.visit_byte_buf(a.value(i).to_vec());
        }
        if let Some(a) = self.col.as_any().downcast_ref::<LargeBinaryArray>() {
            return visitor.visit_byte_buf(a.value(i).to_vec());
        }
        let s = self.extract_string()?;
        visitor.visit_byte_buf(s.into_bytes())
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_seq<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        if self.col.is_null(self.row_idx) {
            return visitor.visit_seq(EmptySeqAccess);
        }
        let i = self.row_idx;
        match self.col.data_type() {
            DataType::List(item_field) => {
                let list = self.col.as_any().downcast_ref::<ListArray>().unwrap();
                let sub = list.value(i);
                visitor.visit_seq(ArrayElementsSeqAccess {
                    arr: sub.as_ref(),
                    field: Some(item_field.as_ref()),
                    idx: 0,
                    len: sub.len(),
                })
            }
            DataType::LargeList(item_field) => {
                let list = self.col.as_any().downcast_ref::<LargeListArray>().unwrap();
                let sub = list.value(i);
                visitor.visit_seq(ArrayElementsSeqAccess {
                    arr: sub.as_ref(),
                    field: Some(item_field.as_ref()),
                    idx: 0,
                    len: sub.len(),
                })
            }
            DataType::FixedSizeList(item_field, _) => {
                let list = self
                    .col
                    .as_any()
                    .downcast_ref::<FixedSizeListArray>()
                    .unwrap();
                let sub = list.value(i);
                visitor.visit_seq(ArrayElementsSeqAccess {
                    arr: sub.as_ref(),
                    field: Some(item_field.as_ref()),
                    idx: 0,
                    len: sub.len(),
                })
            }
            DataType::Binary => {
                let bytes = self
                    .col
                    .as_any()
                    .downcast_ref::<BinaryArray>()
                    .unwrap()
                    .value(i);
                if bytes.starts_with(b"YVAR\x01") {
                    let var = VariantValue::decode_binary(bytes);
                    return forward_json_to_visitor(var.to_json(), visitor);
                }
                visitor.visit_seq(ByteSliceSeqAccess { bytes, idx: 0 })
            }
            DataType::FixedSizeBinary(_) => {
                let bytes = self
                    .col
                    .as_any()
                    .downcast_ref::<FixedSizeBinaryArray>()
                    .unwrap()
                    .value(i);
                visitor.visit_seq(ByteSliceSeqAccess { bytes, idx: 0 })
            }
            DataType::Utf8 | DataType::LargeUtf8 => {
                let s = self.extract_string()?;
                let jv: serde_json::Value =
                    serde_json::from_str(&s).map_err(|e| DeError(e.to_string()))?;
                forward_json_to_visitor(jv, visitor)
            }
            _ => Err(DeError(format!(
                "cannot deserialize sequence from Arrow {:?}",
                self.col.data_type()
            ))),
        }
    }

    fn deserialize_tuple<V: Visitor<'de>>(
        self,
        _len: usize,
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        self.deserialize_seq(visitor)
    }

    fn deserialize_tuple_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        len: usize,
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        self.deserialize_tuple(len, visitor)
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        requested_fields: &'static [&'static str],
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        if self.col.is_null(self.row_idx) {
            return MissingCellDefaultDeserializer.deserialize_struct(
                _name,
                requested_fields,
                visitor,
            );
        }
        let i = self.row_idx;
        if let DataType::Struct(actual_fields) = self.col.data_type() {
            let st = self.col.as_any().downcast_ref::<StructArray>().unwrap();
            let exact = actual_fields.len() == requested_fields.len()
                && actual_fields
                    .iter()
                    .zip(requested_fields.iter())
                    .all(|(f, r)| f.name() == *r);
            if exact {
                return visitor.visit_map(ColumnsMapAccess {
                    fields: actual_fields,
                    columns: st.columns(),
                    row_idx: i,
                    idx: 0,
                });
            }
            return visitor.visit_map(ResolvedStructMapAccess {
                requested_fields,
                actual_fields,
                columns: st.columns(),
                row_idx: i,
                idx: 0,
                current_resolved_col: None,
            });
        }
        if let DataType::Binary = self.col.data_type() {
            let bytes = self
                .col
                .as_any()
                .downcast_ref::<BinaryArray>()
                .unwrap()
                .value(i);
            if bytes.starts_with(b"YVAR\x01") {
                let var = VariantValue::decode_binary(bytes);
                return forward_json_to_visitor(var.to_json(), visitor);
            }
        }
        // Fallback: parse JSON object string into nested struct!
        let s = self.extract_string()?;
        let jv: serde_json::Value = serde_json::from_str(&s).map_err(|e| DeError(e.to_string()))?;
        forward_json_to_visitor(jv, visitor)
    }

    fn deserialize_map<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
        if self.col.is_null(self.row_idx) {
            return visitor.visit_map(EmptyDeMapAccess);
        }
        let i = self.row_idx;
        if let DataType::Struct(fields) = self.col.data_type() {
            let st = self.col.as_any().downcast_ref::<StructArray>().unwrap();
            return visitor.visit_map(ColumnsMapAccess {
                fields,
                columns: st.columns(),
                row_idx: i,
                idx: 0,
            });
        }
        if let DataType::Binary = self.col.data_type() {
            let bytes = self
                .col
                .as_any()
                .downcast_ref::<BinaryArray>()
                .unwrap()
                .value(i);
            if bytes.starts_with(b"YVAR\x01") {
                let var = VariantValue::decode_binary(bytes);
                return forward_json_to_visitor(var.to_json(), visitor);
            }
        }
        let s = self.extract_string()?;
        let jv: serde_json::Value = serde_json::from_str(&s).map_err(|e| DeError(e.to_string()))?;
        forward_json_to_visitor(jv, visitor)
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        let s = self.extract_string()?;
        visitor.visit_enum(s.into_deserializer())
    }

    serde::forward_to_deserialize_any! {
        i128 u128 unit unit_struct identifier ignored_any
    }
}

struct ArrayElementsSeqAccess<'a> {
    arr: &'a dyn Array,
    field: Option<&'a Field>,
    idx: usize,
    len: usize,
}

impl<'de, 'a> SeqAccess<'de> for ArrayElementsSeqAccess<'a> {
    type Error = DeError;

    fn next_element_seed<T: DeserializeSeed<'de>>(
        &mut self,
        seed: T,
    ) -> std::result::Result<Option<T::Value>, Self::Error> {
        if self.idx >= self.len {
            return Ok(None);
        }
        let i = self.idx;
        self.idx += 1;
        let v = seed.deserialize(ArrowCellDeserializer {
            col: self.arr,
            field: self.field,
            row_idx: i,
        })?;
        Ok(Some(v))
    }
}

struct ByteSliceSeqAccess<'a> {
    bytes: &'a [u8],
    idx: usize,
}

impl<'de, 'a> SeqAccess<'de> for ByteSliceSeqAccess<'a> {
    type Error = DeError;

    fn next_element_seed<T: DeserializeSeed<'de>>(
        &mut self,
        seed: T,
    ) -> std::result::Result<Option<T::Value>, Self::Error> {
        if self.idx >= self.bytes.len() {
            return Ok(None);
        }
        let b = self.bytes[self.idx];
        self.idx += 1;
        let v = seed.deserialize(b.into_deserializer())?;
        Ok(Some(v))
    }
}

struct EmptyDeMapAccess;

impl<'de> MapAccess<'de> for EmptyDeMapAccess {
    type Error = DeError;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        _seed: K,
    ) -> std::result::Result<Option<K::Value>, Self::Error> {
        Ok(None)
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(
        &mut self,
        _seed: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        Err(DeError("empty map".to_string()))
    }
}

fn forward_json_to_visitor<'de, V: Visitor<'de>>(
    jv: serde_json::Value,
    visitor: V,
) -> std::result::Result<V::Value, DeError> {
    jv.deserialize_any(visitor)
        .map_err(|e| DeError(e.to_string()))
}

// =============================================================================
// Flexible Scalar Cell Extractors (Shared by Deserializer & `ArrowBatchExt`)
// =============================================================================

fn cell_as_i64(col: &dyn Array, row: usize) -> Option<i64> {
    if row >= col.len() || col.is_null(row) {
        return None;
    }
    match col.data_type() {
        DataType::Int64 => col.as_any().downcast_ref::<Int64Array>().map(|a| a.value(row)),
        DataType::Int32 => col
            .as_any()
            .downcast_ref::<Int32Array>()
            .map(|a| a.value(row) as i64),
        DataType::Int16 => col
            .as_any()
            .downcast_ref::<Int16Array>()
            .map(|a| a.value(row) as i64),
        DataType::Int8 => col
            .as_any()
            .downcast_ref::<Int8Array>()
            .map(|a| a.value(row) as i64),
        DataType::UInt64 => col
            .as_any()
            .downcast_ref::<UInt64Array>()
            .map(|a| a.value(row) as i64),
        DataType::UInt32 => col
            .as_any()
            .downcast_ref::<UInt32Array>()
            .map(|a| a.value(row) as i64),
        DataType::UInt16 => col
            .as_any()
            .downcast_ref::<UInt16Array>()
            .map(|a| a.value(row) as i64),
        DataType::UInt8 => col
            .as_any()
            .downcast_ref::<UInt8Array>()
            .map(|a| a.value(row) as i64),
        DataType::Float64 => col
            .as_any()
            .downcast_ref::<Float64Array>()
            .map(|a| a.value(row) as i64),
        DataType::Float32 => col
            .as_any()
            .downcast_ref::<Float32Array>()
            .map(|a| a.value(row) as i64),
        DataType::Boolean => col
            .as_any()
            .downcast_ref::<BooleanArray>()
            .map(|a| i64::from(a.value(row))),
        DataType::Timestamp(_, _) => cell_as_timestamp_ns(col, row),
        DataType::Utf8 => col.as_any().downcast_ref::<StringArray>().and_then(|a| {
            let s = a.value(row).trim();
            s.parse::<i64>()
                .ok()
                .or_else(|| s.parse::<f64>().ok().map(|f| f as i64))
                .or_else(|| parse_str_timestamp_ns(s))
        }),
        DataType::LargeUtf8 => col
            .as_any()
            .downcast_ref::<LargeStringArray>()
            .and_then(|a| {
                let s = a.value(row).trim();
                s.parse::<i64>()
                    .ok()
                    .or_else(|| s.parse::<f64>().ok().map(|f| f as i64))
                    .or_else(|| parse_str_timestamp_ns(s))
            }),
        DataType::Binary => col.as_any().downcast_ref::<BinaryArray>().and_then(|a| {
            let b = a.value(row);
            if b.starts_with(b"YVAR\x01") {
                match VariantValue::decode_binary(b) {
                    VariantValue::Int64(n) | VariantValue::TimestampMicros(n) => Some(n),
                    VariantValue::Float64(f) => Some(f as i64),
                    VariantValue::Bool(bv) => Some(i64::from(bv)),
                    VariantValue::String(s) => s.trim().parse::<i64>().ok(),
                    _ => None,
                }
            } else {
                None
            }
        }),
        _ => None,
    }
}

fn cell_as_f64(col: &dyn Array, row: usize) -> Option<f64> {
    if row >= col.len() || col.is_null(row) {
        return None;
    }
    match col.data_type() {
        DataType::Float64 => col
            .as_any()
            .downcast_ref::<Float64Array>()
            .map(|a| a.value(row)),
        DataType::Float32 => col
            .as_any()
            .downcast_ref::<Float32Array>()
            .map(|a| a.value(row) as f64),
        DataType::Utf8 => col
            .as_any()
            .downcast_ref::<StringArray>()
            .and_then(|a| a.value(row).trim().parse::<f64>().ok()),
        DataType::LargeUtf8 => col
            .as_any()
            .downcast_ref::<LargeStringArray>()
            .and_then(|a| a.value(row).trim().parse::<f64>().ok()),
        DataType::Binary => col.as_any().downcast_ref::<BinaryArray>().and_then(|a| {
            let b = a.value(row);
            if b.starts_with(b"YVAR\x01") {
                match VariantValue::decode_binary(b) {
                    VariantValue::Float64(f) => Some(f),
                    VariantValue::Int64(n) | VariantValue::TimestampMicros(n) => Some(n as f64),
                    VariantValue::String(s) => s.trim().parse::<f64>().ok(),
                    _ => None,
                }
            } else {
                None
            }
        }),
        _ => cell_as_i64(col, row).map(|n| n as f64),
    }
}

fn cell_as_bool(col: &dyn Array, row: usize) -> Option<bool> {
    if row >= col.len() || col.is_null(row) {
        return None;
    }
    match col.data_type() {
        DataType::Boolean => col
            .as_any()
            .downcast_ref::<BooleanArray>()
            .map(|a| a.value(row)),
        DataType::Utf8 => col.as_any().downcast_ref::<StringArray>().and_then(|a| {
            match a.value(row).trim().to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" | "y" | "t" | "on" => Some(true),
                "false" | "0" | "no" | "n" | "f" | "off" | "" => Some(false),
                _ => None,
            }
        }),
        DataType::LargeUtf8 => {
            col.as_any()
                .downcast_ref::<LargeStringArray>()
                .and_then(|a| match a.value(row).trim().to_ascii_lowercase().as_str() {
                    "true" | "1" | "yes" | "y" | "t" | "on" => Some(true),
                    "false" | "0" | "no" | "n" | "f" | "off" | "" => Some(false),
                    _ => None,
                })
        }
        _ => cell_as_i64(col, row).map(|n| n != 0),
    }
}

fn cell_as_timestamp_ns(col: &dyn Array, row: usize) -> Option<i64> {
    if row >= col.len() || col.is_null(row) {
        return None;
    }
    if let Some(a) = col.as_any().downcast_ref::<TimestampNanosecondArray>() {
        return Some(a.value(row));
    }
    if let Some(a) = col.as_any().downcast_ref::<TimestampMicrosecondArray>() {
        return Some(a.value(row).saturating_mul(1_000));
    }
    if let Some(a) = col.as_any().downcast_ref::<TimestampMillisecondArray>() {
        return Some(a.value(row).saturating_mul(1_000_000));
    }
    if let Some(a) = col.as_any().downcast_ref::<TimestampSecondArray>() {
        return Some(a.value(row).saturating_mul(1_000_000_000));
    }
    if let Some(a) = col.as_any().downcast_ref::<StringArray>() {
        return parse_str_timestamp_ns(a.value(row));
    }
    if let Some(a) = col.as_any().downcast_ref::<LargeStringArray>() {
        return parse_str_timestamp_ns(a.value(row));
    }
    if let Some(a) = col.as_any().downcast_ref::<Int64Array>() {
        return Some(a.value(row));
    }
    if let Some(u) = extract_uuid_at(col, row) {
        return crate::uuid_ext::extract_uuid_v7_timestamp_ns(&u);
    }
    None
}

fn cell_as_string(col: &dyn Array, field: Option<&Field>, row: usize) -> Option<String> {
    if row >= col.len() || col.is_null(row) {
        return None;
    }
    match col.data_type() {
        DataType::Utf8 => col
            .as_any()
            .downcast_ref::<StringArray>()
            .map(|a| a.value(row).to_string()),
        DataType::LargeUtf8 => col
            .as_any()
            .downcast_ref::<LargeStringArray>()
            .map(|a| a.value(row).to_string()),
        DataType::FixedSizeBinary(16) => {
            let a = col.as_any().downcast_ref::<FixedSizeBinaryArray>()?;
            if is_arrow_uuid_field(field, col.data_type()) {
                if let Ok(u) = Uuid::from_slice(a.value(row)) {
                    return Some(u.to_string());
                }
            }
            Some(
                Uuid::from_slice(a.value(row))
                    .map(|u| u.to_string())
                    .unwrap_or_else(|_| hex::encode(a.value(row))),
            )
        }
        DataType::Timestamp(_, _) => {
            let ns = cell_as_timestamp_ns(col, row)?;
            Some(
                Utc.timestamp_nanos(ns)
                    .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true),
            )
        }
        DataType::Boolean => cell_as_bool(col, row).map(|b| b.to_string()),
        DataType::Int8
        | DataType::Int16
        | DataType::Int32
        | DataType::Int64
        | DataType::UInt8
        | DataType::UInt16
        | DataType::UInt32 => cell_as_i64(col, row).map(|n| n.to_string()),
        DataType::UInt64 => col
            .as_any()
            .downcast_ref::<UInt64Array>()
            .map(|a| a.value(row).to_string()),
        DataType::Float32 | DataType::Float64 => cell_as_f64(col, row).map(|f| f.to_string()),
        DataType::Binary => {
            let b = col.as_any().downcast_ref::<BinaryArray>()?.value(row);
            if b.starts_with(b"YVAR\x01") {
                return Some(match VariantValue::decode_binary(b) {
                    VariantValue::String(s) => s,
                    other => serde_json::to_string(&other.to_json()).unwrap_or_default(),
                });
            }
            if let Some(u) = uuid_from_bytes_flexible(b) {
                return Some(u.to_string());
            }
            Some(String::from_utf8(b.to_vec()).unwrap_or_else(|_| hex::encode(b)))
        }
        _ => Some(crate::table::display::format_arrow_cell(col, row)),
    }
}

fn cell_as_variant(col: &dyn Array, row: usize) -> Option<VariantValue> {
    if row >= col.len() || col.is_null(row) {
        return None;
    }
    if let Some(a) = col.as_any().downcast_ref::<BinaryArray>() {
        let b = a.value(row);
        if b.starts_with(b"YVAR\x01") {
            return Some(VariantValue::decode_binary(b));
        }
    }
    if let Some(b) = col.as_any().downcast_ref::<BooleanArray>() {
        return Some(VariantValue::Bool(b.value(row)));
    }
    if let Some(n) = col.as_any().downcast_ref::<Int64Array>() {
        return Some(VariantValue::Int64(n.value(row)));
    }
    if let Some(f) = col.as_any().downcast_ref::<Float64Array>() {
        return Some(VariantValue::Float64(f.value(row)));
    }
    if let Some(s) = col.as_any().downcast_ref::<StringArray>() {
        let raw = s.value(row);
        if let Ok(jv) = serde_json::from_str::<serde_json::Value>(raw) {
            return Some(VariantValue::from_json(&jv));
        }
        return Some(VariantValue::String(raw.to_string()));
    }
    let single = col.slice(row, 1);
    let mut meta = HashMap::new();
    meta.insert("yggdryl.logical_type".to_string(), "variant".to_string());
    let vf = Field::new("v", DataType::Binary, true).with_metadata(meta);
    let casted =
        crate::expr::cast_array_flexible_with_field(&single, &DataType::Binary, Some(&vf), None)
            .ok()?;
    let bin = casted.as_any().downcast_ref::<BinaryArray>()?;
    if bin.is_null(0) {
        None
    } else {
        Some(VariantValue::decode_binary(bin.value(0)))
    }
}

// =============================================================================
// `BatchTypedIter<T>`, `TableStream<T>`, and `TableIterator<T>`
// =============================================================================

/// Synchronous row-by-row typed iterator over a single (auto-casted & aligned) [`RecordBatch`].
pub struct BatchTypedIter<T> {
    batch: RecordBatch,
    row_idx: usize,
    num_rows: usize,
    _marker: std::marker::PhantomData<T>,
}

impl<T: BaseArrowRecord> BatchTypedIter<T> {
    /// Creates a `BatchTypedIter<T>` from `batch`, automatically vector-casting and aligning `batch`
    /// once up front to `T::inferred_arrow_schema()` when `T` is a structural record!
    pub fn new(batch: &RecordBatch) -> Result<Self> {
        let aligned = if batch.num_rows() == 0 {
            batch.clone()
        } else if let Some(target_schema) = T::inferred_arrow_schema() {
            if batch.schema().as_ref() != target_schema.as_ref() {
                align_existing_batch_to_schema(batch, &target_schema)?
            } else {
                batch.clone()
            }
        } else {
            batch.clone()
        };
        let num_rows = aligned.num_rows();
        Ok(Self {
            batch: aligned,
            row_idx: 0,
            num_rows,
            _marker: std::marker::PhantomData,
        })
    }
}

impl<T: BaseArrowRecord> Iterator for BatchTypedIter<T> {
    type Item = Result<T>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.row_idx >= self.num_rows {
            return None;
        }
        let idx = self.row_idx;
        self.row_idx += 1;
        Some(T::from_arrow_row(&self.batch, idx))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let rem = self.num_rows.saturating_sub(self.row_idx);
        (rem, Some(rem))
    }
}

impl<T: BaseArrowRecord> ExactSizeIterator for BatchTypedIter<T> {}

/// Asynchronous streaming `Stream<Item = Result<T>>` over any [`RecordBatchStream`] that
/// automatically vector-casts each incoming `RecordBatch` to `T`'s inferred Arrow `Schema` and
/// yields typed `T` instances with `O(batch_size)` bounded memory.
pub struct TableStream<T> {
    inner: RecordBatchStream,
    target_schema: Option<Arc<Schema>>,
    buffer: VecDeque<Result<T>>,
    done: bool,
}

impl<T> Unpin for TableStream<T> {}

impl<T: BaseArrowRecord> TableStream<T> {
    /// Wraps an existing [`RecordBatchStream`] into a typed `TableStream<T>`.
    pub fn from_batch_stream(stream: RecordBatchStream) -> Self {
        Self {
            inner: stream,
            target_schema: T::inferred_arrow_schema(),
            buffer: VecDeque::new(),
            done: false,
        }
    }

    /// Creates an empty `TableStream<T>` yielding `0` items.
    pub fn empty() -> Self {
        Self {
            inner: Box::pin(stream::empty()),
            target_schema: T::inferred_arrow_schema(),
            buffer: VecDeque::new(),
            done: true,
        }
    }

    /// Opens a projected, auto-casting `TableStream<T>` over any [`BaseTable`].
    /// If the table or its parent holder does not exist (`NotFound`), returns an empty stream!
    pub async fn from_table<B: BaseTable + ?Sized>(
        table: &B,
        options: &TableReadOptions,
    ) -> Result<Self> {
        let src_schema_opt = match table.schema().await {
            Ok(s) => Some(s),
            Err(e) if is_not_found_error(&e) => return Ok(Self::empty()),
            Err(e) => return Err(e),
        };
        let (eff_opts, target_schema) =
            optimize_read_options_for_type::<T>(src_schema_opt.as_deref(), options);
        let batch_stream = match table.read_arrow_stream(&eff_opts).await {
            Ok(st) => st,
            Err(e) if is_not_found_error(&e) => return Ok(Self::empty()),
            Err(e) => return Err(e),
        };
        Ok(Self {
            inner: batch_stream,
            target_schema,
            buffer: VecDeque::new(),
            done: false,
        })
    }

    /// Opens a projected, auto-casting `TableStream<T>` directly from any [`URI`] (local file, folder,
    /// `.gz`/`.zst`/`.lz4`, `.zip#entry`, `mem://`, `iceberg://`, `s3://`).
    /// Yields `0` items cleanly when the source or parent holder does not exist!
    pub async fn from_uri<U>(uri: U, options: &TableReadOptions) -> Result<Self>
    where
        U: TryInto<URI>,
        Error: From<U::Error>,
    {
        let u: URI = uri.try_into().map_err(Error::from)?;
        Self::from_parsed_uri(u, options).await
    }

    /// Non-generic [`Self::from_uri`] taking an already-parsed [`URI`].
    pub async fn from_parsed_uri(u: URI, options: &TableReadOptions) -> Result<Self> {
        let src_schema_opt = match GenericArrowReader::try_infer_uri_schema(u.clone()).await {
            Ok(Some(s)) => Some(s),
            Ok(None) => return Ok(Self::empty()),
            Err(e) if is_not_found_error(&e) => return Ok(Self::empty()),
            Err(e) => return Err(e),
        };
        let (eff_opts, target_schema) =
            optimize_read_options_for_type::<T>(src_schema_opt.as_deref(), options);
        let batch_stream = match GenericArrowReader::read_uri_stream(u, &eff_opts).await {
            Ok(st) => st,
            Err(e) if is_not_found_error(&e) => return Ok(Self::empty()),
            Err(e) => return Err(e),
        };
        Ok(Self {
            inner: batch_stream,
            target_schema,
            buffer: VecDeque::new(),
            done: false,
        })
    }

    /// Collects all streamed `T` instances into a `Vec<T>`.
    pub async fn collect_vec(mut self) -> Result<Vec<T>> {
        let mut out = Vec::new();
        while let Some(item) = self.next().await {
            out.push(item?);
        }
        Ok(out)
    }
}

impl<T: BaseArrowRecord> Stream for TableStream<T> {
    type Item = Result<T>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            if let Some(front) = this.buffer.pop_front() {
                return Poll::Ready(Some(front));
            }
            if this.done {
                return Poll::Ready(None);
            }
            match this.inner.as_mut().poll_next(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => {
                    this.done = true;
                    return Poll::Ready(None);
                }
                Poll::Ready(Some(Err(e))) => {
                    if is_not_found_error(&e) {
                        this.done = true;
                        return Poll::Ready(None);
                    }
                    return Poll::Ready(Some(Err(e)));
                }
                Poll::Ready(Some(Ok(batch))) => {
                    if batch.num_rows() == 0 {
                        continue;
                    }
                    let aligned_res = match &this.target_schema {
                        Some(ts) if batch.schema().as_ref() != ts.as_ref() => {
                            align_existing_batch_to_schema(&batch, ts)
                        }
                        _ => Ok(batch),
                    };
                    match aligned_res {
                        Err(e) => return Poll::Ready(Some(Err(e))),
                        Ok(aligned) => {
                            this.buffer.reserve(aligned.num_rows());
                            for row_idx in 0..aligned.num_rows() {
                                this.buffer.push_back(T::from_arrow_row(&aligned, row_idx));
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Synchronous, bounded-memory streaming `TableIterator<T>` (`Iterator<Item = Result<T>>`) yielding
/// typed `T` instances from any `Table`, `URI`, `RecordBatchStream`, or `[RecordBatch]` slice.
///
/// Safe to iterate from both synchronous code and inside active Tokio runtimes (`#[tokio::test]` /
/// `#[tokio::main]`) without blocking or panicking!
pub struct TableIterator<T> {
    rx: Option<Receiver<Result<VecDeque<Result<T>>>>>,
    current_chunk: VecDeque<Result<T>>,
    inferred_schema: Option<Arc<Schema>>,
}

impl<T: BaseArrowRecord> TableIterator<T> {
    /// Creates an empty `TableIterator<T>` yielding `0` items.
    pub fn empty() -> Self {
        Self {
            rx: None,
            current_chunk: VecDeque::new(),
            inferred_schema: T::inferred_arrow_schema(),
        }
    }

    /// Returns the inferred Arrow `Schema` used by this `TableIterator<T>` (if `T` is structural).
    pub fn inferred_schema(&self) -> Option<&Arc<Schema>> {
        self.inferred_schema.as_ref()
    }

    /// Streams typed `T` instances synchronously from any [`URI`] with automatic schema inference,
    /// projection pushdown, 3-pass column matching, nested auto-casting, and graceful empty output
    /// if the source or parent holder does not exist.
    pub fn from_uri<U>(uri: U, options: &TableReadOptions) -> Result<Self>
    where
        U: TryInto<URI>,
        Error: From<U::Error>,
    {
        let u: URI = uri.try_into().map_err(Error::from)?;
        Ok(Self::from_parsed_uri(u, options))
    }

    /// Non-generic [`Self::from_uri`] taking an already-parsed [`URI`].
    #[cfg(not(target_arch = "wasm32"))]
    pub fn from_parsed_uri(u: URI, options: &TableReadOptions) -> Self {
        let opts = options.clone();
        let (tx, rx) = sync_channel::<Result<VecDeque<Result<T>>>>(4);

        TYPED_ITER_ASYNC_RT.spawn(async move {
            let batch_stream = match TableStream::<T>::from_parsed_uri(u, &opts).await {
                Ok(ts) => ts,
                Err(e) if is_not_found_error(&e) => return,
                Err(e) => {
                    let _ = tx.send(Err(e));
                    return;
                }
            };
            Self::pump_table_stream_to_channel(batch_stream, tx).await;
        });

        Self {
            rx: Some(rx),
            current_chunk: VecDeque::new(),
            inferred_schema: T::inferred_arrow_schema(),
        }
    }

    /// Non-generic [`Self::from_uri`] taking an already-parsed [`URI`].
    #[cfg(target_arch = "wasm32")]
    pub fn from_parsed_uri(u: URI, options: &TableReadOptions) -> Self {
        let opts = options.clone();
        let chunk = TYPED_ITER_ASYNC_RT.block_on(async move {
            let mut ts = match TableStream::<T>::from_parsed_uri(u, &opts).await {
                Ok(ts) => ts,
                Err(e) if is_not_found_error(&e) => return VecDeque::new(),
                Err(e) => {
                    let mut q = VecDeque::with_capacity(1);
                    q.push_back(Err(e));
                    return q;
                }
            };
            let mut items = VecDeque::new();
            while let Some(item) = ts.next().await {
                items.push_back(item);
            }
            items
        });

        Self {
            rx: None,
            current_chunk: chunk,
            inferred_schema: T::inferred_arrow_schema(),
        }
    }

    /// Streams typed `T` instances synchronously from an opened [`Table`] handle.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn from_table(table: Table, options: &TableReadOptions) -> Result<Self> {
        let opts = options.clone();
        let (tx, rx) = sync_channel::<Result<VecDeque<Result<T>>>>(4);

        TYPED_ITER_ASYNC_RT.spawn(async move {
            let ts = match TableStream::<T>::from_table(&table, &opts).await {
                Ok(s) => s,
                Err(e) if is_not_found_error(&e) => return,
                Err(e) => {
                    let _ = tx.send(Err(e));
                    return;
                }
            };
            Self::pump_table_stream_to_channel(ts, tx).await;
        });

        Ok(Self {
            rx: Some(rx),
            current_chunk: VecDeque::new(),
            inferred_schema: T::inferred_arrow_schema(),
        })
    }

    /// Streams typed `T` instances synchronously from an opened [`Table`] handle.
    #[cfg(target_arch = "wasm32")]
    pub fn from_table(table: Table, options: &TableReadOptions) -> Result<Self> {
        let opts = options.clone();
        let chunk = TYPED_ITER_ASYNC_RT.block_on(async move {
            let mut ts = match TableStream::<T>::from_table(&table, &opts).await {
                Ok(s) => s,
                Err(e) if is_not_found_error(&e) => return VecDeque::new(),
                Err(e) => {
                    let mut q = VecDeque::with_capacity(1);
                    q.push_back(Err(e));
                    return q;
                }
            };
            let mut items = VecDeque::new();
            while let Some(item) = ts.next().await {
                items.push_back(item);
            }
            items
        });

        Ok(Self {
            rx: None,
            current_chunk: chunk,
            inferred_schema: T::inferred_arrow_schema(),
        })
    }

    /// Streams typed `T` instances synchronously from any [`RecordBatchStream`].
    #[cfg(not(target_arch = "wasm32"))]
    pub fn from_stream(stream: RecordBatchStream) -> Self {
        let (tx, rx) = sync_channel::<Result<VecDeque<Result<T>>>>(4);
        TYPED_ITER_ASYNC_RT.spawn(async move {
            let ts = TableStream::<T>::from_batch_stream(stream);
            Self::pump_table_stream_to_channel(ts, tx).await;
        });
        Self {
            rx: Some(rx),
            current_chunk: VecDeque::new(),
            inferred_schema: T::inferred_arrow_schema(),
        }
    }

    /// Streams typed `T` instances synchronously from any [`RecordBatchStream`].
    #[cfg(target_arch = "wasm32")]
    pub fn from_stream(stream: RecordBatchStream) -> Self {
        let chunk = TYPED_ITER_ASYNC_RT.block_on(async move {
            let mut ts = TableStream::<T>::from_batch_stream(stream);
            let mut items = VecDeque::new();
            while let Some(item) = ts.next().await {
                items.push_back(item);
            }
            items
        });
        Self {
            rx: None,
            current_chunk: chunk,
            inferred_schema: T::inferred_arrow_schema(),
        }
    }

    /// Creates a `TableIterator<T>` over an in-memory slice of [`RecordBatch`]es.
    pub fn from_batches(batches: &[RecordBatch]) -> Self {
        let target_schema = T::inferred_arrow_schema();
        let mut items = VecDeque::new();
        for b in batches {
            if b.num_rows() == 0 {
                continue;
            }
            let aligned_res = match &target_schema {
                Some(ts) if b.schema().as_ref() != ts.as_ref() => {
                    align_existing_batch_to_schema(b, ts)
                }
                _ => Ok(b.clone()),
            };
            match aligned_res {
                Err(e) => {
                    items.push_back(Err(e));
                    break;
                }
                Ok(aligned) => {
                    for row_idx in 0..aligned.num_rows() {
                        items.push_back(T::from_arrow_row(&aligned, row_idx));
                    }
                }
            }
        }
        Self {
            rx: None,
            current_chunk: items,
            inferred_schema: target_schema,
        }
    }

    /// Collects all remaining items into a `Vec<T>`.
    pub fn collect_vec(self) -> Result<Vec<T>> {
        self.collect()
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn pump_table_stream_to_channel(
        mut ts: TableStream<T>,
        tx: std::sync::mpsc::SyncSender<Result<VecDeque<Result<T>>>>,
    ) {
        const CHUNK_CAP: usize = 1024;
        let mut chunk = VecDeque::with_capacity(CHUNK_CAP);
        while let Some(item) = ts.next().await {
            chunk.push_back(item);
            if chunk.len() >= CHUNK_CAP {
                let to_send = std::mem::replace(&mut chunk, VecDeque::with_capacity(CHUNK_CAP));
                if tx.send(Ok(to_send)).is_err() {
                    return;
                }
            }
        }
        if !chunk.is_empty() {
            let _ = tx.send(Ok(chunk));
        }
    }
}

impl<T: BaseArrowRecord> Iterator for TableIterator<T> {
    type Item = Result<T>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(item) = self.current_chunk.pop_front() {
                return Some(item);
            }
            let rx = self.rx.as_ref()?;
            match rx.recv() {
                Ok(Ok(next_chunk)) => {
                    self.current_chunk = next_chunk;
                }
                Ok(Err(e)) => {
                    self.rx = None;
                    return Some(Err(e));
                }
                Err(_) => {
                    self.rx = None;
                    return None;
                }
            }
        }
    }
}

// =============================================================================
// Ergonomic `ArrowBatchExt` & `ArrowBatchesExt` Helpers
// =============================================================================

/// Ergonomic extension helpers over Apache Arrow [`RecordBatch`] providing 3-pass column resolution,
/// nested best-effort schema casting with missing-column fills, typed cell extraction, and typed iteration.
pub trait ArrowBatchExt {
    /// Resolves a column index using the 3-pass cascade (1. exact -> 2. case-insensitive -> 3. `snake_case`).
    fn column_index_resolved(&self, name: &str) -> Option<usize>;

    /// Resolves a column [`ArrayRef`] using the 3-pass cascade.
    fn column_resolved(&self, name: &str) -> Option<&ArrayRef>;

    /// Resolves a column [`Field`] using the 3-pass cascade.
    fn field_resolved(&self, name: &str) -> Option<&Field>;

    /// Projects `cols` using the 3-pass column resolver, automatically filling any missing requested
    /// columns with `NULL`s so callers never crash on optional absent columns!
    fn project_resolved(&self, cols: &[&str]) -> Result<RecordBatch>;

    /// Best-effort aligns & casts `self` to `target_schema` (matching columns via 3-pass resolution,
    /// recursively casting nested `Struct`/`List`/`Uuid`/`Variant` columns, and auto-filling missing columns).
    fn cast_to_schema(&self, target_schema: &Schema) -> Result<RecordBatch>;

    /// Best-effort aligns & casts `self` to the inferred Arrow `Schema` of Rust type `T`.
    fn cast_for_type<T: BaseArrowRecord>(&self) -> Result<RecordBatch>;

    /// Iterates over `self` as typed `Result<T>` instances (vector-casting once up front!).
    fn iter_as<T: BaseArrowRecord>(&self) -> Result<BatchTypedIter<T>>;

    /// Deserializes all rows in `self` into `Vec<T>`.
    fn to_vec_as<T: BaseArrowRecord>(&self) -> Result<Vec<T>>;

    /// Extracts a cell as `String` using 3-pass column resolution (`None` if column missing, row out of range, or `NULL`).
    fn get_str_resolved(&self, col: &str, row: usize) -> Option<String>;

    /// Extracts a cell as `i64` using 3-pass column resolution & flexible numeric/timestamp parsing.
    fn get_i64_resolved(&self, col: &str, row: usize) -> Option<i64>;

    /// Extracts a cell as `f64` using 3-pass column resolution & flexible numeric parsing.
    fn get_f64_resolved(&self, col: &str, row: usize) -> Option<f64>;

    /// Extracts a cell as `bool` using 3-pass column resolution & flexible truthy parsing.
    fn get_bool_resolved(&self, col: &str, row: usize) -> Option<bool>;

    /// Extracts a cell as [`Uuid`] using 3-pass column resolution (from `FixedSizeBinary(16)`, `Utf8`, or `Binary`).
    fn get_uuid_resolved(&self, col: &str, row: usize) -> Option<Uuid>;

    /// Extracts a cell as 64-bit UTC nanosecond timestamp (`i64`) using 3-pass column resolution
    /// (supporting `Timestamp(*)`, RFC-3339 `Utf8`, `Int64`, or UUIDv7 timestamp extraction!).
    fn get_timestamp_ns_resolved(&self, col: &str, row: usize) -> Option<i64>;

    /// Extracts a cell as [`VariantValue`] using 3-pass column resolution.
    fn get_variant_resolved(&self, col: &str, row: usize) -> Option<VariantValue>;
}

impl ArrowBatchExt for RecordBatch {
    fn column_index_resolved(&self, name: &str) -> Option<usize> {
        resolve_column_index(self.schema().as_ref(), name)
    }

    fn column_resolved(&self, name: &str) -> Option<&ArrayRef> {
        let idx = self.column_index_resolved(name)?;
        Some(self.column(idx))
    }

    fn field_resolved(&self, name: &str) -> Option<&Field> {
        let idx = self.column_index_resolved(name)?;
        Some(self.schema_ref().field(idx))
    }

    fn project_resolved(&self, cols: &[&str]) -> Result<RecordBatch> {
        let src_schema = self.schema();
        let mut target_fields = Vec::with_capacity(cols.len());
        for &name in cols {
            if let Some(idx) = resolve_column_index(src_schema.as_ref(), name) {
                target_fields.push(src_schema.field(idx).clone());
            } else {
                target_fields.push(Field::new(name, DataType::Null, true));
            }
        }
        let target_schema = Arc::new(Schema::new_with_metadata(
            target_fields,
            src_schema.metadata().clone(),
        ));
        align_existing_batch_to_schema(self, &target_schema)
    }

    fn cast_to_schema(&self, target_schema: &Schema) -> Result<RecordBatch> {
        let arc_schema = Arc::new(target_schema.clone());
        align_existing_batch_to_schema(self, &arc_schema)
    }

    fn cast_for_type<T: BaseArrowRecord>(&self) -> Result<RecordBatch> {
        match T::inferred_arrow_schema() {
            Some(ts) => align_existing_batch_to_schema(self, &ts),
            None => Ok(self.clone()),
        }
    }

    fn iter_as<T: BaseArrowRecord>(&self) -> Result<BatchTypedIter<T>> {
        BatchTypedIter::<T>::new(self)
    }

    fn to_vec_as<T: BaseArrowRecord>(&self) -> Result<Vec<T>> {
        T::from_arrow_batch(self)
    }

    fn get_str_resolved(&self, col: &str, row: usize) -> Option<String> {
        let idx = self.column_index_resolved(col)?;
        cell_as_string(
            self.column(idx).as_ref(),
            Some(self.schema_ref().field(idx)),
            row,
        )
    }

    fn get_i64_resolved(&self, col: &str, row: usize) -> Option<i64> {
        let arr = self.column_resolved(col)?;
        cell_as_i64(arr.as_ref(), row)
    }

    fn get_f64_resolved(&self, col: &str, row: usize) -> Option<f64> {
        let arr = self.column_resolved(col)?;
        cell_as_f64(arr.as_ref(), row)
    }

    fn get_bool_resolved(&self, col: &str, row: usize) -> Option<bool> {
        let arr = self.column_resolved(col)?;
        cell_as_bool(arr.as_ref(), row)
    }

    fn get_uuid_resolved(&self, col: &str, row: usize) -> Option<Uuid> {
        let arr = self.column_resolved(col)?;
        if let Some(u) = extract_uuid_at(arr.as_ref(), row) {
            return Some(u);
        }
        cell_as_string(arr.as_ref(), None, row).and_then(|s| parse_uuid_flexible(&s))
    }

    fn get_timestamp_ns_resolved(&self, col: &str, row: usize) -> Option<i64> {
        let arr = self.column_resolved(col)?;
        cell_as_timestamp_ns(arr.as_ref(), row)
    }

    fn get_variant_resolved(&self, col: &str, row: usize) -> Option<VariantValue> {
        let arr = self.column_resolved(col)?;
        cell_as_variant(arr.as_ref(), row)
    }
}

/// Ergonomic extension helpers over slices of [`RecordBatch`]es (`&[RecordBatch]` / `Vec<RecordBatch>`).
pub trait ArrowBatchesExt {
    /// Total number of rows across all batches.
    fn total_rows(&self) -> usize;

    /// Returns `true` if there are `0` rows across all batches.
    fn is_empty_rows(&self) -> bool {
        self.total_rows() == 0
    }

    /// Best-effort aligns & casts all batches to `target_schema`.
    fn cast_all_to_schema(&self, target_schema: &Schema) -> Result<Vec<RecordBatch>>;

    /// Evolves/unifies schemas across potentially heterogeneous batches (auto-casting mismatched types
    /// and filling missing columns!) and concatenates them into a single `RecordBatch` (`Ok(None)` if empty).
    fn concat_aligned(&self) -> Result<Option<RecordBatch>>;

    /// Returns a synchronous [`TableIterator<T>`] across all batches.
    fn iter_as<T: BaseArrowRecord>(&self) -> TableIterator<T>;

    /// Collects all rows across all batches into `Vec<T>`.
    fn to_vec_as<T: BaseArrowRecord>(&self) -> Result<Vec<T>>;
}

impl ArrowBatchesExt for [RecordBatch] {
    fn total_rows(&self) -> usize {
        self.iter().map(RecordBatch::num_rows).sum()
    }

    fn cast_all_to_schema(&self, target_schema: &Schema) -> Result<Vec<RecordBatch>> {
        let arc_schema = Arc::new(target_schema.clone());
        self.iter()
            .map(|b| align_existing_batch_to_schema(b, &arc_schema))
            .collect()
    }

    fn concat_aligned(&self) -> Result<Option<RecordBatch>> {
        if self.is_empty() {
            return Ok(None);
        }
        let mut unified_schema = self[0].schema();
        let mut pre_aligned = Vec::with_capacity(self.len());
        for b in self {
            let res = evolve_and_align_batch(unified_schema.as_ref(), b, true, true)?;
            unified_schema = res.evolved_schema;
            pre_aligned.push(res.aligned_batch);
        }
        for b in &mut pre_aligned {
            if b.schema().as_ref() != unified_schema.as_ref() {
                *b = align_existing_batch_to_schema(b, &unified_schema)?;
            }
        }
        let merged = arrow_select::concat::concat_batches(&unified_schema, &pre_aligned)
            .map_err(|e| Error::Cache(format!("concat_aligned failed: {e}")))?;
        Ok(Some(merged))
    }

    fn iter_as<T: BaseArrowRecord>(&self) -> TableIterator<T> {
        TableIterator::<T>::from_batches(self)
    }

    fn to_vec_as<T: BaseArrowRecord>(&self) -> Result<Vec<T>> {
        let mut out = Vec::with_capacity(self.total_rows());
        for b in self {
            if b.num_rows() > 0 {
                out.extend(T::from_arrow_batch(b)?);
            }
        }
        Ok(out)
    }
}
