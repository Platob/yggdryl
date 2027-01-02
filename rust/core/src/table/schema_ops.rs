//! Centralized Apache Arrow `Schema` & `Field` Metadata Codec, Auto-Cast on Write,
//! Auto-Add-Columns Schema Evolution, and Vectorized `UPDATE` / `DELETE` Batch Operators.

use std::collections::HashMap;
use std::sync::Arc;

use arrow_array::{
    Array, ArrayRef, BooleanArray, RecordBatch, RecordBatchOptions, new_null_array,
};
use arrow_schema::{DataType, Field, Schema, TimeUnit};
use arrow_select::filter::filter_record_batch as arrow_filter_batch;
use arrow_select::zip::zip as arrow_zip;
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::expr::{Expression, evaluate_boolean_mask, evaluate_scalar};

// =============================================================================
// 3-Pass Column Name Resolver (1. Exact -> 2. Case-Insensitive -> 3. snake_case)
// =============================================================================

/// Normalizes any column identifier (`camelCase`, `PascalCase`, `HTTPStatusCode`, `kebab-case`,
/// `dot.separated`, `space separated`) into canonical lowercase `snake_case`.
pub fn to_snake_case(input: &str) -> String {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = trimmed.chars().collect();
    let mut out = String::with_capacity(chars.len() + 4);
    let mut prev_was_sep = true;

    for i in 0..chars.len() {
        let ch = chars[i];
        if !ch.is_alphanumeric() {
            if !prev_was_sep && !out.is_empty() {
                out.push('_');
                prev_was_sep = true;
            }
            continue;
        }
        if ch.is_uppercase() {
            let prev_is_lower_or_digit =
                i > 0 && (chars[i - 1].is_lowercase() || chars[i - 1].is_ascii_digit());
            let next_is_lower = i + 1 < chars.len() && chars[i + 1].is_lowercase();
            let prev_is_upper = i > 0 && chars[i - 1].is_uppercase();
            if !prev_was_sep && !out.is_empty() && (prev_is_lower_or_digit || (prev_is_upper && next_is_lower)) {
                out.push('_');
            }
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
            prev_was_sep = false;
        } else {
            out.push(ch);
            prev_was_sep = false;
        }
    }

    while out.ends_with('_') {
        out.pop();
    }
    out
}

/// Resolves `query` against `schema` using a 3-pass cascade:
/// 1. **Pass 1 (Fastest O(1) / exact match)**: exact case-sensitive match (`field.name() == query`).
/// 2. **Pass 2 (Case-insensitive)**: `eq_ignore_ascii_case` (with full Unicode lowercase fallback).
/// 3. **Pass 3 (`snake_case`)**: `to_snake_case(field.name()) == to_snake_case(query)`.
pub fn resolve_column_index(schema: &Schema, query: &str) -> Option<usize> {
    if let Ok(exact) = schema.index_of(query) {
        return Some(exact);
    }
    resolve_fields_iter_index(schema.fields().iter().map(|f| f.as_ref()), query)
}

/// Resolves `query` against an Arrow `Fields` collection (e.g. `StructArray` child fields)
/// using the 3-pass cascade (1. exact -> 2. case-insensitive -> 3. `snake_case`).
pub fn resolve_struct_field_index(fields: &arrow_schema::Fields, query: &str) -> Option<usize> {
    resolve_fields_iter_index(fields.iter().map(|f| f.as_ref()), query)
}

/// Resolves `query` against a slice of `Field`s using the 3-pass cascade.
pub fn resolve_fields_slice_index(fields: &[Field], query: &str) -> Option<usize> {
    resolve_fields_iter_index(fields.iter(), query)
}

fn resolve_fields_iter_index<'a, I>(fields: I, query: &str) -> Option<usize>
where
    I: Iterator<Item = &'a Field> + Clone,
{
    let q = query.trim();
    if q.is_empty() {
        return None;
    }
    // Pass 1: exact case-sensitive
    for (i, f) in fields.clone().enumerate() {
        if f.name() == q {
            return Some(i);
        }
    }
    // Pass 2: case-insensitive
    if q.is_ascii() {
        for (i, f) in fields.clone().enumerate() {
            if f.name().eq_ignore_ascii_case(q) {
                return Some(i);
            }
        }
    } else {
        let ql = q.to_lowercase();
        for (i, f) in fields.clone().enumerate() {
            if f.name().to_lowercase() == ql {
                return Some(i);
            }
        }
    }
    // Pass 3: canonical `snake_case`
    let q_snake = to_snake_case(q);
    if !q_snake.is_empty() {
        for (i, f) in fields.enumerate() {
            if to_snake_case(f.name()) == q_snake {
                return Some(i);
            }
        }
    }
    None
}

/// Synthesizes a missing column array of length `nrows` for `field`:
/// - Honors explicit field default metadata (`"yggdryl.default"`, `"default"`, `"iceberg.write-default"`, `"iceberg.initial-default"`),
///   parsing and casting the default literal to `field.data_type()`!
/// - Otherwise emits `new_null_array(field.data_type(), nrows)` when `field.is_nullable()`.
/// - When `!field.is_nullable()`, synthesizes safe non-null zero/empty/UUIDv7/recursive-struct defaults!
pub fn create_missing_column_fill(field: &Field, nrows: usize) -> Result<ArrayRef> {
    if let Some(default_raw) = field
        .metadata()
        .get("yggdryl.default")
        .or_else(|| field.metadata().get("default"))
        .or_else(|| field.metadata().get("iceberg.write-default"))
        .or_else(|| field.metadata().get("iceberg.initial-default"))
    {
        let repeated: ArrayRef = Arc::new(arrow_array::StringArray::from(vec![
            default_raw.as_str();
            nrows
        ]));
        if let Ok(casted) =
            cast_column_smart_with_field(&repeated, field.data_type(), Some(field), None)
        {
            return Ok(casted);
        }
    }

    if field.is_nullable() {
        return Ok(new_null_array(field.data_type(), nrows));
    }

    create_non_null_default_array(field, nrows)
}

fn create_non_null_default_array(field: &Field, nrows: usize) -> Result<ArrayRef> {
    use arrow_array::{
        BinaryArray, FixedSizeBinaryArray, FixedSizeListArray, Float32Array, Float64Array,
        Int8Array, Int16Array, Int32Array, Int64Array, LargeBinaryArray, LargeStringArray,
        ListArray, StringArray, StructArray, TimestampMicrosecondArray, TimestampMillisecondArray,
        TimestampNanosecondArray, TimestampSecondArray, UInt8Array, UInt16Array, UInt32Array,
        UInt64Array,
    };
    use arrow_buffer::OffsetBuffer;

    let dt = field.data_type();
    if crate::uuid_ext::is_arrow_uuid_field(Some(field), dt)
        && matches!(dt, DataType::FixedSizeBinary(16))
    {
        let uuids: Vec<Option<uuid::Uuid>> =
            (0..nrows).map(|_| Some(crate::uuid_ext::uuid_v7_now())).collect();
        return Ok(Arc::new(crate::uuid_ext::uuids_to_arrow_array(&uuids)));
    }
    if field
        .metadata()
        .get("ARROW:extension:name")
        .is_some_and(|v| v == crate::memory::ARROW_VARIANT_EXT_NAME)
        && matches!(dt, DataType::Binary)
    {
        let empty_var = crate::memory::VariantValue::Null.encode_binary();
        let refs: Vec<&[u8]> = vec![empty_var.as_slice(); nrows];
        return Ok(Arc::new(BinaryArray::from_vec(refs)));
    }

    let arr: ArrayRef = match dt {
        DataType::Null => new_null_array(&DataType::Null, nrows),
        DataType::Boolean => Arc::new(BooleanArray::from(vec![false; nrows])),
        DataType::Int8 => Arc::new(Int8Array::from(vec![0i8; nrows])),
        DataType::Int16 => Arc::new(Int16Array::from(vec![0i16; nrows])),
        DataType::Int32 => Arc::new(Int32Array::from(vec![0i32; nrows])),
        DataType::Int64 => Arc::new(Int64Array::from(vec![0i64; nrows])),
        DataType::UInt8 => Arc::new(UInt8Array::from(vec![0u8; nrows])),
        DataType::UInt16 => Arc::new(UInt16Array::from(vec![0u16; nrows])),
        DataType::UInt32 => Arc::new(UInt32Array::from(vec![0u32; nrows])),
        DataType::UInt64 => Arc::new(UInt64Array::from(vec![0u64; nrows])),
        DataType::Float32 => Arc::new(Float32Array::from(vec![0.0f32; nrows])),
        DataType::Float64 => Arc::new(Float64Array::from(vec![0.0f64; nrows])),
        DataType::Utf8 => Arc::new(StringArray::from(vec![""; nrows])),
        DataType::LargeUtf8 => Arc::new(LargeStringArray::from(vec![""; nrows])),
        DataType::Binary => Arc::new(BinaryArray::from_vec(vec![&b""[..]; nrows])),
        DataType::LargeBinary => Arc::new(LargeBinaryArray::from_vec(vec![&b""[..]; nrows])),
        DataType::FixedSizeBinary(w) => {
            let zero = vec![0u8; (*w).max(0) as usize];
            let items: Vec<Option<&[u8]>> = vec![Some(zero.as_slice()); nrows];
            Arc::new(
                FixedSizeBinaryArray::try_from_sparse_iter_with_size(items.into_iter(), *w)
                    .map_err(|e| Error::Cache(format!("default FixedSizeBinary({w}) failed: {e}")))?,
            )
        }
        DataType::Timestamp(TimeUnit::Nanosecond, tz) => {
            let mut a = TimestampNanosecondArray::from(vec![0i64; nrows]);
            if let Some(t) = tz {
                a = a.with_timezone(Arc::clone(t));
            }
            Arc::new(a)
        }
        DataType::Timestamp(TimeUnit::Microsecond, tz) => {
            let mut a = TimestampMicrosecondArray::from(vec![0i64; nrows]);
            if let Some(t) = tz {
                a = a.with_timezone(Arc::clone(t));
            }
            Arc::new(a)
        }
        DataType::Timestamp(TimeUnit::Millisecond, tz) => {
            let mut a = TimestampMillisecondArray::from(vec![0i64; nrows]);
            if let Some(t) = tz {
                a = a.with_timezone(Arc::clone(t));
            }
            Arc::new(a)
        }
        DataType::Timestamp(TimeUnit::Second, tz) => {
            let mut a = TimestampSecondArray::from(vec![0i64; nrows]);
            if let Some(t) = tz {
                a = a.with_timezone(Arc::clone(t));
            }
            Arc::new(a)
        }
        DataType::List(item_field) => {
            let empty_vals = create_missing_column_fill(item_field.as_ref(), 0)?;
            let offsets = OffsetBuffer::new_zeroed(nrows);
            Arc::new(
                ListArray::try_new(Arc::clone(item_field), offsets, empty_vals, None)
                    .map_err(|e| Error::Cache(format!("default ListArray failed: {e}")))?,
            )
        }
        DataType::FixedSizeList(item_field, fixed_len) => {
            let total = nrows.saturating_mul((*fixed_len).max(0) as usize);
            let inner = create_non_null_default_array(item_field.as_ref(), total)?;
            Arc::new(
                FixedSizeListArray::try_new(Arc::clone(item_field), *fixed_len, inner, None)
                    .map_err(|e| Error::Cache(format!("default FixedSizeListArray failed: {e}")))?,
            )
        }
        DataType::Struct(sub_fields) => {
            let mut sub_cols = Vec::with_capacity(sub_fields.len());
            for sf in sub_fields {
                sub_cols.push(create_missing_column_fill(sf.as_ref(), nrows)?);
            }
            Arc::new(
                StructArray::try_new(sub_fields.clone(), sub_cols, None)
                    .map_err(|e| Error::Cache(format!("default StructArray failed: {e}")))?,
            )
        }
        other => new_null_array(other, nrows),
    };
    Ok(arr)
}

/// Result of aligning & evolving an incoming `RecordBatch` against a table's current Arrow `Schema`.
#[derive(Debug, Clone)]
pub struct SchemaAlignmentResult {
    pub evolved_schema: Arc<Schema>,
    pub aligned_batch: RecordBatch,
    pub schema_changed: bool,
    pub added_columns: Vec<String>,
    pub casted_columns: Vec<String>,
}

/// Aligns `incoming` to `current_schema`:
/// - Resolves columns via 3-pass matching (1. exact -> 2. case-insensitive -> 3. `snake_case`).
/// - When `auto_add_columns == true`, appends unseen columns from `incoming` (marked nullable) onto `evolved_schema`.
/// - When `auto_cast == true`, casts mismatched incoming column types (including UUIDs, nested structs/lists, Variant, and 64-bit nanosecond timestamps) to match `evolved_schema`.
/// - Fills any columns missing from `incoming` using field defaults or typed `NULL` arrays.
/// - Preserves & merges both `Schema` and `Field` Arrow metadata!
pub fn evolve_and_align_batch(
    current_schema: &Schema,
    incoming: &RecordBatch,
    auto_cast: bool,
    auto_add_columns: bool,
) -> Result<SchemaAlignmentResult> {
    let inc_schema = incoming.schema();
    let mut fields: Vec<Field> = current_schema
        .fields()
        .iter()
        .map(|f| f.as_ref().clone())
        .collect();
    let mut schema_changed = false;
    let mut added_columns = Vec::new();
    let mut casted_columns = Vec::new();

    // 1. Check incoming columns for unknown fields -> auto-add or reject
    for inc_field_arc in inc_schema.fields() {
        let inc_field = inc_field_arc.as_ref();
        let found = resolve_fields_slice_index(&fields, inc_field.name());
        if found.is_none() {
            if !auto_add_columns {
                return Err(Error::Config(format!(
                    "incoming batch contains unknown column '{}' not in table schema (auto_add_columns=false)",
                    inc_field.name()
                )));
            }
            let mut added = Field::new(
                inc_field.name(),
                upgrade_timestamp_dtype_to_ns(inc_field.data_type()),
                true, // Newly added column must be nullable for existing historical rows!
            );
            added.set_metadata(inc_field.metadata().clone());
            fields.push(added);
            added_columns.push(inc_field.name().clone());
            schema_changed = true;
        }
    }

    // 2. Build aligned column arrays in `fields` order
    let nrows = incoming.num_rows();
    let mut out_cols: Vec<ArrayRef> = Vec::with_capacity(fields.len());

    for target_field in &mut fields {
        let inc_idx = resolve_column_index(inc_schema.as_ref(), target_field.name());

        match inc_idx {
            Some(idx) => {
                let src_col = incoming.column(idx);
                let src_field = inc_schema.field(idx);

                // Merge incoming field metadata (without overwriting existing field keys)
                if !src_field.metadata().is_empty() {
                    let mut merged_fmeta = src_field.metadata().clone();
                    merged_fmeta.extend(target_field.metadata().clone());
                    if merged_fmeta != *target_field.metadata() {
                        target_field.set_metadata(merged_fmeta);
                        schema_changed = true;
                    }
                }

                // Promote nullability if incoming has nulls and `auto_cast || auto_add_columns`
                if src_col.null_count() > 0 && !target_field.is_nullable() {
                    if auto_cast || auto_add_columns {
                        let meta = target_field.metadata().clone();
                        *target_field =
                            Field::new(target_field.name(), target_field.data_type().clone(), true)
                                .with_metadata(meta);
                        schema_changed = true;
                    } else {
                        return Err(Error::Config(format!(
                            "column '{}' is non-nullable in table schema, but incoming batch contains {} NULL(s)",
                            target_field.name(),
                            src_col.null_count()
                        )));
                    }
                }

                let target_is_variant = target_field
                    .metadata()
                    .get("ARROW:extension:name")
                    .map(|v| v == crate::memory::ARROW_VARIANT_EXT_NAME || v == "arrow.json")
                    .unwrap_or(false);
                let src_is_variant = src_field
                    .metadata()
                    .get("ARROW:extension:name")
                    .map(|v| v == crate::memory::ARROW_VARIANT_EXT_NAME || v == "arrow.json")
                    .unwrap_or(false);

                if src_col.data_type() == target_field.data_type()
                    && (!target_is_variant || src_is_variant)
                {
                    out_cols.push(Arc::clone(src_col));
                } else if !auto_cast {
                    return Err(Error::Config(format!(
                        "type mismatch on column '{}': table expects {:?}, incoming batch has {:?} (auto_cast=false)",
                        target_field.name(),
                        target_field.data_type(),
                        src_col.data_type()
                    )));
                } else {
                    let casted = cast_column_smart_with_field(
                        src_col,
                        target_field.data_type(),
                        Some(target_field),
                        Some(src_field),
                    )?;
                    casted_columns.push(target_field.name().clone());
                    out_cols.push(casted);
                }
            }
            None => {
                let has_default = target_field.metadata().contains_key("yggdryl.default")
                    || target_field.metadata().contains_key("default")
                    || target_field.metadata().contains_key("iceberg.write-default")
                    || target_field.metadata().contains_key("iceberg.initial-default");
                if !target_field.is_nullable() && !has_default {
                    if auto_add_columns || auto_cast {
                        let meta = target_field.metadata().clone();
                        *target_field =
                            Field::new(target_field.name(), target_field.data_type().clone(), true)
                                .with_metadata(meta);
                        schema_changed = true;
                    } else {
                        return Err(Error::Config(format!(
                            "incoming batch is missing non-nullable column '{}'",
                            target_field.name()
                        )));
                    }
                }
                out_cols.push(create_missing_column_fill(target_field, nrows)?);
            }
        }
    }

    // Merge Schema-level metadata (preserving existing keys, adding new incoming keys)
    let mut merged_smeta = inc_schema.metadata().clone();
    merged_smeta.extend(current_schema.metadata().clone());
    if merged_smeta != *current_schema.metadata() {
        schema_changed = true;
    }

    let evolved_schema = Arc::new(Schema::new_with_metadata(fields, merged_smeta));
    let mut opts = RecordBatchOptions::new();
    opts = opts.with_row_count(Some(nrows));
    let aligned_batch = RecordBatch::try_new_with_options(
        Arc::clone(&evolved_schema),
        out_cols,
        &opts,
    )
    .map_err(|e| Error::Cache(format!("schema-aligned RecordBatch build failed: {e}")))?;

    Ok(SchemaAlignmentResult {
        evolved_schema,
        aligned_batch,
        schema_changed,
        added_columns,
        casted_columns,
    })
}

/// If `field` is non-nullable (`!field.is_nullable()`) and `col` contains any NULL slots
/// (`col.null_count() > 0`), coalesces ONLY the NULL slots using [`create_non_null_default_array`]
/// (or explicit `"yggdryl.default"` metadata) via `arrow_select::zip::zip` so `RecordBatch`,
/// `StructArray`, and `ListArray` invariants never fail on unmasked NULLs!
pub fn coalesce_nulls_for_field(col: ArrayRef, field: &Field) -> Result<ArrayRef> {
    if field.is_nullable() || col.null_count() == 0 {
        return Ok(col);
    }
    let fill = create_missing_column_fill(field, col.len())?;
    if fill.null_count() > 0 {
        return Ok(col);
    }
    let is_null_mask = BooleanArray::from(
        (0..col.len())
            .map(|i| col.is_null(i))
            .collect::<Vec<bool>>(),
    );
    arrow_select::zip::zip(&is_null_mask, &fill, &col).map_err(|e| {
        Error::Cache(format!(
            "coalesce_nulls_for_field failed for '{}': {e}",
            field.name()
        ))
    })
}

/// Widens, reorders, or best-effort casts an existing `RecordBatch` to `target_schema`
/// using 3-pass column resolution (`exact` -> `case-insensitive` -> `snake_case`), deep nested
/// inner casting (`Struct`, `List`, `FixedSizeList`, `Uuid`, `Variant`), and missing-column fills!
pub fn align_existing_batch_to_schema(
    batch: &RecordBatch,
    target_schema: &Arc<Schema>,
) -> Result<RecordBatch> {
    if batch.schema().as_ref() == target_schema.as_ref() {
        return Ok(batch.clone());
    }
    let nrows = batch.num_rows();
    let src_schema = batch.schema();
    let mut cols = Vec::with_capacity(target_schema.fields().len());

    for tf in target_schema.fields() {
        match resolve_column_index(src_schema.as_ref(), tf.name()) {
            Some(idx) => {
                let c = batch.column(idx);
                let sf = src_schema.field(idx);
                let target_is_variant = tf
                    .metadata()
                    .get("ARROW:extension:name")
                    .is_some_and(|v| v == crate::memory::ARROW_VARIANT_EXT_NAME || v == "arrow.json");
                let src_is_variant = sf
                    .metadata()
                    .get("ARROW:extension:name")
                    .is_some_and(|v| v == crate::memory::ARROW_VARIANT_EXT_NAME || v == "arrow.json");
                let target_is_uuid = crate::uuid_ext::is_arrow_uuid_field(Some(tf.as_ref()), tf.data_type());
                let src_is_uuid = crate::uuid_ext::is_arrow_uuid_field(Some(sf), c.data_type());

                let casted = if c.data_type() == tf.data_type()
                    && target_is_variant == src_is_variant
                    && target_is_uuid == src_is_uuid
                {
                    Arc::clone(c)
                } else {
                    cast_column_smart_with_field(
                        c,
                        tf.data_type(),
                        Some(tf.as_ref()),
                        Some(sf),
                    )?
                };
                cols.push(coalesce_nulls_for_field(casted, tf.as_ref())?);
            }
            None => {
                cols.push(create_missing_column_fill(tf.as_ref(), nrows)?);
            }
        }
    }

    let mut opts = RecordBatchOptions::new();
    opts = opts.with_row_count(Some(nrows));
    RecordBatch::try_new_with_options(Arc::clone(target_schema), cols, &opts)
        .map_err(|e| Error::Cache(format!("align_existing_batch_to_schema failed: {e}")))
}

/// Upgrades any non-nanosecond `Timestamp` types in `schema` to 64-bit `TimeUnit::Nanosecond` (`UTC`),
/// preserving all `Schema` and `Field` metadata.
pub fn upgrade_schema_timestamps_to_ns(schema: &Schema) -> Schema {
    let fields: Vec<Field> = schema
        .fields()
        .iter()
        .map(|f| {
            let new_dt = upgrade_timestamp_dtype_to_ns(f.data_type());
            if &new_dt == f.data_type() {
                f.as_ref().clone()
            } else {
                Field::new(f.name(), new_dt, f.is_nullable()).with_metadata(f.metadata().clone())
            }
        })
        .collect();
    Schema::new_with_metadata(fields, schema.metadata().clone())
}

pub fn upgrade_timestamp_dtype_to_ns(dt: &DataType) -> DataType {
    match dt {
        DataType::Timestamp(TimeUnit::Nanosecond, Some(tz)) => {
            DataType::Timestamp(TimeUnit::Nanosecond, Some(Arc::clone(tz)))
        }
        DataType::Timestamp(_, None) => {
            DataType::Timestamp(TimeUnit::Nanosecond, Some("UTC".into()))
        }
        DataType::Timestamp(_, Some(tz)) => {
            DataType::Timestamp(TimeUnit::Nanosecond, Some(Arc::clone(tz)))
        }
        other => other.clone(),
    }
}

/// Upgrades all non-nanosecond `Timestamp` columns inside `batch` to 64-bit `TimeUnit::Nanosecond` (`UTC`).
pub fn upgrade_batch_timestamps_to_ns(batch: &RecordBatch) -> Result<RecordBatch> {
    let needs_upgrade = batch.schema().fields().iter().any(|f| {
        matches!(
            f.data_type(),
            DataType::Timestamp(u, tz) if *u != TimeUnit::Nanosecond || tz.is_none()
        )
    });
    if !needs_upgrade {
        return Ok(batch.clone());
    }
    let target_schema = Arc::new(upgrade_schema_timestamps_to_ns(batch.schema().as_ref()));
    align_existing_batch_to_schema(batch, &target_schema)
}

/// Smart column caster delegating to zero-config metadata-aware [`crate::expr::cast_array_flexible_with_field`].
pub fn cast_column_smart(col: &ArrayRef, target_dt: &DataType) -> Result<ArrayRef> {
    cast_column_smart_with_field(col, target_dt, None, None)
}

/// Metadata-aware smart column caster inspecting source & target Arrow `Field` metadata
/// (`arrow.variant`, `arrow.json`, `yggdryl.time_unit`, `unit`, etc.) with zero user configuration!
pub fn cast_column_smart_with_field(
    col: &ArrayRef,
    target_dt: &DataType,
    target_field: Option<&Field>,
    src_field: Option<&Field>,
) -> Result<ArrayRef> {
    crate::expr::cast_array_flexible_with_field(col, target_dt, target_field, src_field)
}

// =============================================================================
// Vectorized `UPDATE ... WHERE` & `DELETE ... WHERE` Batch Helpers
// =============================================================================

/// Applies `SET col = expr, ... WHERE predicate` in vectorized fashion over `batch`.
/// Returns `(updated_batch, matched_row_count)`.
pub fn update_record_batch_where(
    batch: &RecordBatch,
    predicate: &Expression,
    assignments: &[(String, Expression)],
) -> Result<(RecordBatch, u64)> {
    if batch.num_rows() == 0 || assignments.is_empty() {
        return Ok((batch.clone(), 0));
    }
    let mask = evaluate_boolean_mask(predicate, batch)?;
    let matched = mask.true_count() as u64;
    if matched == 0 {
        return Ok((batch.clone(), 0));
    }

    let schema = batch.schema();
    let mut new_cols: Vec<ArrayRef> = batch.columns().to_vec();

    for (col_name, assign_expr) in assignments {
        let idx = resolve_column_index(schema.as_ref(), col_name).ok_or_else(|| {
            Error::Config(format!(
                "UPDATE target column '{col_name}' does not exist in table schema"
            ))
        })?;

        let target_field = schema.field(idx);
        let evaluated = evaluate_scalar(assign_expr, batch)?;
        let casted = cast_column_smart_with_field(
            &evaluated,
            target_field.data_type(),
            Some(target_field),
            None,
        )?;
        let zipped = arrow_zip(&mask, &casted, &new_cols[idx])
            .map_err(|e| Error::Cache(format!("Arrow zip UPDATE on '{col_name}' failed: {e}")))?;
        new_cols[idx] = zipped;
    }

    let mut opts = RecordBatchOptions::new();
    opts = opts.with_row_count(Some(batch.num_rows()));
    let updated = RecordBatch::try_new_with_options(schema, new_cols, &opts)
        .map_err(|e| Error::Cache(format!("UPDATE RecordBatch rebuild failed: {e}")))?;
    Ok((updated, matched))
}

/// Removes rows where `predicate` evaluates to `true`, returning `(remaining_batch, deleted_row_count)`.
pub fn delete_record_batch_where(
    batch: &RecordBatch,
    predicate: &Expression,
) -> Result<(RecordBatch, u64)> {
    if batch.num_rows() == 0 {
        return Ok((batch.clone(), 0));
    }
    let del_mask = evaluate_boolean_mask(predicate, batch)?;
    let deleted = del_mask.true_count() as u64;
    if deleted == 0 {
        return Ok((batch.clone(), 0));
    }
    if deleted == batch.num_rows() as u64 {
        return Ok((RecordBatch::new_empty(batch.schema()), deleted));
    }
    let keep_vals: Vec<bool> = (0..del_mask.len())
        .map(|i| del_mask.is_null(i) || !del_mask.value(i))
        .collect();
    let keep_mask = BooleanArray::from(keep_vals);
    let kept = arrow_filter_batch(batch, &keep_mask)
        .map_err(|e| Error::Cache(format!("Arrow DELETE filter failed: {e}")))?;
    Ok((kept, deleted))
}

// =============================================================================
// Lossless JSON Arrow Schema + Field Metadata Sidecar Codec
// =============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SerializedArrowSchema {
    #[serde(default)]
    metadata: HashMap<String, String>,
    fields: Vec<SerializedArrowField>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SerializedArrowField {
    name: String,
    data_type: SerializedDataType,
    nullable: bool,
    #[serde(default)]
    metadata: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum SerializedDataType {
    Null,
    Boolean,
    Int8,
    Int16,
    Int32,
    Int64,
    UInt8,
    UInt16,
    UInt32,
    UInt64,
    Float32,
    Float64,
    Utf8,
    LargeUtf8,
    Binary,
    LargeBinary,
    FixedSizeBinary { size: i32 },
    TimestampNs { tz: Option<String> },
    TimestampUs { tz: Option<String> },
    TimestampMs { tz: Option<String> },
    TimestampS { tz: Option<String> },
    List { item: Box<SerializedArrowField> },
    FixedSizeList { item: Box<SerializedArrowField>, size: i32 },
    Struct { fields: Vec<SerializedArrowField> },
}

impl SerializedDataType {
    fn from_arrow(dt: &DataType) -> Self {
        match dt {
            DataType::Null => Self::Null,
            DataType::Boolean => Self::Boolean,
            DataType::Int8 => Self::Int8,
            DataType::Int16 => Self::Int16,
            DataType::Int32 => Self::Int32,
            DataType::Int64 => Self::Int64,
            DataType::UInt8 => Self::UInt8,
            DataType::UInt16 => Self::UInt16,
            DataType::UInt32 => Self::UInt32,
            DataType::UInt64 => Self::UInt64,
            DataType::Float32 => Self::Float32,
            DataType::Float64 => Self::Float64,
            DataType::Utf8 => Self::Utf8,
            DataType::LargeUtf8 => Self::LargeUtf8,
            DataType::Binary => Self::Binary,
            DataType::LargeBinary => Self::LargeBinary,
            DataType::FixedSizeBinary(size) => Self::FixedSizeBinary { size: *size },
            DataType::Timestamp(TimeUnit::Nanosecond, tz) => Self::TimestampNs {
                tz: tz.as_ref().map(|s| s.to_string()),
            },
            DataType::Timestamp(TimeUnit::Microsecond, tz) => Self::TimestampUs {
                tz: tz.as_ref().map(|s| s.to_string()),
            },
            DataType::Timestamp(TimeUnit::Millisecond, tz) => Self::TimestampMs {
                tz: tz.as_ref().map(|s| s.to_string()),
            },
            DataType::Timestamp(TimeUnit::Second, tz) => Self::TimestampS {
                tz: tz.as_ref().map(|s| s.to_string()),
            },
            DataType::List(item) | DataType::LargeList(item) => Self::List {
                item: Box::new(SerializedArrowField::from_arrow(item)),
            },
            DataType::FixedSizeList(item, size) => Self::FixedSizeList {
                item: Box::new(SerializedArrowField::from_arrow(item)),
                size: *size,
            },
            DataType::Struct(fields) => Self::Struct {
                fields: fields
                    .iter()
                    .map(|f| SerializedArrowField::from_arrow(f))
                    .collect(),
            },
            _ => Self::Utf8,
        }
    }

    fn to_arrow(&self) -> DataType {
        match self {
            Self::Null => DataType::Null,
            Self::Boolean => DataType::Boolean,
            Self::Int8 => DataType::Int8,
            Self::Int16 => DataType::Int16,
            Self::Int32 => DataType::Int32,
            Self::Int64 => DataType::Int64,
            Self::UInt8 => DataType::UInt8,
            Self::UInt16 => DataType::UInt16,
            Self::UInt32 => DataType::UInt32,
            Self::UInt64 => DataType::UInt64,
            Self::Float32 => DataType::Float32,
            Self::Float64 => DataType::Float64,
            Self::Utf8 => DataType::Utf8,
            Self::LargeUtf8 => DataType::LargeUtf8,
            Self::Binary => DataType::Binary,
            Self::LargeBinary => DataType::LargeBinary,
            Self::FixedSizeBinary { size } => DataType::FixedSizeBinary(*size),
            Self::TimestampNs { tz } => DataType::Timestamp(
                TimeUnit::Nanosecond,
                tz.as_deref().map(Arc::from),
            ),
            Self::TimestampUs { tz } => DataType::Timestamp(
                TimeUnit::Microsecond,
                tz.as_deref().map(Arc::from),
            ),
            Self::TimestampMs { tz } => DataType::Timestamp(
                TimeUnit::Millisecond,
                tz.as_deref().map(Arc::from),
            ),
            Self::TimestampS { tz } => DataType::Timestamp(
                TimeUnit::Second,
                tz.as_deref().map(Arc::from),
            ),
            Self::List { item } => DataType::List(Arc::new(item.to_arrow())),
            Self::FixedSizeList { item, size } => {
                DataType::FixedSizeList(Arc::new(item.to_arrow()), *size)
            }
            Self::Struct { fields } => {
                let f: Vec<Field> = fields.iter().map(SerializedArrowField::to_arrow).collect();
                DataType::Struct(f.into())
            }
        }
    }
}

impl SerializedArrowField {
    fn from_arrow(f: &Field) -> Self {
        Self {
            name: f.name().clone(),
            data_type: SerializedDataType::from_arrow(f.data_type()),
            nullable: f.is_nullable(),
            metadata: f.metadata().clone().into(),
        }
    }

    fn to_arrow(&self) -> Field {
        Field::new(&self.name, self.data_type.to_arrow(), self.nullable)
            .with_metadata(self.metadata.clone())
    }
}

fn metadata_map_approx_bytes<'a, I>(map: I) -> usize
where
    I: IntoIterator<Item = (&'a String, &'a String)>,
{
    map.into_iter().map(|(k, v)| k.len() + v.len() + 8).sum()
}

fn field_total_metadata_bytes(field: &Field) -> usize {
    let mut total = metadata_map_approx_bytes(field.metadata());
    match field.data_type() {
        DataType::List(item) | DataType::LargeList(item) | DataType::FixedSizeList(item, _) => {
            total += field_total_metadata_bytes(item.as_ref());
        }
        DataType::Struct(sub_fields) => {
            for sf in sub_fields {
                total += field_total_metadata_bytes(sf.as_ref());
            }
        }
        _ => {}
    }
    total
}

fn count_non_empty_field_metadata(field: &Field) -> usize {
    let mut count = usize::from(!field.metadata().is_empty());
    match field.data_type() {
        DataType::List(item) | DataType::LargeList(item) | DataType::FixedSizeList(item, _) => {
            count += count_non_empty_field_metadata(item.as_ref());
        }
        DataType::Struct(sub_fields) => {
            for sf in sub_fields {
                count += count_non_empty_field_metadata(sf.as_ref());
            }
        }
        _ => {}
    }
    count
}

fn compact_field_metadata_recursive(field: &Field, per_field_budget: usize) -> Field {
    let new_dt = match field.data_type() {
        DataType::List(item) => DataType::List(Arc::new(compact_field_metadata_recursive(
            item.as_ref(),
            per_field_budget,
        ))),
        DataType::LargeList(item) => DataType::LargeList(Arc::new(
            compact_field_metadata_recursive(item.as_ref(), per_field_budget),
        )),
        DataType::FixedSizeList(item, size) => DataType::FixedSizeList(
            Arc::new(compact_field_metadata_recursive(
                item.as_ref(),
                per_field_budget,
            )),
            *size,
        ),
        DataType::Struct(sub_fields) => {
            let mapped: Vec<Field> = sub_fields
                .iter()
                .map(|sf| compact_field_metadata_recursive(sf.as_ref(), per_field_budget))
                .collect();
            DataType::Struct(mapped.into())
        }
        other => other.clone(),
    };
    let new_meta = if field.metadata().is_empty() {
        HashMap::new()
    } else {
        crate::http::compact_arrow_metadata_map(field.metadata(), per_field_budget)
    };
    Field::new(field.name(), new_dt, field.is_nullable()).with_metadata(new_meta)
}

/// Computes the total approximate serialized byte footprint of `Schema::metadata()` plus all
/// nested `Field::metadata()` maps on `schema`.
pub fn schema_total_metadata_bytes(schema: &Schema) -> usize {
    let mut total = metadata_map_approx_bytes(schema.metadata());
    for f in schema.fields() {
        total += field_total_metadata_bytes(f.as_ref());
    }
    total
}

/// Compacts `Schema::metadata()` and every `Field::metadata()` (recursively) so total metadata
/// fits strictly below `max_bytes` (preserving essential Arrow extension & Yggdryl keys).
pub fn compact_schema_metadata_with_budget(schema: &Schema, max_bytes: usize) -> Schema {
    let total_meta = schema_total_metadata_bytes(schema);
    if total_meta == 0 {
        return schema.clone();
    }

    let field_def_overhead = schema
        .fields()
        .len()
        .saturating_mul(96)
        .saturating_add(256);
    let meta_budget = max_bytes
        .saturating_sub(field_def_overhead)
        .max(1024)
        .min(max_bytes);

    if total_meta <= meta_budget {
        return schema.clone();
    }

    let non_empty_fields: usize = schema
        .fields()
        .iter()
        .map(|f| count_non_empty_field_metadata(f.as_ref()))
        .sum();

    let compacted_fields: Vec<Field> =
        if let Some(raw_share) = ( {
            let raw_smeta = metadata_map_approx_bytes(schema.metadata());
            let schema_reserve = raw_smeta.min(meta_budget / 2);
            meta_budget.saturating_sub(schema_reserve)
        } )
        .checked_div(non_empty_fields)
        {
            let per_field_cap = raw_share.max(128);
            schema
                .fields()
                .iter()
                .map(|f| compact_field_metadata_recursive(f.as_ref(), per_field_cap))
                .collect()
        } else {
            schema.fields().iter().map(|f| f.as_ref().clone()).collect()
        };

    let used_by_fields: usize = compacted_fields
        .iter()
        .map(field_total_metadata_bytes)
        .sum();
    let remaining_for_schema = meta_budget.saturating_sub(used_by_fields);
    let compacted_smeta = if schema.metadata().is_empty() {
        HashMap::new()
    } else {
        crate::http::compact_arrow_metadata_map(schema.metadata(), remaining_for_schema)
    };

    Schema::new_with_metadata(compacted_fields, compacted_smeta)
}

/// Enforces `< 65 KB` ([`crate::http::MAX_METADATA_BYTES`] = `65_000`) compaction across
/// `Schema::metadata()` and all `Field::metadata()` maps before writing Parquet, Arrow IPC,
/// Avro, Excel, or `_arrow_schema.json` sidecars.
pub fn compact_schema_metadata_65kb(schema: &Schema) -> Schema {
    compact_schema_metadata_with_budget(schema, crate::http::MAX_METADATA_BYTES)
}

/// Zero-copy `RecordBatch` wrapper replacing an oversized `Schema` with [`compact_schema_metadata_65kb`].
pub fn compact_batch_schema_metadata_65kb(
    batch: &RecordBatch,
    compacted_schema: &Arc<Schema>,
) -> Result<RecordBatch> {
    if batch.schema().as_ref() == compacted_schema.as_ref() {
        return Ok(batch.clone());
    }
    let mut opts = RecordBatchOptions::new();
    opts = opts.with_row_count(Some(batch.num_rows()));
    RecordBatch::try_new_with_options(
        Arc::clone(compacted_schema),
        batch.columns().to_vec(),
        &opts,
    )
    .map_err(|e| Error::Cache(format!("compact_batch_schema_metadata_65kb failed: {e}")))
}

/// Serializes an Apache Arrow `Schema` (compacted to `< 65 KB` via [`compact_schema_metadata_65kb`])
/// to JSON bytes.
pub fn serialize_arrow_schema_json(schema: &Schema) -> Result<Vec<u8>> {
    let max_bytes = crate::http::MAX_METADATA_BYTES;
    let compacted = compact_schema_metadata_with_budget(schema, max_bytes);
    let ser = SerializedArrowSchema {
        metadata: compacted.metadata().clone().into(),
        fields: compacted
            .fields()
            .iter()
            .map(|f| SerializedArrowField::from_arrow(f))
            .collect(),
    };
    let pretty = serde_json::to_vec_pretty(&ser)?;
    if pretty.len() <= max_bytes {
        return Ok(pretty);
    }
    let compact_vec = serde_json::to_vec(&ser)?;
    if compact_vec.len() <= max_bytes {
        return Ok(compact_vec);
    }
    // Second-pass budget tightening when JSON escaping expanded string lengths
    let tighter = compact_schema_metadata_with_budget(schema, max_bytes / 2);
    let ser_tight = SerializedArrowSchema {
        metadata: tighter.metadata().clone().into(),
        fields: tighter
            .fields()
            .iter()
            .map(|f| SerializedArrowField::from_arrow(f))
            .collect(),
    };
    Ok(serde_json::to_vec(&ser_tight)?)
}

/// Deserializes an Apache Arrow `Schema` (including all `Schema` and `Field` metadata maps) from JSON bytes.
pub fn deserialize_arrow_schema_json(bytes: &[u8]) -> Result<Schema> {
    let ser: SerializedArrowSchema = serde_json::from_slice(bytes)?;
    let fields: Vec<Field> = ser.fields.iter().map(SerializedArrowField::to_arrow).collect();
    Ok(Schema::new_with_metadata(fields, ser.metadata))
}

/// Projects `schema` by user-requested column names using the 3-pass resolver
/// (1. exact case-sensitive -> 2. case-insensitive -> 3. `snake_case`), returning `(projected_schema, column_indices)`.
pub fn resolve_projection_indices(
    schema: &Schema,
    col_names: &[String],
) -> Result<(Arc<Schema>, Vec<usize>)> {
    let mut indices = Vec::with_capacity(col_names.len());
    for name in col_names {
        let idx = resolve_column_index(schema, name).ok_or_else(|| {
            Error::Config(format!(
                "projected column '{name}' not found in table schema"
            ))
        })?;
        indices.push(idx);
    }
    let projected = schema
        .project(&indices)
        .map_err(|e| Error::Cache(format!("schema projection failed: {e}")))?;
    Ok((Arc::new(projected), indices))
}
