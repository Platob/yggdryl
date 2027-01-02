//! Vectorized Apache Arrow `RecordBatch` Expression Evaluator, Streaming Relational Executor
//! (`Select`, `Filter`, `Group`, `View`, `Project`, `Sort`, `Limit`, Top-K, Hash Aggregation),
//! and Streaming Arrow `Schema` / `Field` Metadata Statistics Collector.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use arrow_array::{
    Array, ArrayRef, BinaryArray, BooleanArray, FixedSizeBinaryArray, Float32Array, Float64Array,
    Int8Array, Int16Array, Int32Array, Int64Array, LargeBinaryArray, LargeStringArray, NullArray,
    RecordBatch, RecordBatchOptions, StringArray, TimestampMicrosecondArray,
    TimestampMillisecondArray, TimestampNanosecondArray, TimestampSecondArray, UInt8Array,
    UInt16Array, UInt32Array, UInt64Array,
};
use arrow_cast::cast::{CastOptions, cast_with_options};
use arrow_schema::{DataType, Field, Schema, TimeUnit};
use arrow_select::concat::concat_batches;
use arrow_select::filter::filter_record_batch as arrow_filter_batch;
use arrow_select::take::{take as arrow_take_array, take_record_batch};
use futures_util::{StreamExt, stream};

use crate::error::{Error, Result};
use crate::expr::ast::{
    ARROW_FIELD_MAX_META_KEY, ARROW_FIELD_MIN_META_KEY, ARROW_FIELD_NON_NULL_COUNT_META_KEY,
    ARROW_FIELD_NULL_COUNT_META_KEY, ARROW_FIELD_SOURCE_EXPR_META_KEY,
    ARROW_STATS_BATCH_COUNT_META_KEY, ARROW_STATS_ROW_COUNT_META_KEY, BaseExpression, BinaryOp,
    Expression, JoinExpr, JoinKind, LiteralValue, MergeIntoExpr, MergeMatchedAction,
    MergeNotMatchedAction, MergeSource, SelectExpr, SortOrder, SqlDmlOutcome, UnaryOp,
    WriteIntoExpr,
};
use crate::expr::optimizer::{
    compare_literals, contains_aggregate_function, is_aggregate_function_name,
    parse_literal_timestamp_ns, parse_str_timestamp_ns, resolve_domain_enum_code, simplify_expr,
};
use crate::iceberg::{
    epoch_hour_from_nanos, hour_bucket_from_nanos, monotonic_now_ns, normalize_to_nanos,
};
use crate::memory::{ContextCategory, MemoryRecordKind, RecordBatchStream, VariantValue};

// =============================================================================
// 1. Centralized Streaming Arrow Schema & Field Metadata Statistics Collector
// =============================================================================

#[derive(Debug, Clone, Default)]
struct ColumnRunningStats {
    null_count: u64,
    non_null_count: u64,
    min_val: Option<LiteralValue>,
    max_val: Option<LiteralValue>,
}

/// Accumulates running column min/max/null statistics and batch/row counts across a
/// `RecordBatchStream` and embeds them directly into Arrow `Schema` & `Field` metadata!
#[derive(Debug, Clone)]
pub struct StreamStatsCollector {
    expr_meta: HashMap<String, String>,
    extra_schema_meta: HashMap<String, String>,
    field_sources: Vec<Option<String>>,
    col_stats: Vec<ColumnRunningStats>,
    pub total_rows: u64,
    pub total_batches: u64,
}

impl StreamStatsCollector {
    pub fn new(
        expr: &Expression,
        num_cols: usize,
        field_sources: Vec<Option<String>>,
        extra_schema_meta: HashMap<String, String>,
    ) -> Self {
        Self {
            expr_meta: expr.to_arrow_metadata(),
            extra_schema_meta,
            field_sources,
            col_stats: vec![ColumnRunningStats::default(); num_cols],
            total_rows: 0,
            total_batches: 0,
        }
    }

    /// Updates running column and schema statistics from `batch` and returns an annotated `RecordBatch`
    /// with updated Arrow `Field` & `Schema` metadata (zero buffer copy of Arrow column arrays!).
    pub fn observe_and_annotate(&mut self, batch: RecordBatch) -> Result<RecordBatch> {
        let nrows = batch.num_rows();
        self.total_rows += nrows as u64;
        self.total_batches += 1;

        if self.col_stats.len() < batch.num_columns() {
            self.col_stats
                .resize(batch.num_columns(), ColumnRunningStats::default());
        }

        let old_schema = batch.schema();
        let mut new_fields = Vec::with_capacity(batch.num_columns());

        for (col_idx, col) in batch.columns().iter().enumerate() {
            let st = &mut self.col_stats[col_idx];
            let nulls = col.null_count() as u64;
            let non_nulls = (nrows as u64).saturating_sub(nulls);
            st.null_count += nulls;
            st.non_null_count += non_nulls;

            if non_nulls > 0 {
                if let Some((bmin, bmax)) = array_min_max_literal(col.as_ref()) {
                    st.min_val = Some(match st.min_val.take() {
                        Some(cur) => {
                            if compare_literals(&bmin, &cur)
                                .map(|o| o.is_lt())
                                .unwrap_or(false)
                            {
                                bmin
                            } else {
                                cur
                            }
                        }
                        None => bmin,
                    });
                    st.max_val = Some(match st.max_val.take() {
                        Some(cur) => {
                            if compare_literals(&bmax, &cur)
                                .map(|o| o.is_gt())
                                .unwrap_or(false)
                            {
                                bmax
                            } else {
                                cur
                            }
                        }
                        None => bmax,
                    });
                }
            }

            let mut f = old_schema.field(col_idx).clone();
            let mut fmeta = f.metadata().clone();
            fmeta.insert(
                ARROW_FIELD_NULL_COUNT_META_KEY.to_string(),
                st.null_count.to_string(),
            );
            fmeta.insert(
                ARROW_FIELD_NON_NULL_COUNT_META_KEY.to_string(),
                st.non_null_count.to_string(),
            );
            if let Some(ref mn) = st.min_val {
                fmeta.insert(
                    ARROW_FIELD_MIN_META_KEY.to_string(),
                    mn.to_json_value().to_string(),
                );
            }
            if let Some(ref mx) = st.max_val {
                fmeta.insert(
                    ARROW_FIELD_MAX_META_KEY.to_string(),
                    mx.to_json_value().to_string(),
                );
            }
            if let Some(Some(src)) = self.field_sources.get(col_idx) {
                fmeta.insert(ARROW_FIELD_SOURCE_EXPR_META_KEY.to_string(), src.clone());
            }
            f.set_metadata(fmeta);
            new_fields.push(Arc::new(f));
        }

        let mut smeta = old_schema.metadata().clone();
        smeta.extend(self.expr_meta.clone());
        smeta.extend(self.extra_schema_meta.clone());
        smeta.insert(
            ARROW_STATS_ROW_COUNT_META_KEY.to_string(),
            self.total_rows.to_string(),
        );
        smeta.insert(
            ARROW_STATS_BATCH_COUNT_META_KEY.to_string(),
            self.total_batches.to_string(),
        );

        let annotated_schema = Arc::new(Schema::new_with_metadata(new_fields, smeta));
        let mut opts = RecordBatchOptions::new();
        opts = opts.with_row_count(Some(nrows));
        RecordBatch::try_new_with_options(annotated_schema, batch.columns().to_vec(), &opts)
            .map_err(|e| Error::Cache(format!("Arrow stats metadata batch rebuild failed: {e}")))
    }
}

/// Wraps any `RecordBatchStream` with live Arrow `Schema` & `Field` statistics collection!
pub fn wrap_stream_with_stats(
    input: RecordBatchStream,
    expr: Expression,
    num_cols: usize,
    field_sources: Vec<Option<String>>,
    extra_schema_meta: HashMap<String, String>,
) -> RecordBatchStream {
    let collector = StreamStatsCollector::new(&expr, num_cols, field_sources, extra_schema_meta);
    Box::pin(stream::unfold(
        (input, collector),
        |(mut stream, mut stats)| async move {
            let item = stream.next().await?;
            let mapped = item.and_then(|batch| stats.observe_and_annotate(batch));
            Some((mapped, (stream, stats)))
        },
    ))
}

fn array_min_max_literal(col: &dyn Array) -> Option<(LiteralValue, LiteralValue)> {
    let len = col.len();
    let nulls = col.null_count();
    if len == 0 || nulls == len {
        return None;
    }

    macro_rules! min_max_int_slice {
        ($arr_ty:ty, $cast_ty:ty, $variant:ident) => {{
            let a = col.as_any().downcast_ref::<$arr_ty>()?;
            let vals = a.values();
            let (mut mn, mut mx) = (<$cast_ty>::MAX, <$cast_ty>::MIN);
            if nulls == 0 {
                for &v in vals.iter() {
                    let cv = v as $cast_ty;
                    if cv < mn {
                        mn = cv;
                    }
                    if cv > mx {
                        mx = cv;
                    }
                }
            } else {
                for (i, &v) in vals.iter().enumerate() {
                    if !a.is_null(i) {
                        let cv = v as $cast_ty;
                        if cv < mn {
                            mn = cv;
                        }
                        if cv > mx {
                            mx = cv;
                        }
                    }
                }
            }
            Some((LiteralValue::$variant(mn), LiteralValue::$variant(mx)))
        }};
    }

    match col.data_type() {
        DataType::Boolean => {
            let a = col.as_any().downcast_ref::<BooleanArray>()?;
            let (mut mn, mut mx) = (true, false);
            for i in 0..len {
                if nulls == 0 || !a.is_null(i) {
                    let v = a.value(i);
                    mn &= v;
                    mx |= v;
                }
            }
            Some((LiteralValue::Bool(mn), LiteralValue::Bool(mx)))
        }
        DataType::Int8 => min_max_int_slice!(Int8Array, i64, Int64),
        DataType::Int16 => min_max_int_slice!(Int16Array, i64, Int64),
        DataType::Int32 => min_max_int_slice!(Int32Array, i64, Int64),
        DataType::Int64 => min_max_int_slice!(Int64Array, i64, Int64),
        DataType::UInt8 => min_max_int_slice!(UInt8Array, u64, UInt64),
        DataType::UInt16 => min_max_int_slice!(UInt16Array, u64, UInt64),
        DataType::UInt32 => min_max_int_slice!(UInt32Array, u64, UInt64),
        DataType::UInt64 => min_max_int_slice!(UInt64Array, u64, UInt64),
        DataType::Float32 => {
            let a = col.as_any().downcast_ref::<Float32Array>()?;
            let vals = a.values();
            let (mut mn, mut mx, mut any) = (f64::INFINITY, f64::NEG_INFINITY, false);
            if nulls == 0 {
                for &raw in vals.iter() {
                    let v = raw as f64;
                    if v.is_finite() {
                        mn = mn.min(v);
                        mx = mx.max(v);
                        any = true;
                    }
                }
            } else {
                for (i, &raw) in vals.iter().enumerate() {
                    if !a.is_null(i) {
                        let v = raw as f64;
                        if v.is_finite() {
                            mn = mn.min(v);
                            mx = mx.max(v);
                            any = true;
                        }
                    }
                }
            }
            any.then_some((LiteralValue::Float64(mn), LiteralValue::Float64(mx)))
        }
        DataType::Float64 => {
            let a = col.as_any().downcast_ref::<Float64Array>()?;
            let vals = a.values();
            let (mut mn, mut mx, mut any) = (f64::INFINITY, f64::NEG_INFINITY, false);
            if nulls == 0 {
                for &v in vals.iter() {
                    if v.is_finite() {
                        mn = mn.min(v);
                        mx = mx.max(v);
                        any = true;
                    }
                }
            } else {
                for (i, &v) in vals.iter().enumerate() {
                    if !a.is_null(i) && v.is_finite() {
                        mn = mn.min(v);
                        mx = mx.max(v);
                        any = true;
                    }
                }
            }
            any.then_some((LiteralValue::Float64(mn), LiteralValue::Float64(mx)))
        }
        DataType::Timestamp(TimeUnit::Nanosecond, _) => {
            min_max_int_slice!(TimestampNanosecondArray, i64, TimestampNs)
        }
        DataType::Timestamp(TimeUnit::Microsecond, _) => {
            let a = col.as_any().downcast_ref::<TimestampMicrosecondArray>()?;
            let vals = a.values();
            let (mut mn, mut mx) = (i64::MAX, i64::MIN);
            for (i, &v) in vals.iter().enumerate() {
                if nulls == 0 || !a.is_null(i) {
                    let ns = v.saturating_mul(1_000);
                    mn = mn.min(ns);
                    mx = mx.max(ns);
                }
            }
            Some((LiteralValue::TimestampNs(mn), LiteralValue::TimestampNs(mx)))
        }
        DataType::Timestamp(TimeUnit::Millisecond, _) => {
            let a = col.as_any().downcast_ref::<TimestampMillisecondArray>()?;
            let vals = a.values();
            let (mut mn, mut mx) = (i64::MAX, i64::MIN);
            for (i, &v) in vals.iter().enumerate() {
                if nulls == 0 || !a.is_null(i) {
                    let ns = v.saturating_mul(1_000_000);
                    mn = mn.min(ns);
                    mx = mx.max(ns);
                }
            }
            Some((LiteralValue::TimestampNs(mn), LiteralValue::TimestampNs(mx)))
        }
        DataType::Timestamp(TimeUnit::Second, _) => {
            let a = col.as_any().downcast_ref::<TimestampSecondArray>()?;
            let vals = a.values();
            let (mut mn, mut mx) = (i64::MAX, i64::MIN);
            for (i, &v) in vals.iter().enumerate() {
                if nulls == 0 || !a.is_null(i) {
                    let ns = v.saturating_mul(1_000_000_000);
                    mn = mn.min(ns);
                    mx = mx.max(ns);
                }
            }
            Some((LiteralValue::TimestampNs(mn), LiteralValue::TimestampNs(mx)))
        }
        DataType::Utf8 => {
            let a = col.as_any().downcast_ref::<StringArray>()?;
            let mut mn: Option<&str> = None;
            let mut mx: Option<&str> = None;
            for i in 0..len {
                if !a.is_null(i) {
                    let v = a.value(i);
                    mn = Some(mn.map_or(v, |c| if v < c { v } else { c }));
                    mx = Some(mx.map_or(v, |c| if v > c { v } else { c }));
                }
            }
            Some((
                LiteralValue::Utf8(truncate_stat_str(mn?)),
                LiteralValue::Utf8(truncate_stat_str(mx?)),
            ))
        }
        DataType::LargeUtf8 => {
            let a = col.as_any().downcast_ref::<LargeStringArray>()?;
            let mut mn: Option<&str> = None;
            let mut mx: Option<&str> = None;
            for i in 0..len {
                if !a.is_null(i) {
                    let v = a.value(i);
                    mn = Some(mn.map_or(v, |c| if v < c { v } else { c }));
                    mx = Some(mx.map_or(v, |c| if v > c { v } else { c }));
                }
            }
            Some((
                LiteralValue::Utf8(truncate_stat_str(mn?)),
                LiteralValue::Utf8(truncate_stat_str(mx?)),
            ))
        }
        _ => None,
    }
}

fn truncate_stat_str(s: &str) -> String {
    if s.chars().count() <= 64 {
        s.to_string()
    } else {
        s.chars().take(64).collect()
    }
}

// =============================================================================
// 2. Vectorized Scalar & Boolean `RecordBatch` Evaluator
// =============================================================================

/// Evaluates any scalar or predicate `Expression` against `batch`, returning a column `ArrayRef`
/// with `len() == batch.num_rows()`.
pub fn evaluate_scalar(expr: &Expression, batch: &RecordBatch) -> Result<ArrayRef> {
    let nrows = batch.num_rows();
    match expr {
        Expression::Alias { expr: inner, .. } => evaluate_scalar(inner, batch),

        Expression::Column { name } => resolve_column_or_variant_path(name, batch),

        Expression::Literal { value } => literal_to_array(value, nrows),

        Expression::Unary { op, expr: inner } => {
            let arr = evaluate_scalar(inner, batch)?;
            match op {
                UnaryOp::IsNull => {
                    let vals: Vec<bool> = (0..nrows).map(|i| arr.is_null(i)).collect();
                    Ok(Arc::new(BooleanArray::from(vals)))
                }
                UnaryOp::IsNotNull => {
                    let vals: Vec<bool> = (0..nrows).map(|i| !arr.is_null(i)).collect();
                    Ok(Arc::new(BooleanArray::from(vals)))
                }
                UnaryOp::IsTrue => {
                    let b = coerce_to_boolean_array(arr.as_ref())?;
                    let vals: Vec<bool> = (0..nrows)
                        .map(|i| !b.is_null(i) && b.value(i))
                        .collect();
                    Ok(Arc::new(BooleanArray::from(vals)))
                }
                UnaryOp::IsFalse => {
                    let b = coerce_to_boolean_array(arr.as_ref())?;
                    let vals: Vec<bool> = (0..nrows)
                        .map(|i| !b.is_null(i) && !b.value(i))
                        .collect();
                    Ok(Arc::new(BooleanArray::from(vals)))
                }
                UnaryOp::Not => {
                    let b = coerce_to_boolean_array(arr.as_ref())?;
                    let vals: Vec<Option<bool>> = (0..nrows)
                        .map(|i| if b.is_null(i) { None } else { Some(!b.value(i)) })
                        .collect();
                    Ok(Arc::new(BooleanArray::from(vals)))
                }
                UnaryOp::Neg => {
                    if matches!(arr.data_type(), DataType::Float32 | DataType::Float64) {
                        let vals: Vec<Option<f64>> = (0..nrows)
                            .map(|i| extract_f64_at(arr.as_ref(), i).map(|v| -v))
                            .collect();
                        Ok(Arc::new(Float64Array::from(vals)))
                    } else {
                        let vals: Vec<Option<i64>> = (0..nrows)
                            .map(|i| extract_i64_at(arr.as_ref(), i).map(|v| v.wrapping_neg()))
                            .collect();
                        Ok(Arc::new(Int64Array::from(vals)))
                    }
                }
            }
        }

        Expression::Binary { left, op, right } => evaluate_binary(left, *op, right, batch),

        Expression::Between {
            expr: target,
            low,
            high,
            negated,
        } => {
            let ge = evaluate_binary(target, BinaryOp::GtEq, low, batch)?;
            let le = evaluate_binary(target, BinaryOp::LtEq, high, batch)?;
            let ge_b = coerce_to_boolean_array(ge.as_ref())?;
            let le_b = coerce_to_boolean_array(le.as_ref())?;
            let combined = three_valued_and(&ge_b, &le_b);
            if *negated {
                let inv: Vec<Option<bool>> = (0..nrows)
                    .map(|i| {
                        if combined.is_null(i) {
                            None
                        } else {
                            Some(!combined.value(i))
                        }
                    })
                    .collect();
                Ok(Arc::new(BooleanArray::from(inv)))
            } else {
                Ok(Arc::new(combined))
            }
        }

        Expression::InList {
            expr: target,
            list,
            negated,
        } => {
            if list.is_empty() {
                return literal_to_array(&LiteralValue::Bool(*negated), nrows);
            }
            let mut acc: Option<BooleanArray> = None;
            for item in list {
                let eq = evaluate_binary(target, BinaryOp::Eq, item, batch)?;
                let eq_b = coerce_to_boolean_array(eq.as_ref())?;
                acc = Some(match acc {
                    None => eq_b,
                    Some(prev) => three_valued_or(&prev, &eq_b),
                });
            }
            let res = acc.unwrap_or_else(|| BooleanArray::from(vec![false; nrows]));
            if *negated {
                let inv: Vec<Option<bool>> = (0..nrows)
                    .map(|i| if res.is_null(i) { None } else { Some(!res.value(i)) })
                    .collect();
                Ok(Arc::new(BooleanArray::from(inv)))
            } else {
                Ok(Arc::new(res))
            }
        }

        Expression::Like {
            expr: target,
            pattern,
            case_insensitive,
            negated,
        } => {
            let arr = evaluate_scalar(target, batch)?;
            let strings = coerce_to_string_array(arr.as_ref())?;
            let pat = if *case_insensitive {
                pattern.to_lowercase()
            } else {
                pattern.clone()
            };
            let pat_chars: Vec<char> = pat.chars().collect();
            let out: Vec<Option<bool>> = (0..nrows)
                .map(|i| {
                    if strings.is_null(i) {
                        None
                    } else {
                        let raw = strings.value(i);
                        let matched = if *case_insensitive {
                            let lower: Vec<char> = raw.to_lowercase().chars().collect();
                            sql_like_match(&lower, &pat_chars)
                        } else {
                            let chars: Vec<char> = raw.chars().collect();
                            sql_like_match(&chars, &pat_chars)
                        };
                        Some(if *negated { !matched } else { matched })
                    }
                })
                .collect();
            Ok(Arc::new(BooleanArray::from(out)))
        }

        Expression::Cast {
            expr: target,
            target_type,
        } => {
            let arr = evaluate_scalar(target, batch)?;
            let dt = parse_sql_target_datatype(target_type)?;
            cast_array_flexible(&arr, &dt)
        }

        Expression::Case {
            operand,
            when_then,
            else_expr,
        } => evaluate_case(operand.as_deref(), when_then, else_expr.as_deref(), batch),

        Expression::Function { name, args, .. } => evaluate_scalar_function(name, args, batch),

        Expression::Filter(f) => evaluate_scalar(&f.predicate, batch),

        other => Err(Error::Config(format!(
            "cannot evaluate relational expression '{}' as scalar column; use execute_stream() or query_stream()",
            other.expr_kind()
        ))),
    }
}

/// Evaluates `expr` as a SQL `WHERE` / `HAVING` predicate mask (`NULL` -> `false`).
pub fn evaluate_boolean_mask(expr: &Expression, batch: &RecordBatch) -> Result<BooleanArray> {
    let arr = evaluate_scalar(expr, batch)?;
    let raw = coerce_to_boolean_array(arr.as_ref())?;
    if raw.null_count() == 0 {
        return Ok(raw);
    }
    let clean: Vec<bool> = (0..raw.len())
        .map(|i| !raw.is_null(i) && raw.value(i))
        .collect();
    Ok(BooleanArray::from(clean))
}

/// Vectorized Arrow `RecordBatch` filter keeping rows where `expr` evaluates to `true`.
pub fn filter_record_batch(expr: &Expression, batch: &RecordBatch) -> Result<RecordBatch> {
    if batch.num_rows() == 0 {
        return Ok(batch.clone());
    }
    let mask = evaluate_boolean_mask(expr, batch)?;
    arrow_filter_batch(batch, &mask)
        .map_err(|e| Error::Cache(format!("Arrow filter_record_batch error: {e}")))
}

const JOIN_UNQUALIFIED_META_KEY: &str = "yggdryl.join.unqualified";

fn resolve_column_or_variant_path(name: &str, batch: &RecordBatch) -> Result<ArrayRef> {
    let schema = batch.schema();
    if let Some(idx) = crate::table::schema_ops::resolve_column_index(schema.as_ref(), name) {
        return Ok(Arc::clone(batch.column(idx)));
    }

    // Transparent legacy `*_us` <-> 64-bit `*_ns` timestamp suffix resolution + unit conversion!
    if let Some((idx, field)) = schema
        .fields()
        .iter()
        .enumerate()
        .find(|(_, f)| crate::expr::column_names_match_or_ts_alias(name, f.name()))
    {
        let col = batch.column(idx);
        let lower = name.to_ascii_lowercase();
        if lower.ends_with("_ns") {
            if let DataType::Timestamp(unit, tz) = field.data_type() {
                if *unit != TimeUnit::Nanosecond {
                    return cast_array_flexible(
                        col,
                        &DataType::Timestamp(TimeUnit::Nanosecond, tz.clone()),
                    );
                }
            }
        } else if lower.ends_with("_us") {
            if let DataType::Timestamp(unit, tz) = field.data_type() {
                if *unit != TimeUnit::Microsecond {
                    return cast_array_flexible(
                        col,
                        &DataType::Timestamp(TimeUnit::Microsecond, tz.clone()),
                    );
                }
            }
        }
        return Ok(Arc::clone(col));
    }

    // Nested `StructArray` OR semi-structured `VariantValue` / JSON dot-path (`profile.firstName`, `meta.metrics.tps`),
    // OR SQL table-alias qualified column (`u.id` -> `id`) when `u` is not a column on `batch`!
    if let Some((base, sub_path)) = name.split_once('.') {
        if let Some(idx) = crate::table::schema_ops::resolve_column_index(schema.as_ref(), base) {
            let root_col = batch.column(idx);
            if let Some(sa) = root_col.as_any().downcast_ref::<arrow_array::StructArray>() {
                return resolve_struct_subpath_array(sa, sub_path);
            }
            return extract_variant_subpath_array(root_col.as_ref(), sub_path);
        }
        if !sub_path.is_empty() {
            return resolve_column_or_variant_path(sub_path, batch);
        }
    } else {
        // Unqualified column lookup on a joined batch (`yggdryl.join.unqualified` field metadata)!
        if let Some((idx, _)) = schema.fields().iter().enumerate().find(|(_, f)| {
            f.metadata()
                .get(JOIN_UNQUALIFIED_META_KEY)
                .is_some_and(|u| u == name || u.eq_ignore_ascii_case(name))
        }) {
            return Ok(Arc::clone(batch.column(idx)));
        }
    }

    Err(Error::Config(format!(
        "column '{name}' not found in Arrow schema [{}]",
        schema
            .fields()
            .iter()
            .map(|f| f.name().as_str())
            .collect::<Vec<_>>()
            .join(", ")
    )))
}

fn resolve_struct_subpath_array(sa: &arrow_array::StructArray, sub_path: &str) -> Result<ArrayRef> {
    let mut cur_col: ArrayRef = Arc::new(sa.clone());
    let mut remaining = sub_path;
    while !remaining.is_empty() {
        let (seg, rest) = match remaining.split_once('.') {
            Some((head, tail)) => (head, tail),
            None => (remaining, ""),
        };
        if let Some(struct_arr) = cur_col.as_any().downcast_ref::<arrow_array::StructArray>() {
            let DataType::Struct(fields) = struct_arr.data_type() else {
                unreachable!()
            };
            let child_idx = crate::table::schema_ops::resolve_struct_field_index(fields, seg)
                .ok_or_else(|| {
                    Error::Config(format!(
                        "nested struct field '{seg}' not found in struct fields"
                    ))
                })?;
            let child = Arc::clone(struct_arr.column(child_idx));
            // Propagate parent struct null bitmap onto child array if parent has nulls!
            if let Some(parent_nulls) = struct_arr.nulls() {
                if parent_nulls.null_count() > 0 {
                    let mask_vals: Vec<bool> = (0..struct_arr.len())
                        .map(|i| parent_nulls.is_valid(i))
                        .collect();
                    let mask = BooleanArray::from(mask_vals);
                    let null_fill = arrow_array::new_null_array(child.data_type(), child.len());
                    cur_col = arrow_select::zip::zip(&mask, &child, &null_fill)
                        .map_err(|e| Error::Cache(format!("struct null propagation failed: {e}")))?;
                } else {
                    cur_col = child;
                }
            } else {
                cur_col = child;
            }
            remaining = rest;
        } else {
            return extract_variant_subpath_array(cur_col.as_ref(), remaining);
        }
    }
    Ok(cur_col)
}

fn extract_variant_subpath_array(col: &dyn Array, sub_path: &str) -> Result<ArrayRef> {
    let nrows = col.len();
    let mut extracted: Vec<Option<VariantValue>> = Vec::with_capacity(nrows);
    let mut all_bool = true;
    let mut all_i64 = true;
    let mut all_num = true;
    let mut any_non_null = false;

    for i in 0..nrows {
        if col.is_null(i) {
            extracted.push(None);
            continue;
        }
        let root = if let Some(b) = col.as_any().downcast_ref::<BinaryArray>() {
            VariantValue::decode_binary(b.value(i))
        } else if let Some(lb) = col.as_any().downcast_ref::<LargeBinaryArray>() {
            VariantValue::decode_binary(lb.value(i))
        } else if let Some(s) = col.as_any().downcast_ref::<StringArray>() {
            VariantValue::decode_binary(s.value(i).as_bytes())
        } else {
            VariantValue::Null
        };

        match root.get_path(sub_path) {
            None | Some(VariantValue::Null) => extracted.push(None),
            Some(v) => {
                any_non_null = true;
                match v {
                    VariantValue::Bool(_) => {
                        all_i64 = false;
                        all_num = false;
                    }
                    VariantValue::Int64(_) | VariantValue::TimestampMicros(_) => {
                        all_bool = false;
                    }
                    VariantValue::Float64(_) => {
                        all_bool = false;
                        all_i64 = false;
                    }
                    _ => {
                        all_bool = false;
                        all_i64 = false;
                        all_num = false;
                    }
                }
                extracted.push(Some(v.clone()));
            }
        }
    }

    if any_non_null && all_bool {
        let vals: Vec<Option<bool>> = extracted
            .into_iter()
            .map(|o| o.and_then(|v| v.as_bool()))
            .collect();
        return Ok(Arc::new(BooleanArray::from(vals)));
    }
    if any_non_null && all_i64 {
        let vals: Vec<Option<i64>> = extracted
            .into_iter()
            .map(|o| o.and_then(|v| v.as_i64()))
            .collect();
        return Ok(Arc::new(Int64Array::from(vals)));
    }
    if any_non_null && all_num {
        let vals: Vec<Option<f64>> = extracted
            .into_iter()
            .map(|o| o.and_then(|v| v.as_f64()))
            .collect();
        return Ok(Arc::new(Float64Array::from(vals)));
    }

    let vals: Vec<Option<String>> = extracted
        .into_iter()
        .map(|o| {
            o.map(|v| match v {
                VariantValue::String(s) => s,
                other => other.to_json().to_string(),
            })
        })
        .collect();
    Ok(Arc::new(StringArray::from(vals)))
}

fn literal_to_array(lit: &LiteralValue, len: usize) -> Result<ArrayRef> {
    match lit {
        LiteralValue::Null => Ok(Arc::new(NullArray::new(len))),
        LiteralValue::Bool(b) => Ok(Arc::new(BooleanArray::from(vec![*b; len]))),
        LiteralValue::Int64(v) => Ok(Arc::new(Int64Array::from(vec![*v; len]))),
        LiteralValue::UInt64(v) => Ok(Arc::new(UInt64Array::from(vec![*v; len]))),
        LiteralValue::Float64(v) => Ok(Arc::new(Float64Array::from(vec![*v; len]))),
        LiteralValue::Utf8(s) => Ok(Arc::new(StringArray::from(vec![s.as_str(); len]))),
        LiteralValue::TimestampNs(ns) => Ok(Arc::new(
            TimestampNanosecondArray::from(vec![*ns; len]).with_timezone("UTC"),
        )),
    }
}

fn evaluate_binary(
    left: &Expression,
    op: BinaryOp,
    right: &Expression,
    batch: &RecordBatch,
) -> Result<ArrayRef> {
    let nrows = batch.num_rows();

    // SQL 3-valued boolean short-circuiting for AND / OR
    if op == BinaryOp::And {
        let la = evaluate_scalar(left, batch)?;
        let lb = coerce_to_boolean_array(la.as_ref())?;
        let ra = evaluate_scalar(right, batch)?;
        let rb = coerce_to_boolean_array(ra.as_ref())?;
        return Ok(Arc::new(three_valued_and(&lb, &rb)));
    }
    if op == BinaryOp::Or {
        let la = evaluate_scalar(left, batch)?;
        let lb = coerce_to_boolean_array(la.as_ref())?;
        let ra = evaluate_scalar(right, batch)?;
        let rb = coerce_to_boolean_array(ra.as_ref())?;
        return Ok(Arc::new(three_valued_or(&lb, &rb)));
    }

    // Domain enum string -> integer code translation (`category = 'coding'`, `record_kind = 'user_turn'`)
    let schema = batch.schema();
    let (eff_left, eff_right) = adapt_domain_enum_and_timestamp_operands(left, right, &schema);

    let la = evaluate_scalar(&eff_left, batch)?;
    let ra = evaluate_scalar(&eff_right, batch)?;

    match op {
        BinaryOp::Concat => {
            let ls = coerce_to_string_array(la.as_ref())?;
            let rs = coerce_to_string_array(ra.as_ref())?;
            let vals: Vec<Option<String>> = (0..nrows)
                .map(|i| {
                    if ls.is_null(i) || rs.is_null(i) {
                        None
                    } else {
                        Some(format!("{}{}", ls.value(i), rs.value(i)))
                    }
                })
                .collect();
            Ok(Arc::new(StringArray::from(vals)))
        }
        BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod => {
            let use_float = is_float_like(la.data_type())
                || is_float_like(ra.data_type())
                || op == BinaryOp::Div;
            if use_float {
                let vals: Vec<Option<f64>> = (0..nrows)
                    .map(|i| {
                        let lv = extract_f64_at(la.as_ref(), i)?;
                        let rv = extract_f64_at(ra.as_ref(), i)?;
                        match op {
                            BinaryOp::Add => Some(lv + rv),
                            BinaryOp::Sub => Some(lv - rv),
                            BinaryOp::Mul => Some(lv * rv),
                            BinaryOp::Div => (rv != 0.0).then_some(lv / rv),
                            BinaryOp::Mod => (rv != 0.0).then_some(lv % rv),
                            _ => unreachable!(),
                        }
                    })
                    .collect();
                Ok(Arc::new(Float64Array::from(vals)))
            } else {
                let vals: Vec<Option<i64>> = (0..nrows)
                    .map(|i| {
                        let lv = extract_i64_at(la.as_ref(), i)?;
                        let rv = extract_i64_at(ra.as_ref(), i)?;
                        match op {
                            BinaryOp::Add => lv.checked_add(rv),
                            BinaryOp::Sub => lv.checked_sub(rv),
                            BinaryOp::Mul => lv.checked_mul(rv),
                            BinaryOp::Mod => (rv != 0).then(|| lv % rv),
                            _ => unreachable!(),
                        }
                    })
                    .collect();
                Ok(Arc::new(Int64Array::from(vals)))
            }
        }
        BinaryOp::Eq
        | BinaryOp::NotEq
        | BinaryOp::Lt
        | BinaryOp::LtEq
        | BinaryOp::Gt
        | BinaryOp::GtEq => compare_arrays(la.as_ref(), op, ra.as_ref()),
        BinaryOp::And | BinaryOp::Or => unreachable!(),
    }
}

fn adapt_domain_enum_and_timestamp_operands(
    left: &Expression,
    right: &Expression,
    schema: &Schema,
) -> (Expression, Expression) {
    if let (Expression::Column { name }, Expression::Literal { value }) = (left, right) {
        if let Some(code) = resolve_domain_enum_code(name, value, Some(schema)) {
            return (left.clone(), Expression::lit_i64(code as i64));
        }
        if is_column_timestamp(name, schema) {
            if let Some(ns) = parse_literal_timestamp_ns(value) {
                return (left.clone(), Expression::lit_ts_ns(ns));
            }
        }
    }
    if let (Expression::Literal { value }, Expression::Column { name }) = (left, right) {
        if let Some(code) = resolve_domain_enum_code(name, value, Some(schema)) {
            return (Expression::lit_i64(code as i64), right.clone());
        }
        if is_column_timestamp(name, schema) {
            if let Some(ns) = parse_literal_timestamp_ns(value) {
                return (Expression::lit_ts_ns(ns), right.clone());
            }
        }
    }
    (left.clone(), right.clone())
}

fn is_column_timestamp(col_name: &str, schema: &Schema) -> bool {
    schema
        .fields()
        .iter()
        .find(|f| f.name().eq_ignore_ascii_case(col_name))
        .map(|f| matches!(f.data_type(), DataType::Timestamp(_, _)))
        .unwrap_or(false)
}

fn three_valued_and(a: &BooleanArray, b: &BooleanArray) -> BooleanArray {
    let n = a.len().min(b.len());
    let vals: Vec<Option<bool>> = (0..n)
        .map(|i| {
            let av = (!a.is_null(i)).then(|| a.value(i));
            let bv = (!b.is_null(i)).then(|| b.value(i));
            match (av, bv) {
                (Some(false), _) | (_, Some(false)) => Some(false),
                (Some(true), Some(true)) => Some(true),
                _ => None,
            }
        })
        .collect();
    BooleanArray::from(vals)
}

fn three_valued_or(a: &BooleanArray, b: &BooleanArray) -> BooleanArray {
    let n = a.len().min(b.len());
    let vals: Vec<Option<bool>> = (0..n)
        .map(|i| {
            let av = (!a.is_null(i)).then(|| a.value(i));
            let bv = (!b.is_null(i)).then(|| b.value(i));
            match (av, bv) {
                (Some(true), _) | (_, Some(true)) => Some(true),
                (Some(false), Some(false)) => Some(false),
                _ => None,
            }
        })
        .collect();
    BooleanArray::from(vals)
}

fn compare_arrays(left: &dyn Array, op: BinaryOp, right: &dyn Array) -> Result<ArrayRef> {
    let n = left.len().min(right.len());
    if matches!(left.data_type(), DataType::Null) || matches!(right.data_type(), DataType::Null) {
        return Ok(Arc::new(BooleanArray::from(vec![None::<bool>; n])));
    }

    // 1. Timestamp comparison (64-bit nanoseconds)
    if matches!(left.data_type(), DataType::Timestamp(_, _))
        || matches!(right.data_type(), DataType::Timestamp(_, _))
    {
        let vals: Vec<Option<bool>> = (0..n)
            .map(|i| {
                let lv = extract_timestamp_ns_at(left, i)?;
                let rv = extract_timestamp_ns_at(right, i)?;
                Some(eval_ord(lv.cmp(&rv), op))
            })
            .collect();
        return Ok(Arc::new(BooleanArray::from(vals)));
    }

    // 2. Boolean comparison
    if matches!(left.data_type(), DataType::Boolean)
        && matches!(right.data_type(), DataType::Boolean)
    {
        let lb = left.as_any().downcast_ref::<BooleanArray>().unwrap();
        let rb = right.as_any().downcast_ref::<BooleanArray>().unwrap();
        let vals: Vec<Option<bool>> = (0..n)
            .map(|i| {
                if lb.is_null(i) || rb.is_null(i) {
                    None
                } else {
                    Some(eval_ord(lb.value(i).cmp(&rb.value(i)), op))
                }
            })
            .collect();
        return Ok(Arc::new(BooleanArray::from(vals)));
    }

    // 3. Pure integer comparison (`Int*` / `UInt*`)
    if is_integer_like(left.data_type()) && is_integer_like(right.data_type()) {
        let vals: Vec<Option<bool>> = (0..n)
            .map(|i| {
                let lv = extract_i128_at(left, i)?;
                let rv = extract_i128_at(right, i)?;
                Some(eval_ord(lv.cmp(&rv), op))
            })
            .collect();
        return Ok(Arc::new(BooleanArray::from(vals)));
    }

    // 4. Numeric (`Float*` mixed with `Int*`/`Float*`)
    if is_numeric_like(left.data_type()) && is_numeric_like(right.data_type()) {
        let vals: Vec<Option<bool>> = (0..n)
            .map(|i| {
                let lv = extract_f64_at(left, i)?;
                let rv = extract_f64_at(right, i)?;
                lv.partial_cmp(&rv).map(|ord| eval_ord(ord, op))
            })
            .collect();
        return Ok(Arc::new(BooleanArray::from(vals)));
    }

    // 5. Fallback / UTF-8 String comparison
    let ls = coerce_to_string_array(left)?;
    let rs = coerce_to_string_array(right)?;
    let vals: Vec<Option<bool>> = (0..n)
        .map(|i| {
            if ls.is_null(i) || rs.is_null(i) {
                None
            } else {
                Some(eval_ord(ls.value(i).cmp(rs.value(i)), op))
            }
        })
        .collect();
    Ok(Arc::new(BooleanArray::from(vals)))
}

#[inline]
fn eval_ord(ord: Ordering, op: BinaryOp) -> bool {
    match op {
        BinaryOp::Eq => ord.is_eq(),
        BinaryOp::NotEq => ord.is_ne(),
        BinaryOp::Lt => ord.is_lt(),
        BinaryOp::LtEq => ord.is_le(),
        BinaryOp::Gt => ord.is_gt(),
        BinaryOp::GtEq => ord.is_ge(),
        _ => false,
    }
}

fn evaluate_case(
    operand: Option<&Expression>,
    when_then: &[(Expression, Expression)],
    else_expr: Option<&Expression>,
    batch: &RecordBatch,
) -> Result<ArrayRef> {
    let nrows = batch.num_rows();
    let mut masks: Vec<BooleanArray> = Vec::with_capacity(when_then.len());
    let mut results: Vec<ArrayRef> = Vec::with_capacity(when_then.len());

    for (w, t) in when_then {
        let cond_expr = match operand {
            Some(op) => Expression::Binary {
                left: Box::new(op.clone()),
                op: BinaryOp::Eq,
                right: Box::new(w.clone()),
            },
            None => w.clone(),
        };
        masks.push(evaluate_boolean_mask(&cond_expr, batch)?);
        results.push(evaluate_scalar(t, batch)?);
    }

    let else_arr = match else_expr {
        Some(el) => Some(evaluate_scalar(el, batch)?),
        None => None,
    };

    // Determine unified output type across branches
    let target_dt = results
        .iter()
        .map(|a| a.data_type())
        .chain(else_arr.iter().map(|a| a.data_type()))
        .find(|dt| !matches!(dt, DataType::Null))
        .cloned()
        .unwrap_or(DataType::Utf8);

    let casted_results: Vec<ArrayRef> = results
        .iter()
        .map(|a| cast_array_flexible(a, &target_dt))
        .collect::<Result<_>>()?;
    let casted_else = match else_arr {
        Some(ref a) => Some(cast_array_flexible(a, &target_dt)?),
        None => None,
    };

    let mut lits = Vec::with_capacity(nrows);
    for row in 0..nrows {
        let mut chosen = None;
        for (b_idx, m) in masks.iter().enumerate() {
            if !m.is_null(row) && m.value(row) {
                chosen = Some(extract_literal_at(casted_results[b_idx].as_ref(), row));
                break;
            }
        }
        let val = match chosen {
            Some(v) => v,
            None => casted_else
                .as_ref()
                .map(|a| extract_literal_at(a.as_ref(), row))
                .unwrap_or(LiteralValue::Null),
        };
        lits.push(val);
    }
    literals_to_typed_array(&lits, &target_dt)
}

fn evaluate_scalar_function(
    name: &str,
    args: &[Expression],
    batch: &RecordBatch,
) -> Result<ArrayRef> {
    let nrows = batch.num_rows();
    let upper = name.to_ascii_uppercase();
    match upper.as_str() {
        "LOWER" | "LCASE" => {
            check_arg_count(&upper, args, 1)?;
            let s = coerce_to_string_array(evaluate_scalar(&args[0], batch)?.as_ref())?;
            let out: Vec<Option<String>> = (0..nrows)
                .map(|i| (!s.is_null(i)).then(|| s.value(i).to_lowercase()))
                .collect();
            Ok(Arc::new(StringArray::from(out)))
        }
        "UPPER" | "UCASE" => {
            check_arg_count(&upper, args, 1)?;
            let s = coerce_to_string_array(evaluate_scalar(&args[0], batch)?.as_ref())?;
            let out: Vec<Option<String>> = (0..nrows)
                .map(|i| (!s.is_null(i)).then(|| s.value(i).to_uppercase()))
                .collect();
            Ok(Arc::new(StringArray::from(out)))
        }
        "TRIM" | "BTRIM" => {
            check_arg_count(&upper, args, 1)?;
            let s = coerce_to_string_array(evaluate_scalar(&args[0], batch)?.as_ref())?;
            let out: Vec<Option<String>> = (0..nrows)
                .map(|i| (!s.is_null(i)).then(|| s.value(i).trim().to_string()))
                .collect();
            Ok(Arc::new(StringArray::from(out)))
        }
        "LTRIM" => {
            check_arg_count(&upper, args, 1)?;
            let s = coerce_to_string_array(evaluate_scalar(&args[0], batch)?.as_ref())?;
            let out: Vec<Option<String>> = (0..nrows)
                .map(|i| (!s.is_null(i)).then(|| s.value(i).trim_start().to_string()))
                .collect();
            Ok(Arc::new(StringArray::from(out)))
        }
        "RTRIM" => {
            check_arg_count(&upper, args, 1)?;
            let s = coerce_to_string_array(evaluate_scalar(&args[0], batch)?.as_ref())?;
            let out: Vec<Option<String>> = (0..nrows)
                .map(|i| (!s.is_null(i)).then(|| s.value(i).trim_end().to_string()))
                .collect();
            Ok(Arc::new(StringArray::from(out)))
        }
        "LENGTH" | "CHAR_LENGTH" | "LEN" => {
            check_arg_count(&upper, args, 1)?;
            let s = coerce_to_string_array(evaluate_scalar(&args[0], batch)?.as_ref())?;
            let out: Vec<Option<i64>> = (0..nrows)
                .map(|i| (!s.is_null(i)).then(|| s.value(i).chars().count() as i64))
                .collect();
            Ok(Arc::new(Int64Array::from(out)))
        }
        "CONTAINS" => {
            check_arg_count(&upper, args, 2)?;
            let s = coerce_to_string_array(evaluate_scalar(&args[0], batch)?.as_ref())?;
            let sub = coerce_to_string_array(evaluate_scalar(&args[1], batch)?.as_ref())?;
            let out: Vec<Option<bool>> = (0..nrows)
                .map(|i| {
                    if s.is_null(i) || sub.is_null(i) {
                        None
                    } else {
                        Some(s.value(i).contains(sub.value(i)))
                    }
                })
                .collect();
            Ok(Arc::new(BooleanArray::from(out)))
        }
        "STARTS_WITH" => {
            check_arg_count(&upper, args, 2)?;
            let s = coerce_to_string_array(evaluate_scalar(&args[0], batch)?.as_ref())?;
            let pfx = coerce_to_string_array(evaluate_scalar(&args[1], batch)?.as_ref())?;
            let out: Vec<Option<bool>> = (0..nrows)
                .map(|i| {
                    if s.is_null(i) || pfx.is_null(i) {
                        None
                    } else {
                        Some(s.value(i).starts_with(pfx.value(i)))
                    }
                })
                .collect();
            Ok(Arc::new(BooleanArray::from(out)))
        }
        "ENDS_WITH" => {
            check_arg_count(&upper, args, 2)?;
            let s = coerce_to_string_array(evaluate_scalar(&args[0], batch)?.as_ref())?;
            let sfx = coerce_to_string_array(evaluate_scalar(&args[1], batch)?.as_ref())?;
            let out: Vec<Option<bool>> = (0..nrows)
                .map(|i| {
                    if s.is_null(i) || sfx.is_null(i) {
                        None
                    } else {
                        Some(s.value(i).ends_with(sfx.value(i)))
                    }
                })
                .collect();
            Ok(Arc::new(BooleanArray::from(out)))
        }
        "CONCAT" => {
            let cols: Vec<StringArray> = args
                .iter()
                .map(|a| coerce_to_string_array(evaluate_scalar(a, batch)?.as_ref()))
                .collect::<Result<_>>()?;
            let out: Vec<String> = (0..nrows)
                .map(|i| {
                    let mut buf = String::new();
                    for c in &cols {
                        if !c.is_null(i) {
                            buf.push_str(c.value(i));
                        }
                    }
                    buf
                })
                .collect();
            Ok(Arc::new(StringArray::from(out)))
        }
        "SUBSTR" | "SUBSTRING" => {
            if args.len() < 2 || args.len() > 3 {
                return Err(Error::Config("SUBSTR expects 2 or 3 arguments".to_string()));
            }
            let s = coerce_to_string_array(evaluate_scalar(&args[0], batch)?.as_ref())?;
            let start_arr = evaluate_scalar(&args[1], batch)?;
            let len_arr = if args.len() == 3 {
                Some(evaluate_scalar(&args[2], batch)?)
            } else {
                None
            };
            let out: Vec<Option<String>> = (0..nrows)
                .map(|i| {
                    if s.is_null(i) {
                        return None;
                    }
                    let start_1 = extract_i64_at(start_arr.as_ref(), i)?;
                    let skip = (start_1.max(1) - 1) as usize;
                    let chars = s.value(i).chars().skip(skip);
                    if let Some(ref la) = len_arr {
                        let take_n = extract_i64_at(la.as_ref(), i)?.max(0) as usize;
                        Some(chars.take(take_n).collect())
                    } else {
                        Some(chars.collect())
                    }
                })
                .collect();
            Ok(Arc::new(StringArray::from(out)))
        }
        "REPLACE" => {
            check_arg_count(&upper, args, 3)?;
            let s = coerce_to_string_array(evaluate_scalar(&args[0], batch)?.as_ref())?;
            let from = coerce_to_string_array(evaluate_scalar(&args[1], batch)?.as_ref())?;
            let to = coerce_to_string_array(evaluate_scalar(&args[2], batch)?.as_ref())?;
            let out: Vec<Option<String>> = (0..nrows)
                .map(|i| {
                    if s.is_null(i) || from.is_null(i) || to.is_null(i) {
                        None
                    } else {
                        Some(s.value(i).replace(from.value(i), to.value(i)))
                    }
                })
                .collect();
            Ok(Arc::new(StringArray::from(out)))
        }
        "COALESCE" | "IFNULL" | "NVL" => {
            if args.is_empty() {
                return literal_to_array(&LiteralValue::Null, nrows);
            }
            let evaled: Vec<ArrayRef> = args
                .iter()
                .map(|a| evaluate_scalar(a, batch))
                .collect::<Result<_>>()?;
            let dt = evaled
                .iter()
                .map(|a| a.data_type())
                .find(|d| !matches!(d, DataType::Null))
                .cloned()
                .unwrap_or(DataType::Utf8);
            let casted: Vec<ArrayRef> = evaled
                .iter()
                .map(|a| cast_array_flexible(a, &dt))
                .collect::<Result<_>>()?;
            let mut lits = Vec::with_capacity(nrows);
            for r in 0..nrows {
                let mut val = LiteralValue::Null;
                for c in &casted {
                    if !c.is_null(r) {
                        val = extract_literal_at(c.as_ref(), r);
                        break;
                    }
                }
                lits.push(val);
            }
            literals_to_typed_array(&lits, &dt)
        }
        "NULLIF" => {
            check_arg_count(&upper, args, 2)?;
            let a = evaluate_scalar(&args[0], batch)?;
            let eq = evaluate_binary(&args[0], BinaryOp::Eq, &args[1], batch)?;
            let eq_b = coerce_to_boolean_array(eq.as_ref())?;
            let dt = a.data_type().clone();
            let lits: Vec<LiteralValue> = (0..nrows)
                .map(|i| {
                    if a.is_null(i) || (!eq_b.is_null(i) && eq_b.value(i)) {
                        LiteralValue::Null
                    } else {
                        extract_literal_at(a.as_ref(), i)
                    }
                })
                .collect();
            literals_to_typed_array(&lits, &dt)
        }
        "ABS" => {
            check_arg_count(&upper, args, 1)?;
            let a = evaluate_scalar(&args[0], batch)?;
            if is_float_like(a.data_type()) {
                let out: Vec<Option<f64>> = (0..nrows)
                    .map(|i| extract_f64_at(a.as_ref(), i).map(f64::abs))
                    .collect();
                Ok(Arc::new(Float64Array::from(out)))
            } else {
                let out: Vec<Option<i64>> = (0..nrows)
                    .map(|i| extract_i64_at(a.as_ref(), i).map(i64::wrapping_abs))
                    .collect();
                Ok(Arc::new(Int64Array::from(out)))
            }
        }
        "ROUND" => {
            if args.is_empty() || args.len() > 2 {
                return Err(Error::Config("ROUND expects 1 or 2 arguments".to_string()));
            }
            let a = evaluate_scalar(&args[0], batch)?;
            let digits_arr = if args.len() == 2 {
                Some(evaluate_scalar(&args[1], batch)?)
            } else {
                None
            };
            let out: Vec<Option<f64>> = (0..nrows)
                .map(|i| {
                    let v = extract_f64_at(a.as_ref(), i)?;
                    let d = digits_arr
                        .as_ref()
                        .and_then(|da| extract_i64_at(da.as_ref(), i))
                        .unwrap_or(0);
                    let factor = 10_f64.powi(d.clamp(-12, 12) as i32);
                    Some((v * factor).round() / factor)
                })
                .collect();
            Ok(Arc::new(Float64Array::from(out)))
        }
        "FLOOR" => {
            check_arg_count(&upper, args, 1)?;
            let a = evaluate_scalar(&args[0], batch)?;
            let out: Vec<Option<f64>> = (0..nrows)
                .map(|i| extract_f64_at(a.as_ref(), i).map(f64::floor))
                .collect();
            Ok(Arc::new(Float64Array::from(out)))
        }
        "CEIL" | "CEILING" => {
            check_arg_count(&upper, args, 1)?;
            let a = evaluate_scalar(&args[0], batch)?;
            let out: Vec<Option<f64>> = (0..nrows)
                .map(|i| extract_f64_at(a.as_ref(), i).map(f64::ceil))
                .collect();
            Ok(Arc::new(Float64Array::from(out)))
        }
        "NOW_NS" | "CURRENT_TIMESTAMP_NS" => {
            let now = monotonic_now_ns();
            literal_to_array(&LiteralValue::TimestampNs(now), nrows)
        }
        "TIMESTAMP_NS" => {
            check_arg_count(&upper, args, 1)?;
            let a = evaluate_scalar(&args[0], batch)?;
            let out: Vec<Option<i64>> = (0..nrows)
                .map(|i| extract_timestamp_ns_at(a.as_ref(), i))
                .collect();
            Ok(Arc::new(
                TimestampNanosecondArray::from(out).with_timezone("UTC"),
            ))
        }
        "EPOCH_HOUR" => {
            check_arg_count(&upper, args, 1)?;
            let a = evaluate_scalar(&args[0], batch)?;
            let out: Vec<Option<i32>> = (0..nrows)
                .map(|i| extract_timestamp_ns_at(a.as_ref(), i).map(epoch_hour_from_nanos))
                .collect();
            Ok(Arc::new(Int32Array::from(out)))
        }
        "HOUR_BUCKET" => {
            check_arg_count(&upper, args, 1)?;
            let a = evaluate_scalar(&args[0], batch)?;
            let out: Vec<Option<String>> = (0..nrows)
                .map(|i| extract_timestamp_ns_at(a.as_ref(), i).map(hour_bucket_from_nanos))
                .collect();
            Ok(Arc::new(StringArray::from(out)))
        }
        "CATEGORY_NAME" => {
            check_arg_count(&upper, args, 1)?;
            let a = evaluate_scalar(&args[0], batch)?;
            let out: Vec<Option<String>> = (0..nrows)
                .map(|i| {
                    let code = extract_i64_at(a.as_ref(), i)?;
                    Some(
                        ContextCategory::from_code(code.clamp(0, 255) as u8)
                            .as_str()
                            .to_string(),
                    )
                })
                .collect();
            Ok(Arc::new(StringArray::from(out)))
        }
        "KIND_NAME" => {
            check_arg_count(&upper, args, 1)?;
            let a = evaluate_scalar(&args[0], batch)?;
            let out: Vec<Option<String>> = (0..nrows)
                .map(|i| {
                    let code = extract_i64_at(a.as_ref(), i)?;
                    Some(MemoryRecordKind::from_code(code.clamp(0, 255) as u8).to_string())
                })
                .collect();
            Ok(Arc::new(StringArray::from(out)))
        }
        "VARIANT_GET" | "JSON_EXTRACT" => {
            check_arg_count(&upper, args, 2)?;
            let col = evaluate_scalar(&args[0], batch)?;
            let path = match &args[1] {
                Expression::Literal { value } => value.as_str_cow().unwrap_or_default(),
                other => {
                    let s = coerce_to_string_array(evaluate_scalar(other, batch)?.as_ref())?;
                    if s.is_empty() || s.is_null(0) {
                        String::new()
                    } else {
                        s.value(0).to_string()
                    }
                }
            };
            extract_variant_subpath_array(col.as_ref(), path.trim_start_matches("$."))
        }
        "XXH3_64" | "YGGDRYL_XXH3_64" => {
            if args.is_empty() {
                return Err(Error::Config(format!(
                    "function {upper} expects at least 1 argument, got 0"
                )));
            }
            if args.len() == 1 {
                let col = evaluate_scalar(&args[0], batch)?;
                return Ok(Arc::new(crate::xxhash::hash_arrow_array_xxh3(
                    col.as_ref(),
                    0,
                )?));
            }
            let mut cols: Vec<ArrayRef> = Vec::with_capacity(args.len());
            let mut fields: Vec<Arc<Field>> = Vec::with_capacity(args.len());
            for (idx, arg) in args.iter().enumerate() {
                let c = evaluate_scalar(arg, batch)?;
                fields.push(Arc::new(Field::new(
                    format!("__xxh3_arg_{idx}"),
                    c.data_type().clone(),
                    true,
                )));
                cols.push(c);
            }
            let mut opts = RecordBatchOptions::new();
            opts = opts.with_row_count(Some(nrows));
            let tmp_batch = RecordBatch::try_new_with_options(
                Arc::new(Schema::new(fields)),
                cols,
                &opts,
            )
            .map_err(|e| Error::Cache(format!("xxh3_64 composite batch build failed: {e}")))?;
            Ok(Arc::new(crate::xxhash::hash_record_batch_rows_xxh3(
                &tmp_batch, None, 0,
            )?))
        }
        "XXH3_128" | "YGGDRYL_XXH3_128" => {
            check_arg_count(&upper, args, 1)?;
            let col = evaluate_scalar(&args[0], batch)?;
            Ok(Arc::new(eval_array_bytes_map_to_string(
                col.as_ref(),
                nrows,
                crate::xxhash::xxh3_128_hex,
            )?))
        }
        "XXH64" | "YGGDRYL_XXH64" => {
            if args.is_empty() || args.len() > 2 {
                return Err(Error::Config(format!(
                    "function {upper} expects 1 or 2 arguments, got {}",
                    args.len()
                )));
            }
            let col = evaluate_scalar(&args[0], batch)?;
            let seed_col = if args.len() == 2 {
                Some(evaluate_scalar(&args[1], batch)?)
            } else {
                None
            };
            Ok(Arc::new(eval_xxh64_array(
                col.as_ref(),
                seed_col.as_deref(),
                nrows,
            )?))
        }
        "UUID_V7" | "YGGDRYL_UUID_V7" => {
            if args.len() > 1 {
                return Err(Error::Config(format!(
                    "function {upper} expects 0 or 1 arguments, got {}",
                    args.len()
                )));
            }
            if args.is_empty() {
                let out: Vec<Option<String>> = (0..nrows)
                    .map(|_| Some(crate::uuid_ext::uuid_v7_now().to_string()))
                    .collect();
                Ok(Arc::new(StringArray::from(out)))
            } else {
                let ts_col = evaluate_scalar(&args[0], batch)?;
                let out: Vec<Option<String>> = (0..nrows)
                    .map(|i| {
                        extract_timestamp_ns_at(ts_col.as_ref(), i)
                            .map(|ns| crate::uuid_ext::uuid_v7_from_timestamp_ns(ns).to_string())
                    })
                    .collect();
                Ok(Arc::new(StringArray::from(out)))
            }
        }
        "UUID_EVENT" | "YGGDRYL_UUID_EVENT" => {
            if args.len() != 2 && args.len() != 3 {
                return Err(Error::Config(format!(
                    "function {upper} expects 2 or 3 arguments (ts_ns, [domain], payload), got {}",
                    args.len()
                )));
            }
            let ts_col = evaluate_scalar(&args[0], batch)?;
            let (domain_col, payload_col) = if args.len() == 3 {
                (
                    Some(coerce_to_string_array(
                        evaluate_scalar(&args[1], batch)?.as_ref(),
                    )?),
                    evaluate_scalar(&args[2], batch)?,
                )
            } else {
                (None, evaluate_scalar(&args[1], batch)?)
            };
            Ok(Arc::new(eval_uuid_event_array(
                ts_col.as_ref(),
                domain_col.as_ref(),
                payload_col.as_ref(),
                nrows,
            )?))
        }
        "UUID_TS_NS" | "YGGDRYL_UUID_TS_NS" => {
            check_arg_count(&upper, args, 1)?;
            let col = evaluate_scalar(&args[0], batch)?;
            let out: Vec<Option<i64>> = (0..nrows)
                .map(|i| {
                    if col.is_null(i) {
                        return None;
                    }
                    if let Some(u) = crate::uuid_ext::extract_uuid_at(col.as_ref(), i) {
                        return crate::uuid_ext::extract_uuid_v7_timestamp_ns(&u);
                    }
                    None
                })
                .collect();
            Ok(Arc::new(Int64Array::from(out)))
        }
        _ => Err(Error::Config(format!(
            "unsupported scalar function '{name}' (note: aggregate functions require SELECT / GROUP BY)"
        ))),
    }
}

fn with_array_row_bytes<T>(
    col: &dyn Array,
    fallback_strings: Option<&StringArray>,
    row: usize,
    f: impl FnOnce(&[u8]) -> T,
) -> Option<T> {
    if row >= col.len() || col.is_null(row) {
        return None;
    }
    if let Some(sa) = col.as_any().downcast_ref::<StringArray>() {
        return Some(f(sa.value(row).as_bytes()));
    }
    if let Some(lsa) = col.as_any().downcast_ref::<LargeStringArray>() {
        return Some(f(lsa.value(row).as_bytes()));
    }
    if let Some(ba) = col.as_any().downcast_ref::<BinaryArray>() {
        return Some(f(ba.value(row)));
    }
    if let Some(lba) = col.as_any().downcast_ref::<LargeBinaryArray>() {
        return Some(f(lba.value(row)));
    }
    if let Some(fsb) = col.as_any().downcast_ref::<FixedSizeBinaryArray>() {
        return Some(f(fsb.value(row)));
    }
    if let Some(fb) = fallback_strings {
        if !fb.is_null(row) {
            return Some(f(fb.value(row).as_bytes()));
        }
    }
    None
}

fn array_needs_string_fallback(col: &dyn Array) -> bool {
    !matches!(
        col.data_type(),
        DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::FixedSizeBinary(_)
    )
}

fn eval_array_bytes_map_to_string(
    col: &dyn Array,
    nrows: usize,
    f: fn(&[u8]) -> String,
) -> Result<StringArray> {
    let fb = if array_needs_string_fallback(col) {
        Some(coerce_to_string_array(col)?)
    } else {
        None
    };
    let out: Vec<Option<String>> = (0..nrows)
        .map(|i| with_array_row_bytes(col, fb.as_ref(), i, f))
        .collect();
    Ok(StringArray::from(out))
}

fn eval_xxh64_array(
    col: &dyn Array,
    seed_col: Option<&dyn Array>,
    nrows: usize,
) -> Result<UInt64Array> {
    let fb = if array_needs_string_fallback(col) {
        Some(coerce_to_string_array(col)?)
    } else {
        None
    };
    let out: Vec<Option<u64>> = (0..nrows)
        .map(|i| {
            let seed = match seed_col {
                Some(sc) => {
                    if sc.is_null(i) {
                        return None;
                    }
                    extract_i64_at(sc, i).unwrap_or(0) as u64
                }
                None => 0u64,
            };
            with_array_row_bytes(col, fb.as_ref(), i, |bytes| crate::xxhash::xxh64(bytes, seed))
        })
        .collect();
    Ok(UInt64Array::from(out))
}

fn eval_uuid_event_array(
    ts_col: &dyn Array,
    domain_col: Option<&StringArray>,
    payload_col: &dyn Array,
    nrows: usize,
) -> Result<StringArray> {
    let fb = if array_needs_string_fallback(payload_col) {
        Some(coerce_to_string_array(payload_col)?)
    } else {
        None
    };
    let out: Vec<Option<String>> = (0..nrows)
        .map(|i| {
            let ts_ns = extract_timestamp_ns_at(ts_col, i)?;
            let dom = match domain_col {
                Some(dc) => {
                    if dc.is_null(i) {
                        return None;
                    }
                    dc.value(i)
                }
                None => "event",
            };
            with_array_row_bytes(payload_col, fb.as_ref(), i, |bytes| {
                crate::uuid_ext::uuid_for_event(ts_ns, dom, bytes).to_string()
            })
        })
        .collect();
    Ok(StringArray::from(out))
}

fn check_arg_count(fname: &str, args: &[Expression], expected: usize) -> Result<()> {
    if args.len() != expected {
        return Err(Error::Config(format!(
            "function {fname} expects {expected} argument(s), got {}",
            args.len()
        )));
    }
    Ok(())
}

// =============================================================================
// 3. Type Coercion, Extraction & SQL LIKE Helpers
// =============================================================================

/// Parses SQL `CAST(x AS <TYPE>)` target type names into standardized Arrow `DataType`s
/// (using 64-bit `TimeUnit::Nanosecond` UTC timestamps).
pub fn parse_sql_target_datatype(raw: &str) -> Result<DataType> {
    let norm = raw.trim().to_ascii_uppercase();
    let base = norm.split('(').next().unwrap_or(&norm).trim();
    match base {
        "BOOL" | "BOOLEAN" => Ok(DataType::Boolean),
        "TINYINT" | "INT8" => Ok(DataType::Int8),
        "SMALLINT" | "INT16" => Ok(DataType::Int16),
        "INT" | "INTEGER" | "INT32" => Ok(DataType::Int32),
        "BIGINT" | "LONG" | "INT64" => Ok(DataType::Int64),
        "UTINYINT" | "UINT8" => Ok(DataType::UInt8),
        "USMALLINT" | "UINT16" => Ok(DataType::UInt16),
        "UINT" | "UINT32" => Ok(DataType::UInt32),
        "UBIGINT" | "UINT64" => Ok(DataType::UInt64),
        "FLOAT" | "REAL" | "FLOAT32" => Ok(DataType::Float32),
        "DOUBLE" | "DOUBLE PRECISION" | "FLOAT64" | "NUMERIC" | "DECIMAL" => Ok(DataType::Float64),
        "TEXT" | "VARCHAR" | "CHAR" | "STRING" | "UTF8" => Ok(DataType::Utf8),
        "TIMESTAMP" | "TIMESTAMPTZ" | "TIMESTAMP_NS" | "TIMESTAMPTZ_NS" | "DATETIME" => Ok(
            DataType::Timestamp(TimeUnit::Nanosecond, Some("UTC".into())),
        ),
        _ => Err(Error::Config(format!("unsupported SQL CAST target type '{raw}'"))),
    }
}

/// Flexible Arrow column caster supporting `arrow_cast` plus zero-config best-effort adaptive
/// conversions across timestamps, messy numbers, booleans, JSON arrays <-> `List`/`FixedSizeList`,
/// and `VariantValue` (`YVAR\x01` / `arrow.variant`).
pub fn cast_array_flexible(arr: &ArrayRef, target_dt: &DataType) -> Result<ArrayRef> {
    cast_array_flexible_with_field(arr, target_dt, None, None)
}

/// Zero-config metadata-aware best-effort adaptive column caster inspecting Arrow `Field` metadata
/// (`ARROW:extension:name` = `arrow.variant` / `arrow.json` / `arrow.uuid`, `iceberg.type`,
/// `yggdryl.time_unit`, `unit`, `yggdryl.default`) to automatically bridge:
/// - `Uuid` (`FixedSizeBinary(16)` `arrow.uuid`) <-> `Utf8` / `LargeUtf8` / `Binary` / `Timestamp` / `Int64` / `Variant`
/// - Recursive nested `Struct` <-> `Struct` (3-pass `exact` -> `case-insensitive` -> `snake_case` field matching + missing field auto-fill!) & JSON `Utf8` <-> `Struct`
/// - Recursive nested `List` <-> `List` & `FixedSizeList` <-> `FixedSizeList` & `List` <-> `FixedSizeList`
/// - Full `VariantValue` (`YVAR\x01`) <-> any primitive, UUID, Timestamp, `List`, `FixedSizeList`, or `Struct`
/// - Messy currency/percent numbers, flexible booleans, dates, and 64-bit nanosecond timestamps!
pub fn cast_array_flexible_with_field(
    arr: &ArrayRef,
    target_dt: &DataType,
    target_field: Option<&Field>,
    src_field: Option<&Field>,
) -> Result<ArrayRef> {
    let target_is_variant = field_has_variant_meta(target_field);
    let src_is_variant = field_has_variant_meta(src_field) || array_has_yvar_magic(arr.as_ref());
    let target_is_uuid = crate::uuid_ext::is_arrow_uuid_field(target_field, target_dt);
    let src_is_uuid = crate::uuid_ext::is_arrow_uuid_field(src_field, arr.data_type())
        || matches!(arr.data_type(), DataType::FixedSizeBinary(16));

    if arr.data_type() == target_dt
        && target_is_variant == src_is_variant
        && target_is_uuid == src_is_uuid
    {
        return Ok(Arc::clone(arr));
    }
    if matches!(arr.data_type(), DataType::Null) {
        return Ok(arrow_array::new_null_array(target_dt, arr.len()));
    }

    // 1. Target is Binary `VariantValue` (`ARROW:extension:name` == `"arrow.variant"` or `iceberg.type` == `"variant"`)
    if matches!(target_dt, DataType::Binary) && target_is_variant && !src_is_variant {
        return encode_array_into_variant_binary(arr.as_ref());
    }

    // 2. Source is Binary `VariantValue` (`YVAR\x01`) -> unwrap JSON/scalar before casting to `target_dt`!
    if src_is_variant && !matches!(target_dt, DataType::Binary | DataType::LargeBinary) {
        let unpacked_strings = decode_variant_binary_to_strings(arr.as_ref());
        let str_ref: ArrayRef = Arc::new(unpacked_strings);
        if matches!(target_dt, DataType::Utf8) {
            return Ok(str_ref);
        }
        return cast_array_flexible_with_field(&str_ref, target_dt, target_field, None);
    }

    // 3. UUID (`FixedSizeBinary(16)` / `arrow.uuid`) bidirectional interop!
    if matches!(target_dt, DataType::FixedSizeBinary(16))
        && (target_is_uuid
            || matches!(
                arr.data_type(),
                DataType::Utf8
                    | DataType::LargeUtf8
                    | DataType::Timestamp(_, _)
                    | DataType::Int64
                    | DataType::Binary
                    | DataType::LargeBinary
            ))
    {
        let uuids = crate::uuid_ext::arrow_array_to_uuids(arr.as_ref());
        return Ok(Arc::new(crate::uuid_ext::uuids_to_arrow_array(&uuids)));
    }
    if src_is_uuid && matches!(target_dt, DataType::Utf8 | DataType::LargeUtf8) {
        let utf8_arr = crate::uuid_ext::format_uuid_array_to_utf8(arr.as_ref())?;
        if matches!(target_dt, DataType::LargeUtf8) {
            return cast_with_options(
                utf8_arr.as_ref(),
                &DataType::LargeUtf8,
                &CastOptions {
                    safe: true,
                    format_options: Default::default(),
                },
            )
            .map_err(|e| Error::Cache(format!("UUID -> LargeUtf8 failed: {e}")));
        }
        return Ok(utf8_arr);
    }
    if src_is_uuid && matches!(target_dt, DataType::Binary) {
        let uuids = crate::uuid_ext::arrow_array_to_uuids(arr.as_ref());
        let mut b = arrow_array::builder::BinaryBuilder::with_capacity(uuids.len(), uuids.len() * 16);
        for u in uuids {
            match u {
                Some(id) => b.append_value(id.as_bytes()),
                None => b.append_null(),
            }
        }
        return Ok(Arc::new(b.finish()));
    }
    if src_is_uuid && matches!(target_dt, DataType::Int64) {
        let uuids = crate::uuid_ext::arrow_array_to_uuids(arr.as_ref());
        let ts_vals: Vec<Option<i64>> = uuids
            .into_iter()
            .map(|u| u.and_then(|id| crate::uuid_ext::extract_uuid_v7_timestamp_ns(&id)))
            .collect();
        return Ok(Arc::new(Int64Array::from(ts_vals)));
    }

    // 4. Target is 64-bit Nanosecond Timestamp (including UUIDv7 -> Timestamp & `yggdryl.time_unit` metadata!)
    if let DataType::Timestamp(TimeUnit::Nanosecond, tz) = target_dt {
        let vals: Vec<Option<i64>> = if src_is_uuid {
            crate::uuid_ext::arrow_array_to_uuids(arr.as_ref())
                .into_iter()
                .map(|u| u.and_then(|id| crate::uuid_ext::extract_uuid_v7_timestamp_ns(&id)))
                .collect()
        } else {
            let unit_hint = src_field
                .or(target_field)
                .and_then(|f| {
                    f.metadata()
                        .get("yggdryl.time_unit")
                        .or_else(|| f.metadata().get("time_unit"))
                        .or_else(|| f.metadata().get("unit"))
                })
                .map(|s| s.trim().to_ascii_lowercase());
            (0..arr.len())
                .map(|i| extract_timestamp_ns_with_hint(arr.as_ref(), i, unit_hint.as_deref()))
                .collect()
        };
        let mut ts = TimestampNanosecondArray::from(vals);
        if let Some(tz_str) = tz {
            ts = ts.with_timezone(Arc::clone(tz_str));
        }
        return Ok(Arc::new(ts));
    }

    // 5. Target is Boolean -> forgiving string/numeric boolean coercion (`yes`/`no`, `on`/`off`, `1`/`0`, `enabled`/`disabled`)
    if matches!(target_dt, DataType::Boolean) {
        return Ok(Arc::new(coerce_to_boolean_array(arr.as_ref())?));
    }

    // 6. Recursive Nested `Struct`, `List`, and `FixedSizeList` Inner Casts!
    match (arr.data_type(), target_dt) {
        // 6a. `Struct` -> `Struct` (3-pass column resolution + recursive inner cast + missing child auto-fill!)
        (DataType::Struct(src_fields), DataType::Struct(dst_fields)) => {
            let sa = arr
                .as_any()
                .downcast_ref::<arrow_array::StructArray>()
                .ok_or_else(|| Error::Cache("failed to downcast StructArray".to_string()))?;
            let nrows = sa.len();
            let mut out_children = Vec::with_capacity(dst_fields.len());
            for dst_f in dst_fields {
                if let Some(src_idx) =
                    crate::table::schema_ops::resolve_struct_field_index(src_fields, dst_f.name())
                {
                    let src_child = sa.column(src_idx);
                    let src_f = &src_fields[src_idx];
                    let casted_child = cast_array_flexible_with_field(
                        src_child,
                        dst_f.data_type(),
                        Some(dst_f.as_ref()),
                        Some(src_f.as_ref()),
                    )?;
                    out_children.push(crate::table::schema_ops::coalesce_nulls_for_field(
                        casted_child,
                        dst_f.as_ref(),
                    )?);
                } else {
                    out_children.push(crate::table::schema_ops::create_missing_column_fill(
                        dst_f.as_ref(),
                        nrows,
                    )?);
                }
            }
            let rebuilt = arrow_array::StructArray::try_new(
                dst_fields.clone(),
                out_children,
                sa.nulls().cloned(),
            )
            .map_err(|e| Error::Cache(format!("nested StructArray cast failed: {e}")))?;
            return Ok(Arc::new(rebuilt));
        }

        // 6b. JSON `Utf8` / `LargeUtf8` -> `Struct(dst_fields)`
        (DataType::Utf8 | DataType::LargeUtf8, DataType::Struct(dst_fields)) => {
            let s_arr = coerce_to_string_array(arr.as_ref())?;
            return parse_json_strings_to_struct(&s_arr, dst_fields);
        }

        // 6c. `Struct` -> `Utf8` (serialize each row as compact JSON object)
        (DataType::Struct(_), DataType::Utf8) => {
            let mut b =
                arrow_array::builder::StringBuilder::with_capacity(arr.len(), arr.len() * 32);
            for r in 0..arr.len() {
                if arr.is_null(r) {
                    b.append_null();
                } else {
                    let jv = array_cell_to_json_value(arr.as_ref(), r);
                    b.append_value(jv.to_string());
                }
            }
            return Ok(Arc::new(b.finish()));
        }

        // 6d. `List(src_item)` -> `List(dst_item)` (vectorized inner values cast!)
        (DataType::List(src_item), DataType::List(dst_item)) => {
            let la = arr
                .as_any()
                .downcast_ref::<arrow_array::ListArray>()
                .ok_or_else(|| Error::Cache("failed to downcast ListArray".to_string()))?;
            let raw_values = cast_array_flexible_with_field(
                la.values(),
                dst_item.data_type(),
                Some(dst_item.as_ref()),
                Some(src_item.as_ref()),
            )?;
            let casted_values = crate::table::schema_ops::coalesce_nulls_for_field(
                raw_values,
                dst_item.as_ref(),
            )?;
            let rebuilt = arrow_array::ListArray::try_new(
                Arc::clone(dst_item),
                la.offsets().clone(),
                casted_values,
                la.nulls().cloned(),
            )
            .map_err(|e| Error::Cache(format!("nested ListArray cast failed: {e}")))?;
            return Ok(Arc::new(rebuilt));
        }

        // 6e. `FixedSizeList(src_item, src_len)` -> `FixedSizeList(dst_item, dst_len)`
        (
            DataType::FixedSizeList(src_item, src_len),
            DataType::FixedSizeList(dst_item, dst_len),
        ) => {
            let fsl = arr
                .as_any()
                .downcast_ref::<arrow_array::FixedSizeListArray>()
                .ok_or_else(|| Error::Cache("failed to downcast FixedSizeListArray".to_string()))?;
            if src_len == dst_len {
                let raw_values = cast_array_flexible_with_field(
                    fsl.values(),
                    dst_item.data_type(),
                    Some(dst_item.as_ref()),
                    Some(src_item.as_ref()),
                )?;
                let casted_values = crate::table::schema_ops::coalesce_nulls_for_field(
                    raw_values,
                    dst_item.as_ref(),
                )?;
                let rebuilt = arrow_array::FixedSizeListArray::try_new(
                    Arc::clone(dst_item),
                    *dst_len,
                    casted_values,
                    fsl.nulls().cloned(),
                )
                .map_err(|e| Error::Cache(format!("FixedSizeList inner cast failed: {e}")))?;
                return Ok(Arc::new(rebuilt));
            }
            // Different fixed lengths: convert via JSON list adapter with best-effort pad/slice
            let as_strings = coerce_to_string_array(arr.as_ref())?;
            return parse_json_strings_to_fixed_size_list(&as_strings, dst_item, *dst_len);
        }

        // 6f. `FixedSizeList(src_item, src_len)` -> `List(dst_item)`
        (DataType::FixedSizeList(src_item, src_len), DataType::List(dst_item)) => {
            let fsl = arr
                .as_any()
                .downcast_ref::<arrow_array::FixedSizeListArray>()
                .ok_or_else(|| Error::Cache("failed to downcast FixedSizeListArray".to_string()))?;
            let raw_values = cast_array_flexible_with_field(
                fsl.values(),
                dst_item.data_type(),
                Some(dst_item.as_ref()),
                Some(src_item.as_ref()),
            )?;
            let casted_values = crate::table::schema_ops::coalesce_nulls_for_field(
                raw_values,
                dst_item.as_ref(),
            )?;
            let step = (*src_len).max(0);
            let offsets_vec: Vec<i32> = (0..=fsl.len()).map(|i| (i as i32) * step).collect();
            let offsets = arrow_buffer::OffsetBuffer::new(offsets_vec.into());
            let rebuilt = arrow_array::ListArray::try_new(
                Arc::clone(dst_item),
                offsets,
                casted_values,
                fsl.nulls().cloned(),
            )
            .map_err(|e| Error::Cache(format!("FixedSizeList -> ListArray failed: {e}")))?;
            return Ok(Arc::new(rebuilt));
        }

        // 6g. `List(src_item)` -> `FixedSizeList(dst_item, dst_len)`
        (DataType::List(_), DataType::FixedSizeList(dst_item, dst_len)) => {
            let la = arr
                .as_any()
                .downcast_ref::<arrow_array::ListArray>()
                .ok_or_else(|| Error::Cache("failed to downcast ListArray".to_string()))?;
            let target_len = (*dst_len).max(0) as usize;
            let mut json_rows: Vec<Option<String>> = Vec::with_capacity(la.len());
            for r in 0..la.len() {
                if la.is_null(r) {
                    json_rows.push(None);
                } else {
                    let sub = la.value(r);
                    let mut elems = Vec::with_capacity(target_len);
                    for i in 0..target_len {
                        if i < sub.len() {
                            elems.push(array_cell_to_json_value(sub.as_ref(), i));
                        } else {
                            elems.push(serde_json::Value::Null);
                        }
                    }
                    json_rows.push(Some(serde_json::Value::Array(elems).to_string()));
                }
            }
            let s_arr = StringArray::from(json_rows);
            return parse_json_strings_to_fixed_size_list(&s_arr, dst_item, *dst_len);
        }

        _ => {}
    }

    // 7. String (`Utf8` / `LargeUtf8`) -> JSON Array `List<T>` or `FixedSizeList<T, N>` (e.g. vector embeddings!)
    if matches!(arr.data_type(), DataType::Utf8 | DataType::LargeUtf8) {
        match target_dt {
            DataType::List(item_field) => {
                let s_arr = coerce_to_string_array(arr.as_ref())?;
                return parse_json_strings_to_list(&s_arr, item_field);
            }
            DataType::FixedSizeList(item_field, fixed_len) => {
                let s_arr = coerce_to_string_array(arr.as_ref())?;
                return parse_json_strings_to_fixed_size_list(&s_arr, item_field, *fixed_len);
            }
            _ => {}
        }
    }

    // 8. `List<T>` / `FixedSizeList<T, N>` -> `Utf8` JSON string representation
    if matches!(
        arr.data_type(),
        DataType::List(_) | DataType::LargeList(_) | DataType::FixedSizeList(_, _)
    ) && matches!(target_dt, DataType::Utf8)
    {
        return Ok(Arc::new(coerce_to_string_array(arr.as_ref())?));
    }

    // 9. Try fast native `arrow_cast` (`safe: false` first so clean arrays avoid fallback overhead!)
    let strict_opts = CastOptions {
        safe: false,
        format_options: Default::default(),
    };
    if let Ok(exact) = cast_with_options(arr.as_ref(), target_dt, &strict_opts) {
        return Ok(exact);
    }

    // 10. Forgiving messy-number parser for `Utf8`/`LargeUtf8` -> `Int*` / `UInt*` / `Float*`
    //     (handles `"$1,234.50"`, `"85%"`, `"(42.0)"`, `"0xff"`, `"1_000"`, `"N/A"` -> `NULL`!)
    if matches!(arr.data_type(), DataType::Utf8 | DataType::LargeUtf8) && is_numeric_like(target_dt)
    {
        let s_arr = coerce_to_string_array(arr.as_ref())?;
        let is_percent_field = target_field
            .or(src_field)
            .and_then(|f| f.metadata().get("yggdryl.unit").or_else(|| f.metadata().get("unit")))
            .map(|u| u.eq_ignore_ascii_case("percent") || u == "%")
            .unwrap_or(false);
        if is_float_like(target_dt) {
            let fvals: Vec<Option<f64>> = (0..s_arr.len())
                .map(|i| {
                    if s_arr.is_null(i) {
                        None
                    } else {
                        parse_messy_f64(s_arr.value(i), is_percent_field)
                    }
                })
                .collect();
            let f64_arr: ArrayRef = Arc::new(Float64Array::from(fvals));
            if matches!(target_dt, DataType::Float64) {
                return Ok(f64_arr);
            }
            let safe_opts = CastOptions {
                safe: true,
                format_options: Default::default(),
            };
            return cast_with_options(f64_arr.as_ref(), target_dt, &safe_opts).map_err(|e| {
                Error::Cache(format!("adaptive float cast to {target_dt:?} failed: {e}"))
            });
        } else {
            let ivals: Vec<Option<i64>> = (0..s_arr.len())
                .map(|i| {
                    if s_arr.is_null(i) {
                        None
                    } else {
                        parse_messy_i64(s_arr.value(i))
                    }
                })
                .collect();
            let i64_arr: ArrayRef = Arc::new(Int64Array::from(ivals));
            if matches!(target_dt, DataType::Int64) {
                return Ok(i64_arr);
            }
            let safe_opts = CastOptions {
                safe: true,
                format_options: Default::default(),
            };
            return cast_with_options(i64_arr.as_ref(), target_dt, &safe_opts).map_err(|e| {
                Error::Cache(format!("adaptive int cast to {target_dt:?} failed: {e}"))
            });
        }
    }

    // 11. Final null-safe `arrow_cast` (`safe: true`)
    let opts = CastOptions {
        safe: true,
        format_options: Default::default(),
    };
    cast_with_options(arr.as_ref(), target_dt, &opts).map_err(|e| {
        Error::Cache(format!(
            "Arrow cast {:?} -> {:?} failed: {e}",
            arr.data_type(),
            target_dt
        ))
    })
}

fn parse_json_strings_to_struct(
    s_arr: &StringArray,
    dst_fields: &arrow_schema::Fields,
) -> Result<ArrayRef> {
    let nrows = s_arr.len();
    let mut parsed_rows: Vec<Option<serde_json::Map<String, serde_json::Value>>> =
        Vec::with_capacity(nrows);
    let mut null_flags: Vec<bool> = Vec::with_capacity(nrows);

    for r in 0..nrows {
        if s_arr.is_null(r) {
            parsed_rows.push(None);
            null_flags.push(false);
        } else {
            let trimmed = s_arr.value(r).trim();
            if let Ok(serde_json::Value::Object(map)) = serde_json::from_str(trimmed) {
                parsed_rows.push(Some(map));
                null_flags.push(true);
            } else {
                parsed_rows.push(None);
                null_flags.push(false);
            }
        }
    }

    let mut child_cols: Vec<ArrayRef> = Vec::with_capacity(dst_fields.len());
    for df in dst_fields {
        let df_snake = crate::table::schema_ops::to_snake_case(df.name());
        let mut child_strs: Vec<Option<String>> = Vec::with_capacity(nrows);
        let mut any_present = false;

        for row_opt in &parsed_rows {
            if let Some(map) = row_opt {
                // 3-pass JSON key lookup: 1. exact -> 2. case-insensitive -> 3. snake_case
                let val_opt = map
                    .get(df.name())
                    .or_else(|| {
                        map.iter()
                            .find(|(k, _)| k.eq_ignore_ascii_case(df.name()))
                            .map(|(_, v)| v)
                    })
                    .or_else(|| {
                        (!df_snake.is_empty()).then(|| {
                            map.iter()
                                .find(|(k, _)| crate::table::schema_ops::to_snake_case(k) == df_snake)
                                .map(|(_, v)| v)
                        }).flatten()
                    });
                match val_opt {
                    Some(serde_json::Value::Null) | None => child_strs.push(None),
                    Some(serde_json::Value::String(s)) => {
                        any_present = true;
                        child_strs.push(Some(s.clone()));
                    }
                    Some(other) => {
                        any_present = true;
                        child_strs.push(Some(other.to_string()));
                    }
                }
            } else {
                child_strs.push(None);
            }
        }

        if !any_present {
            child_cols.push(crate::table::schema_ops::create_missing_column_fill(
                df.as_ref(),
                nrows,
            )?);
        } else {
            let str_col: ArrayRef = Arc::new(StringArray::from(child_strs));
            let casted_child = cast_array_flexible_with_field(
                &str_col,
                df.data_type(),
                Some(df.as_ref()),
                None,
            )?;
            child_cols.push(crate::table::schema_ops::coalesce_nulls_for_field(
                casted_child,
                df.as_ref(),
            )?);
        }
    }

    let null_buf = if null_flags.iter().all(|&v| v) {
        None
    } else {
        Some(arrow_buffer::NullBuffer::from(null_flags))
    };
    let sa = arrow_array::StructArray::try_new(dst_fields.clone(), child_cols, null_buf)
        .map_err(|e| Error::Cache(format!("JSON -> StructArray build failed: {e}")))?;
    Ok(Arc::new(sa))
}

fn array_cell_to_json_value(arr: &dyn Array, row: usize) -> serde_json::Value {
    if arr.is_null(row) {
        return serde_json::Value::Null;
    }
    if let Some(fsb) = arr.as_any().downcast_ref::<arrow_array::FixedSizeBinaryArray>() {
        if fsb.value_length() == 16 {
            if let Some(u) = crate::uuid_ext::uuid_from_bytes_flexible(fsb.value(row)) {
                return serde_json::Value::String(u.to_string());
            }
        }
    }
    if let Some(ba) = arr.as_any().downcast_ref::<BinaryArray>() {
        let raw = ba.value(row);
        if raw.starts_with(b"YVAR\x01") {
            return VariantValue::decode_binary(raw).to_json();
        }
    }
    if let Some(sa) = arr.as_any().downcast_ref::<arrow_array::StructArray>() {
        let DataType::Struct(fields) = sa.data_type() else {
            return serde_json::Value::Null;
        };
        let mut map = serde_json::Map::with_capacity(fields.len());
        for (idx, f) in fields.iter().enumerate() {
            map.insert(f.name().clone(), array_cell_to_json_value(sa.column(idx).as_ref(), row));
        }
        return serde_json::Value::Object(map);
    }
    if let Some(la) = arr.as_any().downcast_ref::<arrow_array::ListArray>() {
        let sub = la.value(row);
        let items: Vec<serde_json::Value> =
            (0..sub.len()).map(|i| array_cell_to_json_value(sub.as_ref(), i)).collect();
        return serde_json::Value::Array(items);
    }
    if let Some(fsl) = arr.as_any().downcast_ref::<arrow_array::FixedSizeListArray>() {
        let sub = fsl.value(row);
        let items: Vec<serde_json::Value> =
            (0..sub.len()).map(|i| array_cell_to_json_value(sub.as_ref(), i)).collect();
        return serde_json::Value::Array(items);
    }
    match extract_literal_at(arr, row) {
        LiteralValue::Null => serde_json::Value::Null,
        LiteralValue::Bool(b) => serde_json::Value::Bool(b),
        LiteralValue::Int64(n) | LiteralValue::TimestampNs(n) => serde_json::json!(n),
        LiteralValue::UInt64(u) => serde_json::json!(u),
        LiteralValue::Float64(f) => serde_json::json!(f),
        LiteralValue::Utf8(s) => serde_json::Value::String(s),
    }
}

fn field_has_variant_meta(field: Option<&Field>) -> bool {
    let Some(f) = field else {
        return false;
    };
    let meta = f.metadata();
    meta.get("ARROW:extension:name")
        .map(|v| v == crate::memory::ARROW_VARIANT_EXT_NAME || v == "arrow.json")
        .unwrap_or(false)
        || meta
            .get(crate::memory::ICEBERG_TYPE_META_KEY)
            .map(|v| v.eq_ignore_ascii_case("variant"))
            .unwrap_or(false)
}

fn array_has_yvar_magic(arr: &dyn Array) -> bool {
    if let Some(ba) = arr.as_any().downcast_ref::<BinaryArray>() {
        for i in 0..ba.len().min(16) {
            if !ba.is_null(i) {
                return ba.value(i).starts_with(b"YVAR\x01");
            }
        }
    }
    false
}

fn encode_array_into_variant_binary(arr: &dyn Array) -> Result<ArrayRef> {
    let mut builder = arrow_array::builder::BinaryBuilder::with_capacity(arr.len(), arr.len() * 24);
    for i in 0..arr.len() {
        if arr.is_null(i) {
            builder.append_null();
        } else if let Some(s) = arr.as_any().downcast_ref::<StringArray>() {
            let raw = s.value(i).trim();
            let jv = serde_json::from_str::<serde_json::Value>(raw)
                .unwrap_or_else(|_| serde_json::Value::String(s.value(i).to_string()));
            let var = VariantValue::from_json(&jv);
            builder.append_value(var.encode_binary());
        } else {
            let jv = array_cell_to_json_value(arr, i);
            let var = VariantValue::from_json(&jv);
            builder.append_value(var.encode_binary());
        }
    }
    Ok(Arc::new(builder.finish()))
}

fn decode_variant_binary_to_strings(arr: &dyn Array) -> StringArray {
    let Some(ba) = arr.as_any().downcast_ref::<BinaryArray>() else {
        return StringArray::from(vec![None::<String>; arr.len()]);
    };
    let vals: Vec<Option<String>> = (0..ba.len())
        .map(|i| {
            if ba.is_null(i) {
                None
            } else {
                let raw = ba.value(i);
                if raw.starts_with(b"YVAR\x01") {
                    let jv = VariantValue::decode_binary(raw).to_json();
                    match jv {
                        serde_json::Value::Null => None,
                        serde_json::Value::String(s) => Some(s),
                        other => Some(other.to_string()),
                    }
                } else {
                    std::str::from_utf8(raw).ok().map(ToString::to_string)
                }
            }
        })
        .collect();
    StringArray::from(vals)
}

fn extract_timestamp_ns_with_hint(col: &dyn Array, idx: usize, unit_hint: Option<&str>) -> Option<i64> {
    if col.is_null(idx) {
        return None;
    }
    if is_numeric_like(col.data_type()) {
        if let Some(hint) = unit_hint {
            if let Some(f) = extract_f64_at(col, idx) {
                return match hint {
                    "s" | "sec" | "secs" | "second" | "seconds" => Some((f * 1_000_000_000.0) as i64),
                    "ms" | "milli" | "millis" | "millisecond" | "milliseconds" => {
                        Some((f * 1_000_000.0) as i64)
                    }
                    "us" | "micro" | "micros" | "microsecond" | "microseconds" => {
                        Some((f * 1_000.0) as i64)
                    }
                    "ns" | "nano" | "nanos" | "nanosecond" | "nanoseconds" => Some(f as i64),
                    _ => extract_timestamp_ns_at(col, idx),
                };
            }
        }
    }
    extract_timestamp_ns_at(col, idx)
}

fn parse_messy_f64(raw: &str, scale_percent: bool) -> Option<f64> {
    let mut s = raw.trim();
    if s.is_empty()
        || matches!(
            s.to_ascii_lowercase().as_str(),
            "null" | "none" | "n/a" | "na" | "nan" | "-" | "--"
        )
    {
        return None;
    }
    let mut neg = false;
    if s.starts_with('(') && s.ends_with(')') && s.len() > 2 {
        neg = true;
        s = s[1..s.len() - 1].trim();
    }
    let mut had_pct = false;
    if let Some(stripped) = s.strip_suffix('%') {
        had_pct = true;
        s = stripped.trim();
    }
    // Strip currency symbols (`$`, `€`, `£`, `¥`) and thousand separators (`,`, `_`, spaces)
    let cleaned: String = s
        .chars()
        .filter(|c| {
            !matches!(*c, '$' | '€' | '£' | '¥' | ',' | '_') && !c.is_whitespace()
        })
        .collect();
    if cleaned.is_empty() {
        return None;
    }
    let mut val = if let Some(hex) = cleaned.strip_prefix("0x").or_else(|| cleaned.strip_prefix("0X")) {
        i64::from_str_radix(hex, 16).ok()? as f64
    } else {
        cleaned.parse::<f64>().ok()?
    };
    if neg {
        val = -val;
    }
    if had_pct && scale_percent {
        val /= 100.0;
    }
    val.is_finite().then_some(val)
}

fn parse_messy_i64(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        return i64::from_str_radix(&hex.replace('_', ""), 16).ok();
    }
    if let Some(bin) = s.strip_prefix("0b").or_else(|| s.strip_prefix("0B")) {
        return i64::from_str_radix(&bin.replace('_', ""), 2).ok();
    }
    parse_messy_f64(s, false).map(|f| f.round() as i64)
}

fn parse_json_array_elements(raw: &str) -> Option<Vec<serde_json::Value>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(serde_json::Value::Array(items)) = serde_json::from_str::<serde_json::Value>(trimmed) {
        return Some(items);
    }
    // Also support bracketless comma-separated numeric lists like `"0.1, 0.2, 0.3"`
    let inner = trimmed
        .strip_prefix('[')
        .and_then(|x| x.strip_suffix(']'))
        .unwrap_or(trimmed);
    if inner.contains(',') {
        let parts: Vec<serde_json::Value> = inner
            .split(',')
            .map(|p| {
                let t = p.trim().trim_matches('"');
                if let Ok(f) = t.parse::<f64>() {
                    serde_json::json!(f)
                } else {
                    serde_json::Value::String(t.to_string())
                }
            })
            .collect();
        return Some(parts);
    }
    None
}

fn parse_json_strings_to_list(s_arr: &StringArray, item_field: &Arc<Field>) -> Result<ArrayRef> {
    match item_field.data_type() {
        DataType::Float32 => {
            let mut lb = arrow_array::builder::ListBuilder::new(
                arrow_array::builder::Float32Builder::new(),
            )
            .with_field(Arc::clone(item_field));
            for i in 0..s_arr.len() {
                if s_arr.is_null(i) {
                    lb.append_null();
                } else if let Some(items) = parse_json_array_elements(s_arr.value(i)) {
                    for it in items {
                        match it.as_f64().or_else(|| it.as_str().and_then(|x| x.parse::<f64>().ok())) {
                            Some(f) => lb.values().append_value(f as f32),
                            None => lb.values().append_null(),
                        }
                    }
                    lb.append(true);
                } else {
                    lb.append_null();
                }
            }
            Ok(Arc::new(lb.finish()))
        }
        DataType::Float64 => {
            let mut lb = arrow_array::builder::ListBuilder::new(
                arrow_array::builder::Float64Builder::new(),
            )
            .with_field(Arc::clone(item_field));
            for i in 0..s_arr.len() {
                if s_arr.is_null(i) {
                    lb.append_null();
                } else if let Some(items) = parse_json_array_elements(s_arr.value(i)) {
                    for it in items {
                        match it.as_f64().or_else(|| it.as_str().and_then(|x| x.parse::<f64>().ok())) {
                            Some(f) => lb.values().append_value(f),
                            None => lb.values().append_null(),
                        }
                    }
                    lb.append(true);
                } else {
                    lb.append_null();
                }
            }
            Ok(Arc::new(lb.finish()))
        }
        DataType::Int64 | DataType::Int32 => {
            let mut lb = arrow_array::builder::ListBuilder::new(
                arrow_array::builder::Int64Builder::new(),
            );
            for i in 0..s_arr.len() {
                if s_arr.is_null(i) {
                    lb.append_null();
                } else if let Some(items) = parse_json_array_elements(s_arr.value(i)) {
                    for it in items {
                        match it.as_i64().or_else(|| it.as_str().and_then(|x| x.parse::<i64>().ok())) {
                            Some(n) => lb.values().append_value(n),
                            None => lb.values().append_null(),
                        }
                    }
                    lb.append(true);
                } else {
                    lb.append_null();
                }
            }
            let raw_list: ArrayRef = Arc::new(lb.finish());
            let target = DataType::List(Arc::clone(item_field));
            if raw_list.data_type() == &target {
                Ok(raw_list)
            } else {
                let opts = CastOptions {
                    safe: true,
                    format_options: Default::default(),
                };
                cast_with_options(raw_list.as_ref(), &target, &opts)
                    .map_err(|e| Error::Cache(format!("list int cast failed: {e}")))
            }
        }
        _ => {
            let mut lb = arrow_array::builder::ListBuilder::new(
                arrow_array::builder::StringBuilder::new(),
            )
            .with_field(Arc::new(Field::new(item_field.name(), DataType::Utf8, true)));
            for i in 0..s_arr.len() {
                if s_arr.is_null(i) {
                    lb.append_null();
                } else if let Some(items) = parse_json_array_elements(s_arr.value(i)) {
                    for it in items {
                        if it.is_null() {
                            lb.values().append_null();
                        } else if let Some(st) = it.as_str() {
                            lb.values().append_value(st);
                        } else {
                            lb.values().append_value(it.to_string());
                        }
                    }
                    lb.append(true);
                } else {
                    lb.append_null();
                }
            }
            let raw_list: ArrayRef = Arc::new(lb.finish());
            let target = DataType::List(Arc::clone(item_field));
            if raw_list.data_type() == &target {
                Ok(raw_list)
            } else {
                cast_array_flexible_with_field(&raw_list, &target, None, None)
            }
        }
    }
}

fn parse_json_strings_to_fixed_size_list(
    s_arr: &StringArray,
    item_field: &Arc<Field>,
    fixed_len: i32,
) -> Result<ArrayRef> {
    let dim = fixed_len.max(0) as usize;
    let mut fb = arrow_array::builder::FixedSizeListBuilder::new(
        arrow_array::builder::Float32Builder::new(),
        fixed_len,
    )
    .with_field(Arc::new(Field::new(
        item_field.name(),
        DataType::Float32,
        item_field.is_nullable(),
    )));

    for i in 0..s_arr.len() {
        if s_arr.is_null(i) {
            for _ in 0..dim {
                if item_field.is_nullable() {
                    fb.values().append_null();
                } else {
                    fb.values().append_value(0.0);
                }
            }
            fb.append(false);
        } else if let Some(items) = parse_json_array_elements(s_arr.value(i)) {
            for d in 0..dim {
                let val = items
                    .get(d)
                    .and_then(|it| {
                        it.as_f64()
                            .or_else(|| it.as_str().and_then(|x| x.parse::<f64>().ok()))
                    })
                    .unwrap_or(0.0);
                fb.values().append_value(val as f32);
            }
            fb.append(true);
        } else {
            for _ in 0..dim {
                if item_field.is_nullable() {
                    fb.values().append_null();
                } else {
                    fb.values().append_value(0.0);
                }
            }
            fb.append(false);
        }
    }
    let f32_fixed: ArrayRef = Arc::new(fb.finish());
    let target_dt = DataType::FixedSizeList(Arc::clone(item_field), fixed_len);
    if f32_fixed.data_type() == &target_dt {
        Ok(f32_fixed)
    } else {
        cast_array_flexible_with_field(&f32_fixed, &target_dt, None, None)
    }
}

fn coerce_to_boolean_array(arr: &dyn Array) -> Result<BooleanArray> {
    if let Some(b) = arr.as_any().downcast_ref::<BooleanArray>() {
        return Ok(b.clone());
    }
    let n = arr.len();
    let vals: Vec<Option<bool>> = (0..n)
        .map(|i| {
            if arr.is_null(i) {
                None
            } else if let Some(v) = extract_i64_at(arr, i) {
                Some(v != 0)
            } else if let Some(f) = extract_f64_at(arr, i) {
                Some(f != 0.0 && !f.is_nan())
            } else if let Some(s) = arr.as_any().downcast_ref::<StringArray>() {
                match s.value(i).trim().to_ascii_lowercase().as_str() {
                    "true" | "t" | "1" | "yes" | "y" | "on" | "enabled" => Some(true),
                    "false" | "f" | "0" | "no" | "n" | "off" | "disabled" => Some(false),
                    _ => None,
                }
            } else if let Some(ls) = arr.as_any().downcast_ref::<LargeStringArray>() {
                match ls.value(i).trim().to_ascii_lowercase().as_str() {
                    "true" | "t" | "1" | "yes" | "y" | "on" | "enabled" => Some(true),
                    "false" | "f" | "0" | "no" | "n" | "off" | "disabled" => Some(false),
                    _ => None,
                }
            } else {
                None
            }
        })
        .collect();
    Ok(BooleanArray::from(vals))
}

fn coerce_to_string_array(arr: &dyn Array) -> Result<StringArray> {
    if let Some(s) = arr.as_any().downcast_ref::<StringArray>() {
        return Ok(s.clone());
    }
    if let Some(ls) = arr.as_any().downcast_ref::<LargeStringArray>() {
        let vals: Vec<Option<&str>> = (0..ls.len())
            .map(|i| (!ls.is_null(i)).then(|| ls.value(i)))
            .collect();
        return Ok(StringArray::from(vals));
    }
    let vals: Vec<Option<String>> = (0..arr.len())
        .map(|i| extract_literal_at(arr, i).as_str_cow())
        .collect();
    Ok(StringArray::from(vals))
}

fn is_integer_like(dt: &DataType) -> bool {
    matches!(
        dt,
        DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::UInt8
            | DataType::UInt16
            | DataType::UInt32
            | DataType::UInt64
    )
}

fn is_float_like(dt: &DataType) -> bool {
    matches!(dt, DataType::Float32 | DataType::Float64)
}

fn is_numeric_like(dt: &DataType) -> bool {
    is_integer_like(dt) || is_float_like(dt)
}

fn extract_i64_at(col: &dyn Array, idx: usize) -> Option<i64> {
    if col.is_null(idx) {
        return None;
    }
    match col.data_type() {
        DataType::Int8 => Some(col.as_any().downcast_ref::<Int8Array>()?.value(idx) as i64),
        DataType::Int16 => Some(col.as_any().downcast_ref::<Int16Array>()?.value(idx) as i64),
        DataType::Int32 => Some(col.as_any().downcast_ref::<Int32Array>()?.value(idx) as i64),
        DataType::Int64 => Some(col.as_any().downcast_ref::<Int64Array>()?.value(idx)),
        DataType::UInt8 => Some(col.as_any().downcast_ref::<UInt8Array>()?.value(idx) as i64),
        DataType::UInt16 => Some(col.as_any().downcast_ref::<UInt16Array>()?.value(idx) as i64),
        DataType::UInt32 => Some(col.as_any().downcast_ref::<UInt32Array>()?.value(idx) as i64),
        DataType::UInt64 => {
            i64::try_from(col.as_any().downcast_ref::<UInt64Array>()?.value(idx)).ok()
        }
        DataType::Float32 => {
            let v = col.as_any().downcast_ref::<Float32Array>()?.value(idx);
            v.is_finite().then_some(v as i64)
        }
        DataType::Float64 => {
            let v = col.as_any().downcast_ref::<Float64Array>()?.value(idx);
            v.is_finite().then_some(v as i64)
        }
        DataType::Boolean => Some(if col.as_any().downcast_ref::<BooleanArray>()?.value(idx) {
            1
        } else {
            0
        }),
        DataType::Timestamp(_, _) => extract_timestamp_ns_at(col, idx),
        DataType::Utf8 => col
            .as_any()
            .downcast_ref::<StringArray>()?
            .value(idx)
            .trim()
            .parse::<i64>()
            .ok(),
        _ => None,
    }
}

fn extract_u64_at(col: &dyn Array, idx: usize) -> Option<u64> {
    if col.is_null(idx) {
        return None;
    }
    match col.data_type() {
        DataType::UInt8 => Some(col.as_any().downcast_ref::<UInt8Array>()?.value(idx) as u64),
        DataType::UInt16 => Some(col.as_any().downcast_ref::<UInt16Array>()?.value(idx) as u64),
        DataType::UInt32 => Some(col.as_any().downcast_ref::<UInt32Array>()?.value(idx) as u64),
        DataType::UInt64 => Some(col.as_any().downcast_ref::<UInt64Array>()?.value(idx)),
        _ => extract_i64_at(col, idx).and_then(|v| u64::try_from(v).ok()),
    }
}

fn extract_i128_at(col: &dyn Array, idx: usize) -> Option<i128> {
    if col.is_null(idx) {
        return None;
    }
    if let DataType::UInt64 = col.data_type() {
        return Some(col.as_any().downcast_ref::<UInt64Array>()?.value(idx) as i128);
    }
    extract_i64_at(col, idx).map(|v| v as i128)
}

fn extract_f64_at(col: &dyn Array, idx: usize) -> Option<f64> {
    if col.is_null(idx) {
        return None;
    }
    match col.data_type() {
        DataType::Float32 => Some(col.as_any().downcast_ref::<Float32Array>()?.value(idx) as f64),
        DataType::Float64 => Some(col.as_any().downcast_ref::<Float64Array>()?.value(idx)),
        DataType::UInt64 => Some(col.as_any().downcast_ref::<UInt64Array>()?.value(idx) as f64),
        DataType::Utf8 => col
            .as_any()
            .downcast_ref::<StringArray>()?
            .value(idx)
            .trim()
            .parse::<f64>()
            .ok(),
        _ => extract_i64_at(col, idx).map(|v| v as f64),
    }
}

fn extract_timestamp_ns_at(col: &dyn Array, idx: usize) -> Option<i64> {
    if col.is_null(idx) {
        return None;
    }
    match col.data_type() {
        DataType::Timestamp(TimeUnit::Nanosecond, _) => {
            Some(col.as_any().downcast_ref::<TimestampNanosecondArray>()?.value(idx))
        }
        DataType::Timestamp(TimeUnit::Microsecond, _) => Some(
            col.as_any()
                .downcast_ref::<TimestampMicrosecondArray>()?
                .value(idx)
                .saturating_mul(1_000),
        ),
        DataType::Timestamp(TimeUnit::Millisecond, _) => Some(
            col.as_any()
                .downcast_ref::<TimestampMillisecondArray>()?
                .value(idx)
                .saturating_mul(1_000_000),
        ),
        DataType::Timestamp(TimeUnit::Second, _) => Some(
            col.as_any()
                .downcast_ref::<TimestampSecondArray>()?
                .value(idx)
                .saturating_mul(1_000_000_000),
        ),
        DataType::Utf8 => {
            parse_str_timestamp_ns(col.as_any().downcast_ref::<StringArray>()?.value(idx))
        }
        DataType::LargeUtf8 => {
            parse_str_timestamp_ns(col.as_any().downcast_ref::<LargeStringArray>()?.value(idx))
        }
        _ => extract_i64_at(col, idx).map(normalize_to_nanos),
    }
}

pub fn extract_literal_at(col: &dyn Array, idx: usize) -> LiteralValue {
    if col.is_null(idx) {
        return LiteralValue::Null;
    }
    match col.data_type() {
        DataType::Boolean => col
            .as_any()
            .downcast_ref::<BooleanArray>()
            .map(|a| LiteralValue::Bool(a.value(idx)))
            .unwrap_or(LiteralValue::Null),
        DataType::Int8 | DataType::Int16 | DataType::Int32 | DataType::Int64 => {
            extract_i64_at(col, idx)
                .map(LiteralValue::Int64)
                .unwrap_or(LiteralValue::Null)
        }
        DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
            extract_u64_at(col, idx)
                .map(LiteralValue::UInt64)
                .unwrap_or(LiteralValue::Null)
        }
        DataType::Float32 | DataType::Float64 => extract_f64_at(col, idx)
            .map(LiteralValue::Float64)
            .unwrap_or(LiteralValue::Null),
        DataType::Timestamp(_, _) => extract_timestamp_ns_at(col, idx)
            .map(LiteralValue::TimestampNs)
            .unwrap_or(LiteralValue::Null),
        DataType::Utf8 => col
            .as_any()
            .downcast_ref::<StringArray>()
            .map(|a| LiteralValue::Utf8(a.value(idx).to_string()))
            .unwrap_or(LiteralValue::Null),
        DataType::LargeUtf8 => col
            .as_any()
            .downcast_ref::<LargeStringArray>()
            .map(|a| LiteralValue::Utf8(a.value(idx).to_string()))
            .unwrap_or(LiteralValue::Null),
        DataType::Binary => col
            .as_any()
            .downcast_ref::<BinaryArray>()
            .map(|a| LiteralValue::Utf8(VariantValue::decode_binary(a.value(idx)).to_json().to_string()))
            .unwrap_or(LiteralValue::Null),
        _ => LiteralValue::Utf8(format!("<{:?}>", col.data_type())),
    }
}

fn literals_to_typed_array(lits: &[LiteralValue], dt: &DataType) -> Result<ArrayRef> {
    match dt {
        DataType::Boolean => {
            let v: Vec<Option<bool>> = lits.iter().map(|l| l.as_bool()).collect();
            Ok(Arc::new(BooleanArray::from(v)))
        }
        DataType::Int8 => {
            let v: Vec<Option<i8>> = lits
                .iter()
                .map(|l| l.as_i64().and_then(|x| i8::try_from(x).ok()))
                .collect();
            Ok(Arc::new(Int8Array::from(v)))
        }
        DataType::Int16 => {
            let v: Vec<Option<i16>> = lits
                .iter()
                .map(|l| l.as_i64().and_then(|x| i16::try_from(x).ok()))
                .collect();
            Ok(Arc::new(Int16Array::from(v)))
        }
        DataType::Int32 => {
            let v: Vec<Option<i32>> = lits
                .iter()
                .map(|l| l.as_i64().and_then(|x| i32::try_from(x).ok()))
                .collect();
            Ok(Arc::new(Int32Array::from(v)))
        }
        DataType::Int64 => {
            let v: Vec<Option<i64>> = lits.iter().map(|l| l.as_i64()).collect();
            Ok(Arc::new(Int64Array::from(v)))
        }
        DataType::UInt8 => {
            let v: Vec<Option<u8>> = lits
                .iter()
                .map(|l| l.as_i64().and_then(|x| u8::try_from(x).ok()))
                .collect();
            Ok(Arc::new(UInt8Array::from(v)))
        }
        DataType::UInt16 => {
            let v: Vec<Option<u16>> = lits
                .iter()
                .map(|l| l.as_i64().and_then(|x| u16::try_from(x).ok()))
                .collect();
            Ok(Arc::new(UInt16Array::from(v)))
        }
        DataType::UInt32 => {
            let v: Vec<Option<u32>> = lits
                .iter()
                .map(|l| l.as_i64().and_then(|x| u32::try_from(x).ok()))
                .collect();
            Ok(Arc::new(UInt32Array::from(v)))
        }
        DataType::UInt64 => {
            let v: Vec<Option<u64>> = lits
                .iter()
                .map(|l| match l {
                    LiteralValue::UInt64(u) => Some(*u),
                    other => other.as_i64().and_then(|x| u64::try_from(x).ok()),
                })
                .collect();
            Ok(Arc::new(UInt64Array::from(v)))
        }
        DataType::Float32 => {
            let v: Vec<Option<f32>> = lits.iter().map(|l| l.as_f64().map(|f| f as f32)).collect();
            Ok(Arc::new(Float32Array::from(v)))
        }
        DataType::Float64 => {
            let v: Vec<Option<f64>> = lits.iter().map(|l| l.as_f64()).collect();
            Ok(Arc::new(Float64Array::from(v)))
        }
        DataType::Timestamp(_, tz) => {
            let v: Vec<Option<i64>> = lits.iter().map(parse_literal_timestamp_ns).collect();
            let mut arr = TimestampNanosecondArray::from(v);
            if let Some(tz_str) = tz {
                arr = arr.with_timezone(Arc::clone(tz_str));
            } else {
                arr = arr.with_timezone("UTC");
            }
            Ok(Arc::new(arr))
        }
        _ => {
            let v: Vec<Option<String>> = lits.iter().map(|l| l.as_str_cow()).collect();
            Ok(Arc::new(StringArray::from(v)))
        }
    }
}

/// Iterative backtracking SQL `LIKE` matcher (`%` = 0+ chars, `_` = 1 char, `\` = escape).
fn sql_like_match(text: &[char], pat: &[char]) -> bool {
    let (mut ti, mut pi) = (0usize, 0usize);
    let (mut star_pi, mut star_ti) = (None::<usize>, 0usize);

    while ti < text.len() {
        if pi < pat.len() && pat[pi] == '\\' && pi + 1 < pat.len() {
            if text[ti] == pat[pi + 1] {
                ti += 1;
                pi += 2;
                continue;
            }
        } else if pi < pat.len() && (pat[pi] == '_' || pat[pi] == text[ti]) {
            ti += 1;
            pi += 1;
            continue;
        } else if pi < pat.len() && pat[pi] == '%' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
            continue;
        }

        if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }

    while pi < pat.len() && pat[pi] == '%' {
        pi += 1;
    }
    pi == pat.len()
}

// =============================================================================
// 4. Streaming Relational Query Executor (`execute_expression_stream`)
// =============================================================================

/// Executes any relational or filter `Expression` (`Select`, `Filter`, `Group`, `View`,
/// `Project`, `Sort`, `Limit`, or standalone filter predicate) over a `RecordBatchStream`,
/// preserving streaming execution and populating Arrow `Schema` & `Field` statistics metadata!
pub fn execute_expression_stream(
    expr: &Expression,
    input: RecordBatchStream,
    input_schema: Arc<Schema>,
) -> Result<RecordBatchStream> {
    execute_expression_stream_with_meta(expr, input, input_schema, HashMap::new())
}

/// Same as [`execute_expression_stream`], attaching additional storage pushdown metadata
/// (`yggdryl.stats.scanned_files`, `pruned_files`, `pruned_rows`) onto every emitted Arrow `Schema`!
pub fn execute_expression_stream_with_meta(
    expr: &Expression,
    input: RecordBatchStream,
    input_schema: Arc<Schema>,
    extra_schema_meta: HashMap<String, String>,
) -> Result<RecordBatchStream> {
    let simplified = simplify_expr(expr);
    let (raw_stream, num_cols, field_sources, mut merged_meta) =
        build_raw_execution_stream(&simplified, input, input_schema)?;
    merged_meta.extend(extra_schema_meta);
    Ok(wrap_stream_with_stats(
        raw_stream,
        simplified,
        num_cols,
        field_sources,
        merged_meta,
    ))
}

type RawPlanOutput = (
    RecordBatchStream,
    usize,
    Vec<Option<String>>,
    HashMap<String, String>,
);

fn build_raw_execution_stream(
    expr: &Expression,
    input: RecordBatchStream,
    input_schema: Arc<Schema>,
) -> Result<RawPlanOutput> {
    match expr {
        Expression::View(v) => {
            let (s, ncols, fsources, mut meta) =
                build_raw_execution_stream(&v.query, input, input_schema)?;
            meta.insert("yggdryl.view.name".to_string(), v.name.clone());
            meta.insert(
                "yggdryl.view.materialized".to_string(),
                v.materialized.to_string(),
            );
            Ok((s, ncols, fsources, meta))
        }

        Expression::TableRef { .. } | Expression::Wildcard => {
            let ncols = input_schema.fields().len();
            let fsources = input_schema
                .fields()
                .iter()
                .map(|f| Some(f.name().clone()))
                .collect();
            Ok((input, ncols, fsources, HashMap::new()))
        }

        Expression::Filter(f) => {
            let base_stream = match &f.input {
                Some(inp) if !matches!(inp.as_ref(), Expression::TableRef { .. }) => {
                    build_raw_execution_stream(inp, input, Arc::clone(&input_schema))?.0
                }
                _ => input,
            };
            let pred = *f.predicate.clone();
            let ncols = input_schema.fields().len();
            let fsources = input_schema
                .fields()
                .iter()
                .map(|fl| Some(fl.name().clone()))
                .collect();
            let filtered = filter_stream_non_empty(base_stream, pred);
            Ok((filtered, ncols, fsources, HashMap::new()))
        }

        Expression::Project(p) => {
            let base_stream = match &p.input {
                Some(inp) if !matches!(inp.as_ref(), Expression::TableRef { .. }) => {
                    build_raw_execution_stream(inp, input, Arc::clone(&input_schema))?.0
                }
                _ => input,
            };
            let exprs = p.exprs.clone();
            let fsources = expand_projection_sources(&exprs, &input_schema);
            let ncols = fsources.len();
            let projected = project_stream_batches(base_stream, exprs);
            Ok((projected, ncols, fsources, HashMap::new()))
        }

        Expression::Limit(l) => {
            let base_stream = match &l.input {
                Some(inp) if !matches!(inp.as_ref(), Expression::TableRef { .. }) => {
                    build_raw_execution_stream(inp, input, Arc::clone(&input_schema))?.0
                }
                _ => input,
            };
            let ncols = input_schema.fields().len();
            let fsources = input_schema
                .fields()
                .iter()
                .map(|fl| Some(fl.name().clone()))
                .collect();
            let sliced = slice_stream_limit_offset(base_stream, l.offset, Some(l.limit));
            Ok((sliced, ncols, fsources, HashMap::new()))
        }

        Expression::Sort(s) => {
            let base_stream = match &s.input {
                Some(inp) if !matches!(inp.as_ref(), Expression::TableRef { .. }) => {
                    build_raw_execution_stream(inp, input, Arc::clone(&input_schema))?.0
                }
                _ => input,
            };
            let orders = s.order_by.clone();
            let ncols = input_schema.fields().len();
            let fsources = input_schema
                .fields()
                .iter()
                .map(|fl| Some(fl.name().clone()))
                .collect();
            let sorted = Box::pin(stream::once(async move {
                let batches = collect_non_empty_batches(base_stream).await?;
                if batches.is_empty() {
                    return Ok(RecordBatch::new_empty(input_schema));
                }
                let schema = batches[0].schema();
                let merged = concat_batches(&schema, &batches)
                    .map_err(|e| Error::Cache(format!("concat_batches error: {e}")))?;
                sort_record_batch(&merged, &orders)
            }))
            .filter_map(|res| async move {
                match res {
                    Ok(b) if b.num_rows() == 0 => None,
                    other => Some(other),
                }
            });
            Ok((Box::pin(sorted), ncols, fsources, HashMap::new()))
        }

        Expression::Group(g) => {
            let as_select = SelectExpr {
                distinct: false,
                projections: g
                    .keys
                    .iter()
                    .cloned()
                    .chain(g.aggregates.iter().cloned())
                    .collect(),
                from: g.input.clone(),
                filter: None,
                group_by: g.keys.clone(),
                having: g.having.clone(),
                order_by: Vec::new(),
                limit: None,
                offset: 0,
            };
            execute_select_plan(&as_select, input, input_schema)
        }

        Expression::Select(s) => execute_select_plan(s, input, input_schema),

        // Standalone predicate expression -> O(1)-memory vectorized filter stream!
        predicate => {
            let ncols = input_schema.fields().len();
            let fsources = input_schema
                .fields()
                .iter()
                .map(|fl| Some(fl.name().clone()))
                .collect();
            let filtered = filter_stream_non_empty(input, predicate.clone());
            Ok((filtered, ncols, fsources, HashMap::new()))
        }
    }
}

fn expand_projection_sources(exprs: &[Expression], schema: &Schema) -> Vec<Option<String>> {
    let mut out = Vec::new();
    for e in exprs {
        if matches!(e, Expression::Wildcard) {
            for f in schema.fields() {
                out.push(Some(f.name().clone()));
            }
        } else {
            out.push(Some(e.to_sql()));
        }
    }
    out
}

fn filter_stream_non_empty(input: RecordBatchStream, predicate: Expression) -> RecordBatchStream {
    Box::pin(input.filter_map(move |item| {
        let pred = predicate.clone();
        async move {
            match item {
                Err(e) => Some(Err(e)),
                Ok(batch) => {
                    if batch.num_rows() == 0 {
                        return None;
                    }
                    match filter_record_batch(&pred, &batch) {
                        Ok(fb) if fb.num_rows() == 0 => None,
                        Ok(fb) => Some(Ok(fb)),
                        Err(e) => Some(Err(e)),
                    }
                }
            }
        }
    }))
}

fn resolve_projected_output_name(proj: &Expression, schema: &Schema) -> String {
    if let Expression::Column { name } = proj {
        if let Some(orig) = schema
            .fields()
            .iter()
            .find(|f| f.name().eq_ignore_ascii_case(name))
        {
            if let Some(unqual) = orig.metadata().get(JOIN_UNQUALIFIED_META_KEY) {
                return unqual.clone();
            }
        }
        if let Some((prefix, rest)) = name.split_once('.') {
            if !rest.is_empty()
                && crate::table::schema_ops::resolve_column_index(schema, prefix).is_none()
            {
                return rest.to_string();
            }
        }
    }
    proj.output_name()
}

fn project_batch(batch: &RecordBatch, projections: &[Expression]) -> Result<RecordBatch> {
    let schema = batch.schema();
    let mut cols: Vec<ArrayRef> = Vec::with_capacity(projections.len().max(1));
    let mut fields: Vec<Arc<Field>> = Vec::with_capacity(projections.len().max(1));
    let mut used_names: HashMap<String, usize> = HashMap::new();

    for proj in projections {
        if matches!(proj, Expression::Wildcard) {
            for (idx, f) in schema.fields().iter().enumerate() {
                cols.push(Arc::clone(batch.column(idx)));
                if let Some(unqual) = f.metadata().get(JOIN_UNQUALIFIED_META_KEY) {
                    let count = used_names.entry(unqual.clone()).or_insert(0);
                    let col_name = if *count == 0 {
                        unqual.clone()
                    } else {
                        format!("{unqual}_{count}")
                    };
                    *count += 1;
                    let mut clean_meta = f.metadata().clone();
                    clean_meta.remove(JOIN_UNQUALIFIED_META_KEY);
                    fields.push(Arc::new(
                        Field::new(&col_name, f.data_type().clone(), f.is_nullable())
                            .with_metadata(clean_meta),
                    ));
                } else {
                    let count = used_names.entry(f.name().clone()).or_insert(0);
                    *count += 1;
                    fields.push(Arc::clone(f));
                }
            }
            continue;
        }
        let arr = evaluate_scalar(proj, batch)?;
        let base_name = resolve_projected_output_name(proj, schema.as_ref());
        let count = used_names.entry(base_name.clone()).or_insert(0);
        let col_name = if *count == 0 {
            base_name
        } else {
            format!("{base_name}_{count}")
        };
        *count += 1;

        // Preserve source Arrow Field metadata when projecting an existing column directly!
        let inner = match proj {
            Expression::Alias { expr: e, .. } => e.as_ref(),
            other => other,
        };
        let mut field = if let Expression::Column { name } = inner {
            if let Some(orig) = schema
                .fields()
                .iter()
                .find(|f| f.name().eq_ignore_ascii_case(name))
            {
                let mut clean_meta = orig.metadata().clone();
                clean_meta.remove(JOIN_UNQUALIFIED_META_KEY);
                Field::new(
                    &col_name,
                    arr.data_type().clone(),
                    orig.is_nullable() || arr.null_count() > 0,
                )
                .with_metadata(clean_meta)
            } else {
                Field::new(&col_name, arr.data_type().clone(), true)
            }
        } else {
            Field::new(&col_name, arr.data_type().clone(), true)
        };
        field = proj.attach_to_field(&field);
        fields.push(Arc::new(field));
        cols.push(arr);
    }

    let out_schema = Arc::new(Schema::new_with_metadata(fields, schema.metadata().clone()));
    let mut opts = RecordBatchOptions::new();
    opts = opts.with_row_count(Some(batch.num_rows()));
    RecordBatch::try_new_with_options(out_schema, cols, &opts)
        .map_err(|e| Error::Cache(format!("project_batch RecordBatch build failed: {e}")))
}

fn project_stream_batches(
    input: RecordBatchStream,
    projections: Vec<Expression>,
) -> RecordBatchStream {
    Box::pin(input.filter_map(move |item| {
        let projs = projections.clone();
        async move {
            match item {
                Err(e) => Some(Err(e)),
                Ok(batch) => {
                    if batch.num_rows() == 0 {
                        return None;
                    }
                    Some(project_batch(&batch, &projs))
                }
            }
        }
    }))
}

/// Zero-buffering `OFFSET` + `LIMIT` stream slicer that drops `input` immediately upon reaching `limit`!
pub fn slice_stream_limit_offset(
    input: RecordBatchStream,
    offset: usize,
    limit: Option<usize>,
) -> RecordBatchStream {
    if limit == Some(0) {
        return Box::pin(stream::empty());
    }
    Box::pin(stream::unfold(
        (Some(input), offset, limit),
        |(mut opt_stream, mut rem_offset, mut rem_limit)| async move {
            let stream = opt_stream.as_mut()?;
            loop {
                if rem_limit == Some(0) {
                    return None;
                }
                let item = match stream.next().await {
                    Some(it) => it,
                    None => return None,
                };
                match item {
                    Err(e) => return Some((Err(e), (None, rem_offset, rem_limit))),
                    Ok(batch) => {
                        let n = batch.num_rows();
                        if n == 0 {
                            continue;
                        }
                        if rem_offset >= n {
                            rem_offset -= n;
                            continue;
                        }
                        let start = rem_offset;
                        rem_offset = 0;
                        let avail = n - start;
                        let take = match rem_limit {
                            Some(rem) => {
                                let t = avail.min(rem);
                                rem_limit = Some(rem - t);
                                t
                            }
                            None => avail,
                        };
                        let sliced = batch.slice(start, take);
                        // Drop upstream immediately if budget exhausted!
                        let next_stream = if rem_limit == Some(0) {
                            None
                        } else {
                            opt_stream
                        };
                        return Some((Ok(sliced), (next_stream, rem_offset, rem_limit)));
                    }
                }
            }
        },
    ))
}

fn execute_select_plan(
    select: &SelectExpr,
    input: RecordBatchStream,
    input_schema: Arc<Schema>,
) -> Result<RawPlanOutput> {
    // Chain nested `FROM (SELECT ...)` subquery if present
    let mut stream = match &select.from {
        Some(from_expr)
            if !matches!(
                from_expr.as_ref(),
                Expression::TableRef { .. } | Expression::Join(_)
            ) =>
        {
            build_raw_execution_stream(from_expr, input, Arc::clone(&input_schema))?.0
        }
        _ => input,
    };

    // Always push `WHERE` filter into O(1)-memory vectorized streaming filter first!
    if let Some(ref pred) = select.filter {
        stream = filter_stream_non_empty(stream, *pred.clone());
    }

    let has_agg = !select.group_by.is_empty()
        || select.having.is_some()
        || select.projections.iter().any(contains_aggregate_function);

    let fsources = expand_projection_sources(&select.projections, &input_schema);
    let ncols = fsources.len();

    // MODE A: Pure O(1)-memory streaming (`SELECT cols FROM t WHERE pred LIMIT n OFFSET m`)!
    if !has_agg && !select.distinct && select.order_by.is_empty() {
        let projected = project_stream_batches(stream, select.projections.clone());
        let sliced = if select.offset > 0 || select.limit.is_some() {
            slice_stream_limit_offset(projected, select.offset, select.limit)
        } else {
            projected
        };
        return Ok((sliced, ncols, fsources, HashMap::new()));
    }

    // MODE B: Bounded O(K)-memory streaming Top-K (`SELECT ... WHERE ... ORDER BY ... LIMIT K`)!
    let top_k_budget = select.limit.map(|l| l.saturating_add(select.offset));
    if !has_agg
        && !select.distinct
        && !select.order_by.is_empty()
        && matches!(top_k_budget, Some(k) if k > 0 && k <= 65_536)
    {
        let k = top_k_budget.unwrap();
        let sel_clone = select.clone();
        let top_k_stream = Box::pin(
            stream::once(async move { execute_streaming_top_k(stream, &sel_clone, k).await })
                .filter_map(|res| async move {
                    match res {
                        Ok(Some(b)) if b.num_rows() > 0 => Some(Ok(b)),
                        Ok(_) => None,
                        Err(e) => Some(Err(e)),
                    }
                }),
        );
        return Ok((top_k_stream, ncols, fsources, HashMap::new()));
    }

    // MODE C: Streaming Hash Aggregation (`GROUP BY` / `COUNT` / `SUM` / `AVG` / `MIN` / `MAX` / `HAVING`)
    // and/or `DISTINCT` + Multi-Column `ORDER BY`
    let sel_clone = select.clone();
    let agg_stream = Box::pin(
        stream::once(async move {
            if has_agg {
                execute_grouped_aggregate_select(stream, &sel_clone, &input_schema).await
            } else {
                execute_materialized_distinct_sort(stream, &sel_clone).await
            }
        })
        .filter_map(|res| async move {
            match res {
                Ok(Some(b)) if b.num_rows() > 0 => Some(Ok(b)),
                Ok(_) => None,
                Err(e) => Some(Err(e)),
            }
        }),
    );

    Ok((agg_stream, ncols, fsources, HashMap::new()))
}

/// Bounded-memory streaming Top-K executor: evaluates each incoming filtered batch, merges it with
/// the running Top-K batch using native `arrow_ord::sort::lexsort_to_indices(..., Some(k))`, and
/// truncates to `k` rows after every batch so memory stays strictly O(K)!
async fn execute_streaming_top_k(
    mut stream: RecordBatchStream,
    select: &SelectExpr,
    k: usize,
) -> Result<Option<RecordBatch>> {
    // Bind projection aliases inside `ORDER BY` (e.g. `SELECT a + b AS total ... ORDER BY total DESC`)
    let resolved_orders = resolve_order_by_aliases(&select.order_by, &select.projections);
    let mut running_best: Option<RecordBatch> = None;

    while let Some(item) = stream.next().await {
        let batch = item?;
        if batch.num_rows() == 0 {
            continue;
        }
        // Native `arrow_ord` vectorized Top-K sort keeping at most `k` rows directly!
        let candidate = sort_record_batch_with_limit(&batch, &resolved_orders, Some(k))?;
        running_best = Some(match running_best {
            None => candidate,
            Some(prev) => {
                let schema = prev.schema();
                let merged = concat_batches(&schema, &[prev, candidate])
                    .map_err(|e| Error::Cache(format!("Top-K concat error: {e}")))?;
                sort_record_batch_with_limit(&merged, &resolved_orders, Some(k))?
            }
        });
    }

    let Some(best) = running_best else {
        return Ok(None);
    };
    if select.offset >= best.num_rows() {
        return Ok(None);
    }
    let avail = best.num_rows() - select.offset;
    let take = select.limit.map_or(avail, |l| avail.min(l));
    let sliced = best.slice(select.offset, take);
    let projected = project_batch(&sliced, &select.projections)?;
    Ok(Some(projected))
}

async fn execute_materialized_distinct_sort(
    stream: RecordBatchStream,
    select: &SelectExpr,
) -> Result<Option<RecordBatch>> {
    let resolved_orders = resolve_order_by_aliases(&select.order_by, &select.projections);

    // If `ORDER BY` is present without `DISTINCT`, use hardware-adaptive `ExternalArrowSorter`
    // (automatically spilling compressed sorted runs to `DramPool` when exceeding RAM budget!).
    if !resolved_orders.is_empty() && !select.distinct {
        let top_limit = select.limit.map(|l| l.saturating_add(select.offset));
        let sorter = crate::table::parallel::ExternalArrowSorter::auto();
        let sorted_batches = sorter
            .sort_stream_to_batches(stream, &resolved_orders, top_limit)
            .await?;
        if sorted_batches.is_empty() {
            return Ok(None);
        }
        let schema = sorted_batches[0].schema();
        let ordered = concat_batches(&schema, &sorted_batches)
            .map_err(|e| Error::Cache(format!("sorted concat_batches error: {e}")))?;
        let projected = project_batch(&ordered, &select.projections)?;
        if select.offset >= projected.num_rows() {
            return Ok(None);
        }
        let avail = projected.num_rows() - select.offset;
        let take = select.limit.map_or(avail, |l| avail.min(l));
        return Ok(Some(projected.slice(select.offset, take)));
    }

    let batches = collect_non_empty_batches(stream).await?;
    if batches.is_empty() {
        return Ok(None);
    }
    let schema = batches[0].schema();
    let merged = concat_batches(&schema, &batches)
        .map_err(|e| Error::Cache(format!("concat_batches error: {e}")))?;

    let ordered = if resolved_orders.is_empty() {
        merged
    } else {
        sort_record_batch(&merged, &resolved_orders)?
    };

    let mut projected = project_batch(&ordered, &select.projections)?;
    if select.distinct {
        projected = deduplicate_record_batch(&projected)?;
    }

    if select.offset >= projected.num_rows() {
        return Ok(None);
    }
    let avail = projected.num_rows() - select.offset;
    let take = select.limit.map_or(avail, |l| avail.min(l));
    Ok(Some(projected.slice(select.offset, take)))
}

async fn collect_non_empty_batches(mut stream: RecordBatchStream) -> Result<Vec<RecordBatch>> {
    let mut out = Vec::new();
    while let Some(item) = stream.next().await {
        let b = item?;
        if b.num_rows() > 0 {
            out.push(b);
        }
    }
    Ok(out)
}

fn resolve_order_by_aliases(orders: &[SortOrder], projections: &[Expression]) -> Vec<SortOrder> {
    let mut alias_map: HashMap<String, Expression> = HashMap::new();
    for p in projections {
        if let Expression::Alias { expr: inner, alias } = p {
            alias_map.insert(alias.to_ascii_lowercase(), *inner.clone());
        }
    }
    orders
        .iter()
        .map(|o| {
            let rewritten = replace_alias_columns(&o.expr, &alias_map);
            SortOrder {
                expr: rewritten,
                ascending: o.ascending,
                nulls_first: o.nulls_first,
            }
        })
        .collect()
}

fn replace_alias_columns(expr: &Expression, alias_map: &HashMap<String, Expression>) -> Expression {
    match expr {
        Expression::Column { name } => {
            if let Some(target) = alias_map.get(&name.to_ascii_lowercase()) {
                return target.clone();
            }
            expr.clone()
        }
        Expression::Binary { left, op, right } => Expression::Binary {
            left: Box::new(replace_alias_columns(left, alias_map)),
            op: *op,
            right: Box::new(replace_alias_columns(right, alias_map)),
        },
        Expression::Unary { op, expr: inner } => Expression::Unary {
            op: *op,
            expr: Box::new(replace_alias_columns(inner, alias_map)),
        },
        Expression::Function {
            name,
            args,
            distinct,
        } => Expression::Function {
            name: name.clone(),
            args: args
                .iter()
                .map(|a| replace_alias_columns(a, alias_map))
                .collect(),
            distinct: *distinct,
        },
        Expression::Cast {
            expr: inner,
            target_type,
        } => Expression::Cast {
            expr: Box::new(replace_alias_columns(inner, alias_map)),
            target_type: target_type.clone(),
        },
        other => other.clone(),
    }
}

/// Multi-column vectorized `RecordBatch` sort supporting `ASC`/`DESC` and `NULLS FIRST`/`NULLS LAST`
/// powered by Apache Arrow's native `arrow_ord::sort::lexsort_to_indices`!
pub fn sort_record_batch(batch: &RecordBatch, orders: &[SortOrder]) -> Result<RecordBatch> {
    sort_record_batch_with_limit(batch, orders, None)
}

/// Multi-column vectorized `RecordBatch` sort with optional `limit` Top-K pushdown directly into
/// `arrow_ord::sort::lexsort_to_indices(&sort_cols, limit)` (falling back seamlessly to $O(N + K \log K)$
/// selection sort only for custom binary `VariantValue` keys).
pub fn sort_record_batch_with_limit(
    batch: &RecordBatch,
    orders: &[SortOrder],
    limit: Option<usize>,
) -> Result<RecordBatch> {
    let nrows = batch.num_rows();
    if limit == Some(0) || nrows == 0 {
        return Ok(batch.slice(0, 0));
    }
    if orders.is_empty() {
        return Ok(match limit {
            Some(k) if k < nrows => batch.slice(0, k),
            _ => batch.clone(),
        });
    }
    if nrows == 1 {
        return Ok(batch.clone());
    }

    let key_cols: Vec<ArrayRef> = orders
        .iter()
        .map(|o| evaluate_scalar(&o.expr, batch))
        .collect::<Result<_>>()?;

    let has_custom_variant_key = key_cols.iter().any(|c| array_has_yvar_magic(c.as_ref()));
    if !has_custom_variant_key {
        let sort_cols: Vec<arrow_ord::sort::SortColumn> = key_cols
            .iter()
            .zip(orders.iter())
            .map(|(col, ord)| arrow_ord::sort::SortColumn {
                values: Arc::clone(col),
                options: Some(arrow_ord::sort::SortOptions {
                    descending: !ord.ascending,
                    nulls_first: ord.nulls_first,
                }),
            })
            .collect();

        if let Ok(idx_arr) = arrow_ord::sort::lexsort_to_indices(&sort_cols, limit) {
            return take_record_batch(batch, &idx_arr)
                .map_err(|e| Error::Cache(format!("arrow_ord sort take_record_batch error: {e}")));
        }
    }

    // Fallback for custom `VariantValue` (`YVAR\x01`) or non-primitive keys
    let mut indices: Vec<u32> = (0..nrows as u32).collect();
    let cmp_fn = |&a: &u32, &b: &u32| -> Ordering {
        let ia = a as usize;
        let ib = b as usize;
        for (k_idx, ord_spec) in orders.iter().enumerate() {
            let col = key_cols[k_idx].as_ref();
            let a_null = col.is_null(ia);
            let b_null = col.is_null(ib);
            if a_null && b_null {
                continue;
            }
            if a_null {
                return if ord_spec.nulls_first {
                    Ordering::Less
                } else {
                    Ordering::Greater
                };
            }
            if b_null {
                return if ord_spec.nulls_first {
                    Ordering::Greater
                } else {
                    Ordering::Less
                };
            }
            let la = extract_literal_at(col, ia);
            let lb = extract_literal_at(col, ib);
            let cmp = compare_literals(&la, &lb).unwrap_or(Ordering::Equal);
            if cmp != Ordering::Equal {
                return if ord_spec.ascending {
                    cmp
                } else {
                    cmp.reverse()
                };
            }
        }
        Ordering::Equal
    };

    if let Some(k) = limit {
        if k < indices.len() {
            indices.select_nth_unstable_by(k, cmp_fn);
            indices.truncate(k);
        }
    }
    indices.sort_by(cmp_fn);

    let idx_arr = UInt32Array::from(indices);
    take_record_batch(batch, &idx_arr)
        .map_err(|e| Error::Cache(format!("sort take_record_batch error: {e}")))
}

fn deduplicate_record_batch(batch: &RecordBatch) -> Result<RecordBatch> {
    let nrows = batch.num_rows();
    if nrows <= 1 {
        return Ok(batch.clone());
    }
    let ncols = batch.num_columns();
    let mut seen: HashSet<Vec<String>> = HashSet::with_capacity(nrows);
    let mut keep: Vec<u32> = Vec::with_capacity(nrows);

    for r in 0..nrows {
        let key: Vec<String> = (0..ncols)
            .map(|c| extract_literal_at(batch.column(c).as_ref(), r).to_sql())
            .collect();
        if seen.insert(key) {
            keep.push(r as u32);
        }
    }
    if keep.len() == nrows {
        return Ok(batch.clone());
    }
    take_record_batch(batch, &UInt32Array::from(keep))
        .map_err(|e| Error::Cache(format!("DISTINCT take_record_batch error: {e}")))
}

// =============================================================================
// 5. Streaming Hash Aggregator (`GROUP BY`, `COUNT`, `SUM`, `AVG`, `MIN`, `MAX`, `HAVING`)
// =============================================================================

#[derive(Debug, Clone)]
enum AggKind {
    CountStar,
    Count { distinct: bool },
    Sum { distinct: bool },
    Avg { distinct: bool },
    Min,
    Max,
}

#[derive(Debug, Clone)]
struct AggSpec {
    col_alias: String,
    kind: AggKind,
    arg_expr: Option<Expression>,
}

#[derive(Debug, Clone)]
struct AggAccumulator {
    count: i64,
    sum_f64: f64,
    sum_i64: Option<i64>,
    saw_float: bool,
    has_value: bool,
    min_val: Option<LiteralValue>,
    max_val: Option<LiteralValue>,
    distinct_set: Option<HashSet<String>>,
}

impl AggAccumulator {
    fn new(distinct: bool) -> Self {
        Self {
            count: 0,
            sum_f64: 0.0,
            sum_i64: Some(0),
            saw_float: false,
            has_value: false,
            min_val: None,
            max_val: None,
            distinct_set: distinct.then(HashSet::new),
        }
    }

    fn update_count_star(&mut self) {
        self.count += 1;
        self.has_value = true;
    }

    fn update_value(&mut self, val: LiteralValue, kind: &AggKind) {
        if val.is_null() {
            return;
        }
        if let Some(ref mut set) = self.distinct_set {
            if !set.insert(val.to_sql()) {
                return;
            }
        }
        self.count += 1;
        self.has_value = true;

        match kind {
            AggKind::CountStar | AggKind::Count { .. } => {}
            AggKind::Sum { .. } | AggKind::Avg { .. } => {
                if matches!(val, LiteralValue::Float64(_)) {
                    self.saw_float = true;
                }
                if let Some(i) = val.as_i64() {
                    if !self.saw_float {
                        self.sum_i64 = self.sum_i64.and_then(|cur| cur.checked_add(i));
                    }
                } else {
                    self.saw_float = true;
                }
                if let Some(f) = val.as_f64() {
                    self.sum_f64 += f;
                }
            }
            AggKind::Min => {
                self.min_val = Some(match self.min_val.take() {
                    Some(cur) => {
                        if compare_literals(&val, &cur)
                            .map(|o| o.is_lt())
                            .unwrap_or(false)
                        {
                            val
                        } else {
                            cur
                        }
                    }
                    None => val,
                });
            }
            AggKind::Max => {
                self.max_val = Some(match self.max_val.take() {
                    Some(cur) => {
                        if compare_literals(&val, &cur)
                            .map(|o| o.is_gt())
                            .unwrap_or(false)
                        {
                            val
                        } else {
                            cur
                        }
                    }
                    None => val,
                });
            }
        }
    }

    #[inline]
    fn update_f64_fast(&mut self, v: f64, kind: &AggKind) {
        if let Some(ref mut set) = self.distinct_set {
            if !set.insert(v.to_string()) {
                return;
            }
        }
        self.count += 1;
        self.has_value = true;
        match kind {
            AggKind::CountStar | AggKind::Count { .. } => {}
            AggKind::Sum { .. } | AggKind::Avg { .. } => {
                self.saw_float = true;
                if v.is_finite() {
                    self.sum_f64 += v;
                }
            }
            AggKind::Min => {
                if v.is_finite() {
                    let take = match &self.min_val {
                        Some(LiteralValue::Float64(cur)) => v < *cur,
                        None => true,
                        Some(other) => compare_literals(&LiteralValue::Float64(v), other)
                            .is_some_and(|o| o.is_lt()),
                    };
                    if take {
                        self.min_val = Some(LiteralValue::Float64(v));
                    }
                }
            }
            AggKind::Max => {
                if v.is_finite() {
                    let take = match &self.max_val {
                        Some(LiteralValue::Float64(cur)) => v > *cur,
                        None => true,
                        Some(other) => compare_literals(&LiteralValue::Float64(v), other)
                            .is_some_and(|o| o.is_gt()),
                    };
                    if take {
                        self.max_val = Some(LiteralValue::Float64(v));
                    }
                }
            }
        }
    }

    #[inline]
    fn update_i64_fast(&mut self, v: i64, is_ts_ns: bool, kind: &AggKind) {
        if let Some(ref mut set) = self.distinct_set {
            if !set.insert(v.to_string()) {
                return;
            }
        }
        self.count += 1;
        self.has_value = true;
        match kind {
            AggKind::CountStar | AggKind::Count { .. } => {}
            AggKind::Sum { .. } | AggKind::Avg { .. } => {
                if !self.saw_float {
                    self.sum_i64 = self.sum_i64.and_then(|cur| cur.checked_add(v));
                }
                self.sum_f64 += v as f64;
            }
            AggKind::Min => {
                let wrap = if is_ts_ns {
                    LiteralValue::TimestampNs(v)
                } else {
                    LiteralValue::Int64(v)
                };
                let take = match &self.min_val {
                    Some(LiteralValue::Int64(cur) | LiteralValue::TimestampNs(cur)) => v < *cur,
                    None => true,
                    Some(other) => compare_literals(&wrap, other).is_some_and(|o| o.is_lt()),
                };
                if take {
                    self.min_val = Some(wrap);
                }
            }
            AggKind::Max => {
                let wrap = if is_ts_ns {
                    LiteralValue::TimestampNs(v)
                } else {
                    LiteralValue::Int64(v)
                };
                let take = match &self.max_val {
                    Some(LiteralValue::Int64(cur) | LiteralValue::TimestampNs(cur)) => v > *cur,
                    None => true,
                    Some(other) => compare_literals(&wrap, other).is_some_and(|o| o.is_gt()),
                };
                if take {
                    self.max_val = Some(wrap);
                }
            }
        }
    }

    fn update_batch_global(&mut self, arr_opt: Option<&dyn Array>, nrows: usize, kind: &AggKind) {
        if self.distinct_set.is_some() {
            if let Some(arr) = arr_opt {
                for r in 0..nrows {
                    self.update_value(extract_literal_at(arr, r), kind);
                }
            }
            return;
        }
        match kind {
            AggKind::CountStar => {
                self.count += nrows as i64;
                self.has_value = true;
            }
            AggKind::Count { .. } => {
                if let Some(arr) = arr_opt {
                    let non_null = nrows.saturating_sub(arr.null_count());
                    if non_null > 0 {
                        self.count += non_null as i64;
                        self.has_value = true;
                    }
                }
            }
            AggKind::Min => {
                if let Some(arr) = arr_opt {
                    if let Some((bmin, _)) = array_min_max_literal(arr) {
                        self.update_value(bmin, kind);
                    }
                }
            }
            AggKind::Max => {
                if let Some(arr) = arr_opt {
                    if let Some((_, bmax)) = array_min_max_literal(arr) {
                        self.update_value(bmax, kind);
                    }
                }
            }
            AggKind::Sum { .. } | AggKind::Avg { .. } => {
                let Some(arr) = arr_opt else {
                    return;
                };
                let nulls = arr.null_count();
                let non_null = nrows.saturating_sub(nulls);
                if non_null == 0 {
                    return;
                }
                if let Some(a) = arr.as_any().downcast_ref::<Float64Array>() {
                    self.saw_float = true;
                    self.has_value = true;
                    self.count += non_null as i64;
                    if nulls == 0 {
                        for &v in a.values().iter() {
                            if v.is_finite() {
                                self.sum_f64 += v;
                            }
                        }
                    } else {
                        for (i, &v) in a.values().iter().enumerate() {
                            if !a.is_null(i) && v.is_finite() {
                                self.sum_f64 += v;
                            }
                        }
                    }
                } else if let Some(a) = arr.as_any().downcast_ref::<Float32Array>() {
                    self.saw_float = true;
                    self.has_value = true;
                    self.count += non_null as i64;
                    if nulls == 0 {
                        for &v in a.values().iter() {
                            let fv = v as f64;
                            if fv.is_finite() {
                                self.sum_f64 += fv;
                            }
                        }
                    } else {
                        for (i, &v) in a.values().iter().enumerate() {
                            let fv = v as f64;
                            if !a.is_null(i) && fv.is_finite() {
                                self.sum_f64 += fv;
                            }
                        }
                    }
                } else if let Some(a) = arr.as_any().downcast_ref::<Int64Array>() {
                    self.has_value = true;
                    self.count += non_null as i64;
                    for (i, &v) in a.values().iter().enumerate() {
                        if nulls == 0 || !a.is_null(i) {
                            if !self.saw_float {
                                self.sum_i64 = self.sum_i64.and_then(|c| c.checked_add(v));
                            }
                            self.sum_f64 += v as f64;
                        }
                    }
                } else {
                    for r in 0..nrows {
                        self.update_value(extract_literal_at(arr, r), kind);
                    }
                }
            }
        }
    }

    fn finalize(&self, kind: &AggKind) -> LiteralValue {
        match kind {
            AggKind::CountStar | AggKind::Count { .. } => LiteralValue::Int64(self.count),
            AggKind::Sum { .. } => {
                if !self.has_value {
                    LiteralValue::Null
                } else if !self.saw_float {
                    if let Some(si) = self.sum_i64 {
                        LiteralValue::Int64(si)
                    } else {
                        LiteralValue::Float64(self.sum_f64)
                    }
                } else {
                    LiteralValue::Float64(self.sum_f64)
                }
            }
            AggKind::Avg { .. } => {
                if self.count == 0 {
                    LiteralValue::Null
                } else {
                    LiteralValue::Float64(self.sum_f64 / (self.count as f64))
                }
            }
            AggKind::Min => self.min_val.clone().unwrap_or(LiteralValue::Null),
            AggKind::Max => self.max_val.clone().unwrap_or(LiteralValue::Null),
        }
    }
}

enum TypedAggCol<'a> {
    None,
    Float64(&'a Float64Array),
    Float32(&'a Float32Array),
    Int64(&'a Int64Array),
    Int32(&'a Int32Array),
    UInt32(&'a UInt32Array),
    UInt8(&'a UInt8Array),
    TsNs(&'a TimestampNanosecondArray),
    Generic(&'a dyn Array),
}

impl<'a> TypedAggCol<'a> {
    fn from_opt(opt: Option<&'a ArrayRef>) -> Self {
        let Some(arr) = opt else {
            return Self::None;
        };
        let any = arr.as_any();
        if let Some(a) = any.downcast_ref::<Float64Array>() {
            Self::Float64(a)
        } else if let Some(a) = any.downcast_ref::<Float32Array>() {
            Self::Float32(a)
        } else if let Some(a) = any.downcast_ref::<Int64Array>() {
            Self::Int64(a)
        } else if let Some(a) = any.downcast_ref::<Int32Array>() {
            Self::Int32(a)
        } else if let Some(a) = any.downcast_ref::<UInt32Array>() {
            Self::UInt32(a)
        } else if let Some(a) = any.downcast_ref::<UInt8Array>() {
            Self::UInt8(a)
        } else if let Some(a) = any.downcast_ref::<TimestampNanosecondArray>() {
            Self::TsNs(a)
        } else {
            Self::Generic(arr.as_ref())
        }
    }

    #[inline]
    fn update_row(&self, acc: &mut AggAccumulator, row: usize, kind: &AggKind) {
        if matches!(kind, AggKind::CountStar) {
            acc.update_count_star();
            return;
        }
        match *self {
            Self::None => {}
            Self::Float64(a) => {
                if !a.is_null(row) {
                    acc.update_f64_fast(a.value(row), kind);
                }
            }
            Self::Float32(a) => {
                if !a.is_null(row) {
                    acc.update_f64_fast(a.value(row) as f64, kind);
                }
            }
            Self::Int64(a) => {
                if !a.is_null(row) {
                    acc.update_i64_fast(a.value(row), false, kind);
                }
            }
            Self::Int32(a) => {
                if !a.is_null(row) {
                    acc.update_i64_fast(a.value(row) as i64, false, kind);
                }
            }
            Self::UInt32(a) => {
                if !a.is_null(row) {
                    acc.update_i64_fast(a.value(row) as i64, false, kind);
                }
            }
            Self::UInt8(a) => {
                if !a.is_null(row) {
                    acc.update_i64_fast(a.value(row) as i64, false, kind);
                }
            }
            Self::TsNs(a) => {
                if !a.is_null(row) {
                    acc.update_i64_fast(a.value(row), true, kind);
                }
            }
            Self::Generic(c) => {
                acc.update_value(extract_literal_at(c, row), kind);
            }
        }
    }
}

fn append_group_key_sig(buf: &mut String, col: &dyn Array, row: usize) {
    use std::fmt::Write as _;
    if col.is_null(row) {
        buf.push_str("\x00NULL");
        return;
    }
    let any = col.as_any();
    if let Some(a) = any.downcast_ref::<StringArray>() {
        buf.push('S');
        buf.push_str(a.value(row));
    } else if let Some(a) = any.downcast_ref::<Int64Array>() {
        let _ = write!(buf, "I{}", a.value(row));
    } else if let Some(a) = any.downcast_ref::<Int32Array>() {
        let _ = write!(buf, "I{}", a.value(row));
    } else if let Some(a) = any.downcast_ref::<UInt8Array>() {
        let _ = write!(buf, "U{}", a.value(row));
    } else if let Some(a) = any.downcast_ref::<UInt32Array>() {
        let _ = write!(buf, "U{}", a.value(row));
    } else if let Some(a) = any.downcast_ref::<UInt64Array>() {
        let _ = write!(buf, "U{}", a.value(row));
    } else if let Some(a) = any.downcast_ref::<BooleanArray>() {
        buf.push(if a.value(row) { 'T' } else { 'F' });
    } else {
        buf.push_str(&extract_literal_at(col, row).to_sql());
    }
}

async fn execute_grouped_aggregate_select(
    mut stream: RecordBatchStream,
    select: &SelectExpr,
    input_schema: &Arc<Schema>,
) -> Result<Option<RecordBatch>> {
    // Expand projection aliases (`SELECT category AS cat, COUNT(*) AS cnt ... GROUP BY cat HAVING cnt > 1 ORDER BY cnt DESC`)
    let mut proj_alias_map: HashMap<String, Expression> = HashMap::new();
    for p in &select.projections {
        if let Expression::Alias { expr: inner, alias } = p {
            proj_alias_map.insert(alias.to_ascii_lowercase(), *inner.clone());
        }
    }

    let group_keys: Vec<Expression> = select
        .group_by
        .iter()
        .map(|g| replace_alias_columns(g, &proj_alias_map))
        .collect();

    let mut agg_specs: Vec<AggSpec> = Vec::new();
    let mut key_col_names: Vec<String> = Vec::with_capacity(group_keys.len());
    for (idx, gk) in group_keys.iter().enumerate() {
        match gk {
            Expression::Column { name } => key_col_names.push(name.clone()),
            _ => key_col_names.push(format!("__group_key_{idx}")),
        }
    }

    let rewritten_projs: Vec<Expression> = select
        .projections
        .iter()
        .map(|p| rewrite_expr_aggregates(p, &group_keys, &key_col_names, &mut agg_specs))
        .collect::<Result<_>>()?;

    let rewritten_having = match &select.having {
        Some(h) => {
            let expanded = replace_alias_columns(h, &proj_alias_map);
            Some(rewrite_expr_aggregates(
                &expanded,
                &group_keys,
                &key_col_names,
                &mut agg_specs,
            )?)
        }
        None => None,
    };

    let rewritten_orders: Vec<SortOrder> = select
        .order_by
        .iter()
        .map(|o| {
            let expanded = replace_alias_columns(&o.expr, &proj_alias_map);
            let expr =
                rewrite_expr_aggregates(&expanded, &group_keys, &key_col_names, &mut agg_specs)?;
            Ok(SortOrder {
                expr,
                ascending: o.ascending,
                nulls_first: o.nulls_first,
            })
        })
        .collect::<Result<_>>()?;

    // O(1) Streaming Hash Table preserving deterministic insertion-ordered groups (`Vec`s indexed by `0..num_groups`)!
    let mut group_index: HashMap<String, usize> = HashMap::new();
    let mut single_str_index: HashMap<String, usize> = HashMap::new();
    let mut single_str_null_idx: Option<usize> = None;
    let mut sig_buf = String::with_capacity(64);
    let mut group_key_vals: Vec<Vec<LiteralValue>> = Vec::new();
    let mut group_accs: Vec<Vec<AggAccumulator>> = Vec::new();
    let mut key_types: Vec<Option<DataType>> = vec![None; group_keys.len()];

    let make_fresh_accs = |specs: &[AggSpec]| -> Vec<AggAccumulator> {
        specs
            .iter()
            .map(|s| {
                let is_dist = matches!(
                    s.kind,
                    AggKind::Count { distinct: true }
                        | AggKind::Sum { distinct: true }
                        | AggKind::Avg { distinct: true }
                );
                AggAccumulator::new(is_dist)
            })
            .collect()
    };

    // For global aggregation (`SELECT COUNT(*) FROM t` with NO `GROUP BY`), always initialize 1 group
    // even if the table/filter produces 0 rows (standard SQL semantics: `COUNT(*) == 0`, `SUM(x) == NULL`)!
    if group_keys.is_empty() {
        group_key_vals.push(Vec::new());
        group_accs.push(make_fresh_accs(&agg_specs));
    }

    while let Some(item) = stream.next().await {
        let batch = item?;
        let nrows = batch.num_rows();
        if nrows == 0 {
            continue;
        }

        let agg_arg_arrays: Vec<Option<ArrayRef>> = agg_specs
            .iter()
            .map(|spec| match &spec.arg_expr {
                Some(e) => evaluate_scalar(e, &batch).map(Some),
                None => Ok(None),
            })
            .collect::<Result<_>>()?;

        // FAST PATH 1: Vectorized O(1) / Contiguous-Slice Global Aggregation (`group_keys.is_empty()`)!
        if group_keys.is_empty() {
            let accs = &mut group_accs[0];
            for (a_i, spec) in agg_specs.iter().enumerate() {
                accs[a_i].update_batch_global(
                    agg_arg_arrays[a_i].as_deref(),
                    nrows,
                    &spec.kind,
                );
            }
            continue;
        }

        let key_arrays: Vec<ArrayRef> = group_keys
            .iter()
            .map(|k| evaluate_scalar(k, &batch))
            .collect::<Result<_>>()?;
        for (k_i, ka) in key_arrays.iter().enumerate() {
            if key_types[k_i].is_none() && !matches!(ka.data_type(), DataType::Null) {
                key_types[k_i] = Some(ka.data_type().clone());
            }
        }

        let typed_aggs: Vec<TypedAggCol<'_>> = agg_arg_arrays
            .iter()
            .map(|opt| TypedAggCol::from_opt(opt.as_ref()))
            .collect();

        // FAST PATH 2: Single `Utf8` column `GROUP BY` — zero `String` allocations per row via `&str` lookup!
        if key_arrays.len() == 1 {
            if let Some(sa) = key_arrays[0].as_any().downcast_ref::<StringArray>() {
                let has_nulls = sa.null_count() > 0;
                for r in 0..nrows {
                    let g_idx = if has_nulls && sa.is_null(r) {
                        match single_str_null_idx {
                            Some(idx) => idx,
                            None => {
                                let idx = group_key_vals.len();
                                group_key_vals.push(vec![LiteralValue::Null]);
                                group_accs.push(make_fresh_accs(&agg_specs));
                                single_str_null_idx = Some(idx);
                                idx
                            }
                        }
                    } else {
                        let s = sa.value(r);
                        if let Some(&existing) = single_str_index.get(s) {
                            existing
                        } else {
                            let idx = group_key_vals.len();
                            let owned = s.to_string();
                            group_key_vals.push(vec![LiteralValue::Utf8(owned.clone())]);
                            group_accs.push(make_fresh_accs(&agg_specs));
                            single_str_index.insert(owned, idx);
                            idx
                        }
                    };

                    let accs = &mut group_accs[g_idx];
                    for (a_i, spec) in agg_specs.iter().enumerate() {
                        typed_aggs[a_i].update_row(&mut accs[a_i], r, &spec.kind);
                    }
                }
                continue;
            }
        }

        // GENERAL PATH: Multi-column / arbitrary-type `GROUP BY` reusing `sig_buf` (0 allocations on group hits!)
        for r in 0..nrows {
            sig_buf.clear();
            for ka in &key_arrays {
                append_group_key_sig(&mut sig_buf, ka.as_ref(), r);
                sig_buf.push('\x1F');
            }
            let g_idx = if let Some(&existing) = group_index.get(&sig_buf) {
                existing
            } else {
                let idx = group_key_vals.len();
                let kv: Vec<LiteralValue> = key_arrays
                    .iter()
                    .map(|ka| extract_literal_at(ka.as_ref(), r))
                    .collect();
                group_key_vals.push(kv);
                group_accs.push(make_fresh_accs(&agg_specs));
                group_index.insert(sig_buf.clone(), idx);
                idx
            };

            let accs = &mut group_accs[g_idx];
            for (a_i, spec) in agg_specs.iter().enumerate() {
                typed_aggs[a_i].update_row(&mut accs[a_i], r, &spec.kind);
            }
        }
    }

    if group_accs.is_empty() {
        return Ok(None);
    }

    // Build intermediate aggregated `RecordBatch` (keys + `__agg_0..__agg_M`)
    let num_groups = group_accs.len();
    let mut inter_fields: Vec<Arc<Field>> = Vec::with_capacity(group_keys.len() + agg_specs.len());
    let mut inter_cols: Vec<ArrayRef> = Vec::with_capacity(group_keys.len() + agg_specs.len());

    for (k_i, col_name) in key_col_names.iter().enumerate() {
        let orig_field = input_schema
            .fields()
            .iter()
            .find(|f| f.name().eq_ignore_ascii_case(col_name));
        let dt = key_types[k_i].clone().unwrap_or_else(|| {
            orig_field
                .map(|f| f.data_type().clone())
                .unwrap_or(DataType::Utf8)
        });
        let col_lits: Vec<LiteralValue> = group_key_vals
            .iter()
            .map(|kv| kv[k_i].clone())
            .collect();
        let arr = literals_to_typed_array(&col_lits, &dt)?;
        let mut fld = Field::new(col_name, arr.data_type().clone(), true);
        if let Some(of) = orig_field {
            fld = fld.with_metadata(of.metadata().clone());
        }
        inter_fields.push(Arc::new(fld));
        inter_cols.push(arr);
    }

    for (a_i, spec) in agg_specs.iter().enumerate() {
        let lits: Vec<LiteralValue> = group_accs
            .iter()
            .map(|accs| accs[a_i].finalize(&spec.kind))
            .collect();
        let dt = infer_datatype_from_literals(&lits, &spec.kind);
        let arr = literals_to_typed_array(&lits, &dt)?;
        inter_fields.push(Arc::new(Field::new(
            &spec.col_alias,
            arr.data_type().clone(),
            true,
        )));
        inter_cols.push(arr);
    }

    let inter_schema = Arc::new(Schema::new(inter_fields));
    let mut opts = RecordBatchOptions::new();
    opts = opts.with_row_count(Some(num_groups));
    let mut agg_batch = RecordBatch::try_new_with_options(inter_schema, inter_cols, &opts)
        .map_err(|e| Error::Cache(format!("aggregated batch build failed: {e}")))?;

    // Apply `HAVING` filter
    if let Some(ref having_pred) = rewritten_having {
        agg_batch = filter_record_batch(having_pred, &agg_batch)?;
        if agg_batch.num_rows() == 0 {
            return Ok(None);
        }
    }

    // Apply `ORDER BY`
    if !rewritten_orders.is_empty() {
        agg_batch = sort_record_batch(&agg_batch, &rewritten_orders)?;
    }

    // Apply final `SELECT` projections (preserving original output names & SQL expression metadata!)
    let mut final_batch = project_batch(&agg_batch, &rewritten_projs)?;

    // Restore original `yggdryl.expr.source` field metadata from `select.projections`
    let restored_fields: Vec<Arc<Field>> = final_batch
        .schema()
        .fields()
        .iter()
        .enumerate()
        .map(|(idx, f)| {
            if let Some(orig_proj) = select.projections.get(idx) {
                Arc::new(orig_proj.attach_to_field(f.as_ref()))
            } else {
                Arc::clone(f)
            }
        })
        .collect();
    let restored_schema = Arc::new(Schema::new_with_metadata(
        restored_fields,
        final_batch.schema().metadata().clone(),
    ));
    let mut fopts = RecordBatchOptions::new();
    fopts = fopts.with_row_count(Some(final_batch.num_rows()));
    final_batch = RecordBatch::try_new_with_options(
        restored_schema,
        final_batch.columns().to_vec(),
        &fopts,
    )
    .map_err(|e| Error::Cache(format!("final agg schema attach failed: {e}")))?;

    if select.distinct {
        final_batch = deduplicate_record_batch(&final_batch)?;
    }

    if select.offset >= final_batch.num_rows() {
        return Ok(None);
    }
    let avail = final_batch.num_rows() - select.offset;
    let take = select.limit.map_or(avail, |l| avail.min(l));
    Ok(Some(final_batch.slice(select.offset, take)))
}

fn infer_datatype_from_literals(lits: &[LiteralValue], kind: &AggKind) -> DataType {
    match kind {
        AggKind::CountStar | AggKind::Count { .. } => DataType::Int64,
        AggKind::Avg { .. } => DataType::Float64,
        _ => {
            for l in lits {
                match l {
                    LiteralValue::Null => continue,
                    LiteralValue::Bool(_) => return DataType::Boolean,
                    LiteralValue::Int64(_) => return DataType::Int64,
                    LiteralValue::UInt64(_) => return DataType::UInt64,
                    LiteralValue::Float64(_) => return DataType::Float64,
                    LiteralValue::TimestampNs(_) => {
                        return DataType::Timestamp(TimeUnit::Nanosecond, Some("UTC".into()));
                    }
                    LiteralValue::Utf8(_) => return DataType::Utf8,
                }
            }
            DataType::Float64
        }
    }
}

fn rewrite_expr_aggregates(
    expr: &Expression,
    group_keys: &[Expression],
    key_col_names: &[String],
    agg_specs: &mut Vec<AggSpec>,
) -> Result<Expression> {
    // Check if `expr` itself matches a non-column `GROUP BY` key expression (e.g. `GROUP BY HOUR_BUCKET(created_at_ns)`)
    if !matches!(expr, Expression::Alias { .. }) {
        for (idx, gk) in group_keys.iter().enumerate() {
            if expr == gk {
                return Ok(Expression::col(key_col_names[idx].clone()));
            }
        }
    }

    match expr {
        Expression::Alias { expr: inner, alias } => Ok(Expression::Alias {
            expr: Box::new(rewrite_expr_aggregates(
                inner,
                group_keys,
                key_col_names,
                agg_specs,
            )?),
            alias: alias.clone(),
        }),
        Expression::Function {
            name,
            args,
            distinct,
        } if is_aggregate_function_name(name) => {
            let upper = name.to_ascii_uppercase();
            let (kind, arg_expr) = match upper.as_str() {
                "COUNT" => {
                    if args.is_empty() || matches!(args.first(), Some(Expression::Wildcard)) {
                        (AggKind::CountStar, None)
                    } else {
                        (
                            AggKind::Count {
                                distinct: *distinct,
                            },
                            Some(args[0].clone()),
                        )
                    }
                }
                "SUM" => {
                    check_arg_count("SUM", args, 1)?;
                    (
                        AggKind::Sum {
                            distinct: *distinct,
                        },
                        Some(args[0].clone()),
                    )
                }
                "AVG" | "MEAN" => {
                    check_arg_count(&upper, args, 1)?;
                    (
                        AggKind::Avg {
                            distinct: *distinct,
                        },
                        Some(args[0].clone()),
                    )
                }
                "MIN" => {
                    check_arg_count("MIN", args, 1)?;
                    (AggKind::Min, Some(args[0].clone()))
                }
                "MAX" => {
                    check_arg_count("MAX", args, 1)?;
                    (AggKind::Max, Some(args[0].clone()))
                }
                _ => unreachable!(),
            };

            let col_alias = format!("__agg_{}", agg_specs.len());
            // Keep clean default output name if unaliased (`COUNT(*)` -> `count_star`)
            let default_alias = expr.output_name();
            agg_specs.push(AggSpec {
                col_alias: col_alias.clone(),
                kind,
                arg_expr,
            });
            Ok(Expression::col(col_alias).alias(default_alias))
        }
        Expression::Function {
            name,
            args,
            distinct,
        } => {
            // Unwrap inner aggregate aliases when nested inside a scalar function (`ROUND(AVG(x), 2)`)
            let rewritten_args: Vec<Expression> = args
                .iter()
                .map(|a| {
                    let r = rewrite_expr_aggregates(a, group_keys, key_col_names, agg_specs)?;
                    Ok(match r {
                        Expression::Alias { expr: inner, .. } => *inner,
                        other => other,
                    })
                })
                .collect::<Result<_>>()?;
            Ok(Expression::Function {
                name: name.clone(),
                args: rewritten_args,
                distinct: *distinct,
            })
        }
        Expression::Binary { left, op, right } => {
            let rl = match rewrite_expr_aggregates(left, group_keys, key_col_names, agg_specs)? {
                Expression::Alias { expr: inner, .. } => *inner,
                other => other,
            };
            let rr = match rewrite_expr_aggregates(right, group_keys, key_col_names, agg_specs)? {
                Expression::Alias { expr: inner, .. } => *inner,
                other => other,
            };
            Ok(Expression::Binary {
                left: Box::new(rl),
                op: *op,
                right: Box::new(rr),
            })
        }
        Expression::Unary { op, expr: inner } => {
            let ri = match rewrite_expr_aggregates(inner, group_keys, key_col_names, agg_specs)? {
                Expression::Alias { expr: e, .. } => *e,
                other => other,
            };
            Ok(Expression::Unary {
                op: *op,
                expr: Box::new(ri),
            })
        }
        Expression::Cast {
            expr: inner,
            target_type,
        } => {
            let ri = match rewrite_expr_aggregates(inner, group_keys, key_col_names, agg_specs)? {
                Expression::Alias { expr: e, .. } => *e,
                other => other,
            };
            Ok(Expression::Cast {
                expr: Box::new(ri),
                target_type: target_type.clone(),
            })
        }
        other => Ok(other.clone()),
    }
}

// =============================================================================
// 6. Portable URI-Native SQL (`SELECT` / `JOIN`) & DML (`WRITE INTO` / `MERGE INTO`) Executor
// =============================================================================

/// Executes any URI-native SQL `SELECT` (including multi-URI `JOIN`s across arbitrary formats &
/// compression codecs), `WRITE INTO`, `INSERT [OVERWRITE] INTO`, `CREATE [OR REPLACE] TABLE ... AS SELECT`,
/// `COPY ... TO`, or `MERGE INTO` statement asynchronously.
///
/// Portable across both native and `wasm32-wasip1` targets (and on native targets automatically
/// delegates advanced DuckDB-only analytical syntax such as `WITH`, `OVER (...)`, `QUALIFY`, `PIVOT`,
/// or `UNION` to [`crate::duckdb_ext::YggdrylDuckDb::execute_sql_smart`]).
pub async fn execute_uri_sql(sql: &str) -> Result<SqlDmlOutcome> {
    let parsed = match Expression::parse_sql(sql) {
        Ok(expr) => expr,
        Err(_parse_err) => {
            #[cfg(not(target_arch = "wasm32"))]
            {
                return crate::duckdb_ext::YggdrylDuckDb::global()?
                    .execute_sql_smart(sql)
                    .await;
            }
            #[cfg(target_arch = "wasm32")]
            {
                return Err(_parse_err);
            }
        }
    };

    match parsed {
        Expression::Select(sel) => {
            #[cfg(not(target_arch = "wasm32"))]
            {
                if raw_sql_requires_duckdb_analytics(sql) {
                    return crate::duckdb_ext::YggdrylDuckDb::global()?
                        .execute_sql_smart(sql)
                        .await;
                }
            }
            let batches = execute_portable_select(&sel).await?;
            Ok(SqlDmlOutcome::from_query_batches(batches))
        }
        Expression::WriteInto(w) => {
            let source_batches =
                evaluate_dml_query_batches(&w.query, w.raw_query_sql.as_deref()).await?;
            apply_write_into_batches(&w, source_batches).await
        }
        Expression::MergeInto(m) => {
            let source_batches = match &m.source {
                MergeSource::Uri { uri } => {
                    use crate::table::{BaseTable, Table, TableReadOptions};
                    let tbl = Table::open(uri.as_str()).await?;
                    let mut b = tbl.read_batches(&TableReadOptions::default()).await?;
                    if b.is_empty() {
                        if let Ok(sch) = tbl.schema().await {
                            if !sch.fields().is_empty() {
                                b.push(RecordBatch::new_empty(sch));
                            }
                        }
                    }
                    b
                }
                MergeSource::Query {
                    query,
                    raw_query_sql,
                } => evaluate_dml_query_batches(query, raw_query_sql.as_deref()).await?,
            };
            apply_merge_into_batches(&m, source_batches).await
        }
        Expression::View(v) => {
            if let Expression::Select(sel) = *v.query {
                let batches = execute_portable_select(&sel).await?;
                Ok(SqlDmlOutcome::from_query_batches(batches))
            } else {
                Err(Error::Config(
                    "CREATE VIEW query must be a SELECT statement".to_string(),
                ))
            }
        }
        other => Err(Error::Config(format!(
            "execute_uri_sql expected SELECT, WRITE INTO, INSERT INTO, COPY, CREATE TABLE AS, or MERGE INTO; got '{}'",
            other.expr_kind()
        ))),
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn raw_sql_requires_duckdb_analytics(sql: &str) -> bool {
    let upper = sql.to_ascii_uppercase();
    for kw in [
        "WITH ",
        " OVER(",
        " OVER (",
        " WINDOW ",
        " QUALIFY ",
        " PIVOT ",
        " UNPIVOT ",
        " UNION ",
        " INTERSECT ",
        " EXCEPT ",
    ] {
        if upper.contains(kw) {
            return true;
        }
    }
    false
}

async fn evaluate_dml_query_batches(
    query: &Expression,
    raw_query_sql: Option<&str>,
) -> Result<Vec<RecordBatch>> {
    #[cfg(target_arch = "wasm32")]
    let _ = raw_query_sql;
    if let Expression::Select(sel) = query {
        let is_placeholder_empty = sel.projections.is_empty() && sel.from.is_none();
        if !is_placeholder_empty {
            #[cfg(not(target_arch = "wasm32"))]
            if let Some(raw) = raw_query_sql {
                if raw_sql_requires_duckdb_analytics(raw) {
                    return crate::duckdb_ext::YggdrylDuckDb::global()?.query_arrow_batches(raw);
                }
            }
            return execute_portable_select(sel).await;
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(raw) = raw_query_sql {
        return crate::duckdb_ext::YggdrylDuckDb::global()?.query_arrow_batches(raw);
    }
    Err(Error::Config(
        "unsupported DML subquery on target without DuckDB analytical engine".to_string(),
    ))
}

/// Shared storage writer for `WRITE INTO`, `INSERT [OVERWRITE] INTO`, `CREATE [OR REPLACE] TABLE ... AS SELECT`, and `COPY ... TO`.
pub async fn apply_write_into_batches(
    write_expr: &WriteIntoExpr,
    batches: Vec<RecordBatch>,
) -> Result<SqlDmlOutcome> {
    use crate::table::{BaseTable, Table, TableWriteOptions};

    let tbl = Table::open(write_expr.target_uri.as_str()).await?;
    let mut opts = TableWriteOptions {
        mode: write_expr.mode,
        by: write_expr.by.clone(),
        ..Default::default()
    };
    if write_expr.target_uri.contains('#') || write_expr.target_uri.contains("sheet=") {
        if let Ok(u) = crate::uri::URI::try_from(write_expr.target_uri.as_str()) {
            if let Some(sh) = crate::table::resolve_excel_sheet_from_uri(&u, None) {
                opts = opts.with_excel_sheet(sh);
            }
        }
    }
    let report = tbl.write_batches(batches, &opts).await?;
    Ok(SqlDmlOutcome {
        batches: Vec::new(),
        write_report: Some(report),
        target_uri: Some(write_expr.target_uri.clone()),
        rows_deleted: 0,
    })
}

/// Shared storage & vectorized clause executor for `MERGE INTO '<target_uri>' ...`.
pub async fn apply_merge_into_batches(
    merge: &MergeIntoExpr,
    source_batches: Vec<RecordBatch>,
) -> Result<SqlDmlOutcome> {
    use crate::table::{BaseTable, Table, TableReadOptions, TableWriteOptions, TableWriteReport};

    // Fast path: standard full upsert (`ON t.k = s.k WHEN MATCHED THEN UPDATE SET * WHEN NOT MATCHED THEN INSERT *`)
    // delegates directly to `BaseTable::write_batches(..., &TableWriteOptions::merge_by(by))`!
    if merge.is_standard_full_upsert() {
        let by = merge
            .by_selector()
            .ok_or_else(|| Error::Config("MERGE INTO requires ON equi-join keys".to_string()))?;
        let tbl = Table::open(merge.target_uri.as_str()).await?;
        let mut opts = TableWriteOptions::merge_by(by);
        if merge.target_uri.contains('#') || merge.target_uri.contains("sheet=") {
            if let Ok(u) = crate::uri::URI::try_from(merge.target_uri.as_str()) {
                if let Some(sh) = crate::table::resolve_excel_sheet_from_uri(&u, None) {
                    opts = opts.with_excel_sheet(sh);
                }
            }
        }
        let report = tbl.write_batches(source_batches, &opts).await?;
        return Ok(SqlDmlOutcome {
            batches: Vec::new(),
            write_report: Some(report),
            target_uri: Some(merge.target_uri.clone()),
            rows_deleted: 0,
        });
    }

    // General multi-clause ANSI `MERGE INTO` path (`WHEN MATCHED [AND cond] THEN UPDATE SET col = expr | DELETE`,
    // `WHEN NOT MATCHED [AND cond] THEN INSERT (cols...) VALUES (exprs...) | INSERT *`)!
    let tbl = Table::open(merge.target_uri.as_str()).await?;
    let existing_batches = tbl.read_batches(&TableReadOptions::default()).await?;

    let non_empty_src: Vec<RecordBatch> = source_batches
        .iter()
        .filter(|b| b.num_rows() > 0)
        .cloned()
        .collect();
    let src_schema = source_batches
        .first()
        .map(|b| b.schema())
        .unwrap_or_else(|| Arc::new(Schema::empty()));
    let source_batch = if non_empty_src.is_empty() {
        RecordBatch::new_empty(Arc::clone(&src_schema))
    } else if non_empty_src.len() == 1 {
        non_empty_src.into_iter().next().unwrap()
    } else {
        concat_batches(&src_schema, &non_empty_src)
            .map_err(|e| Error::Cache(format!("MERGE source concat failed: {e}")))?
    };

    let target_schema_opt = if let Some(first) = existing_batches.first() {
        Some(first.schema())
    } else {
        tbl.schema().await.ok().filter(|s| !s.fields().is_empty())
    };

    let mut working_target_schema = match target_schema_opt {
        Some(s) => s,
        None => infer_initial_merge_target_schema(merge, &source_batch)?,
    };

    let target_batch = if existing_batches.is_empty() {
        RecordBatch::new_empty(Arc::clone(&working_target_schema))
    } else if existing_batches.len() == 1 {
        crate::table::align_existing_batch_to_schema(&existing_batches[0], &working_target_schema)?
    } else {
        let mut aligned = Vec::with_capacity(existing_batches.len());
        for eb in &existing_batches {
            aligned.push(crate::table::align_existing_batch_to_schema(
                eb,
                &working_target_schema,
            )?);
        }
        concat_batches(&working_target_schema, &aligned)
            .map_err(|e| Error::Cache(format!("MERGE target concat failed: {e}")))?
    };

    let nt = target_batch.num_rows();
    let ns = source_batch.num_rows();
    let t_alias = merge.target_alias.as_deref().unwrap_or("__target");
    let s_alias = merge.source_alias.as_deref().unwrap_or("__source");

    // 1. Match `(target_idx, source_idx)` pairs using `merge.on` (with O(N+M) hash probe on `merge.join_keys` when available)
    let matched_pairs = find_merge_matched_pairs(
        &target_batch,
        &source_batch,
        t_alias,
        s_alias,
        &merge.on,
        &merge.join_keys,
        merge.pure_equi_on,
    )?;

    let mut source_matched = vec![false; ns];
    let mut first_match_for_target: HashMap<usize, usize> = HashMap::new();
    for &(ti, si) in &matched_pairs {
        source_matched[si] = true;
        first_match_for_target.entry(ti).or_insert(si);
    }

    // Mutable column cell matrix for existing target rows (allows arbitrary multi-clause updates + deletions)
    let mut added_columns: Vec<String> = Vec::new();
    let mut target_deleted = vec![false; nt];
    let mut target_cols: Vec<ArrayRef> = target_batch.columns().to_vec();
    let mut rows_updated = 0u64;
    let mut rows_deleted = 0u64;

    if !first_match_for_target.is_empty() && !merge.when_matched.is_empty() {
        let mut matched_t_idx: Vec<usize> = first_match_for_target.keys().copied().collect();
        matched_t_idx.sort_unstable();
        let matched_s_idx: Vec<usize> = matched_t_idx
            .iter()
            .map(|ti| first_match_for_target[ti])
            .collect();

        let pair_batch = build_aliased_pair_batch(
            &target_batch,
            t_alias,
            &matched_t_idx,
            &source_batch,
            s_alias,
            &matched_s_idx,
        )?;
        let np = matched_t_idx.len();
        let mut pair_handled = vec![false; np];

        // Convert target columns into `Vec<Vec<LiteralValue>>` only when at least one row is updated
        let mut col_lits_opt: Option<Vec<Vec<LiteralValue>>> = None;

        for wm in &merge.when_matched {
            let mask_opt = match &wm.predicate {
                Some(pred) => Some(evaluate_boolean_mask(pred, &pair_batch)?),
                None => None,
            };
            let mut active_pair_positions = Vec::new();
            for (p, &is_handled) in pair_handled.iter().enumerate().take(np) {
                if is_handled {
                    continue;
                }
                let ok = match &mask_opt {
                    Some(m) => !m.is_null(p) && m.value(p),
                    None => true,
                };
                if ok {
                    active_pair_positions.push(p);
                }
            }
            if active_pair_positions.is_empty() {
                continue;
            }

            match &wm.action {
                MergeMatchedAction::Delete => {
                    for &p in &active_pair_positions {
                        pair_handled[p] = true;
                        let ti = matched_t_idx[p];
                        if !target_deleted[ti] {
                            target_deleted[ti] = true;
                            rows_deleted += 1;
                        }
                    }
                }
                MergeMatchedAction::UpdateAll => {
                    let col_lits = col_lits_opt.get_or_insert_with(|| {
                        target_cols
                            .iter()
                            .map(|c| (0..nt).map(|r| extract_literal_at(c.as_ref(), r)).collect())
                            .collect()
                    });
                    for (s_col_idx, sf) in source_batch.schema().fields().iter().enumerate() {
                        let t_col_idx = match crate::table::resolve_column_index(
                            &working_target_schema,
                            sf.name(),
                        ) {
                            Some(idx) => idx,
                            None => {
                                let mut fields = working_target_schema.fields().to_vec();
                                fields.push(Arc::new(Field::new(
                                    sf.name(),
                                    sf.data_type().clone(),
                                    true,
                                )));
                                working_target_schema = Arc::new(Schema::new_with_metadata(
                                    fields,
                                    working_target_schema.metadata().clone(),
                                ));
                                added_columns.push(sf.name().clone());
                                col_lits.push(vec![LiteralValue::Null; nt]);
                                col_lits.len() - 1
                            }
                        };
                        let s_arr = source_batch.column(s_col_idx);
                        for &p in &active_pair_positions {
                            let ti = matched_t_idx[p];
                            let si = matched_s_idx[p];
                            col_lits[t_col_idx][ti] = extract_literal_at(s_arr.as_ref(), si);
                        }
                    }
                    for &p in &active_pair_positions {
                        pair_handled[p] = true;
                        rows_updated += 1;
                    }
                }
                MergeMatchedAction::UpdateSet { assignments } => {
                    let col_lits = col_lits_opt.get_or_insert_with(|| {
                        target_cols
                            .iter()
                            .map(|c| (0..nt).map(|r| extract_literal_at(c.as_ref(), r)).collect())
                            .collect()
                    });
                    for (col_name, val_expr) in assignments {
                        let eval_arr = evaluate_scalar(val_expr, &pair_batch)?;
                        let t_col_idx = match crate::table::resolve_column_index(
                            &working_target_schema,
                            col_name,
                        ) {
                            Some(idx) => idx,
                            None => {
                                let mut fields = working_target_schema.fields().to_vec();
                                fields.push(Arc::new(Field::new(
                                    col_name,
                                    eval_arr.data_type().clone(),
                                    true,
                                )));
                                working_target_schema = Arc::new(Schema::new_with_metadata(
                                    fields,
                                    working_target_schema.metadata().clone(),
                                ));
                                added_columns.push(col_name.clone());
                                col_lits.push(vec![LiteralValue::Null; nt]);
                                col_lits.len() - 1
                            }
                        };
                        let dst_dt = working_target_schema.field(t_col_idx).data_type().clone();
                        let casted = cast_array_flexible(&eval_arr, &dst_dt)?;
                        for &p in &active_pair_positions {
                            let ti = matched_t_idx[p];
                            col_lits[t_col_idx][ti] = extract_literal_at(casted.as_ref(), p);
                        }
                    }
                    for &p in &active_pair_positions {
                        pair_handled[p] = true;
                        rows_updated += 1;
                    }
                }
            }
        }

        if let Some(col_lits) = col_lits_opt {
            let mut rebuilt_cols = Vec::with_capacity(working_target_schema.fields().len());
            for (c_idx, fld) in working_target_schema.fields().iter().enumerate() {
                rebuilt_cols.push(literals_to_typed_array(&col_lits[c_idx], fld.data_type())?);
            }
            target_cols = rebuilt_cols;
        }
    }

    // Rebuild surviving target batch (excluding `target_deleted` rows)
    let surviving_t_indices: Vec<u32> = (0..nt)
        .filter(|&ti| !target_deleted[ti])
        .map(|ti| ti as u32)
        .collect();
    let mut final_batches: Vec<RecordBatch> = Vec::new();
    if !surviving_t_indices.is_empty() {
        let mut opts = RecordBatchOptions::new();
        opts = opts.with_row_count(Some(nt));
        let updated_full_target = RecordBatch::try_new_with_options(
            Arc::clone(&working_target_schema),
            target_cols,
            &opts,
        )
        .map_err(|e| Error::Cache(format!("MERGE updated target rebuild failed: {e}")))?;
        let kept = take_record_batch(&updated_full_target, &UInt32Array::from(surviving_t_indices))
            .map_err(|e| Error::Cache(format!("MERGE delete take failed: {e}")))?;
        if kept.num_rows() > 0 {
            final_batches.push(kept);
        }
    }

    // 2. Evaluate `WHEN NOT MATCHED` clauses on unmatched source rows
    let unmatched_s_idx: Vec<usize> = (0..ns).filter(|&si| !source_matched[si]).collect();
    let mut rows_inserted = 0u64;

    if !unmatched_s_idx.is_empty() && !merge.when_not_matched.is_empty() {
        let unmatched_src_batch =
            build_single_aliased_batch(&source_batch, Some(s_alias), Some(&unmatched_s_idx))?;
        let nu = unmatched_s_idx.len();
        let mut unhandled = vec![true; nu];

        for wnm in &merge.when_not_matched {
            let mask_opt = match &wnm.predicate {
                Some(pred) => Some(evaluate_boolean_mask(pred, &unmatched_src_batch)?),
                None => None,
            };
            let mut active_u_indices: Vec<u32> = Vec::new();
            for (u, is_unhandled) in unhandled.iter_mut().enumerate().take(nu) {
                if !*is_unhandled {
                    continue;
                }
                let ok = match &mask_opt {
                    Some(m) => !m.is_null(u) && m.value(u),
                    None => true,
                };
                if ok {
                    *is_unhandled = false;
                    active_u_indices.push(u as u32);
                }
            }
            if active_u_indices.is_empty() {
                continue;
            }

            let active_arr = UInt32Array::from(active_u_indices);
            let sub_unmatched = take_record_batch(&unmatched_src_batch, &active_arr)
                .map_err(|e| Error::Cache(format!("MERGE unmatched take failed: {e}")))?;
            let sub_raw_indices: Vec<u32> = active_arr
                .values()
                .iter()
                .map(|&u| unmatched_s_idx[u as usize] as u32)
                .collect();
            let sub_raw_src = take_record_batch(&source_batch, &UInt32Array::from(sub_raw_indices))
                .map_err(|e| Error::Cache(format!("MERGE raw unmatched take failed: {e}")))?;

            match &wnm.action {
                MergeNotMatchedAction::InsertAll => {
                    let evo = crate::table::evolve_and_align_batch(
                        &working_target_schema,
                        &sub_raw_src,
                        true,
                        true,
                    )?;
                    if !evo.added_columns.is_empty() {
                        working_target_schema = Arc::clone(&evo.evolved_schema);
                        added_columns.extend(evo.added_columns);
                        for fb in &mut final_batches {
                            *fb = crate::table::align_existing_batch_to_schema(
                                fb,
                                &working_target_schema,
                            )?;
                        }
                    }
                    rows_inserted += evo.aligned_batch.num_rows() as u64;
                    final_batches.push(evo.aligned_batch);
                }
                MergeNotMatchedAction::InsertValues { columns, values } => {
                    let n_ins = sub_unmatched.num_rows();
                    let eff_cols: Vec<String> = if columns.is_empty() {
                        working_target_schema
                            .fields()
                            .iter()
                            .take(values.len())
                            .map(|f| f.name().clone())
                            .collect()
                    } else {
                        columns.clone()
                    };
                    if eff_cols.len() != values.len() {
                        return Err(Error::Config(format!(
                            "MERGE INSERT column count ({}) does not match VALUES count ({})",
                            eff_cols.len(),
                            values.len()
                        )));
                    }
                    let mut evaluated_map: Vec<(String, ArrayRef)> =
                        Vec::with_capacity(values.len());
                    for (cname, vexpr) in eff_cols.into_iter().zip(values.iter()) {
                        let arr = evaluate_scalar(vexpr, &sub_unmatched)?;
                        if crate::table::resolve_column_index(&working_target_schema, &cname)
                            .is_none()
                        {
                            let mut fields = working_target_schema.fields().to_vec();
                            fields.push(Arc::new(Field::new(
                                &cname,
                                arr.data_type().clone(),
                                true,
                            )));
                            working_target_schema = Arc::new(Schema::new_with_metadata(
                                fields,
                                working_target_schema.metadata().clone(),
                            ));
                            added_columns.push(cname.clone());
                            for fb in &mut final_batches {
                                *fb = crate::table::align_existing_batch_to_schema(
                                    fb,
                                    &working_target_schema,
                                )?;
                            }
                        }
                        evaluated_map.push((cname, arr));
                    }

                    let mut ins_cols: Vec<ArrayRef> =
                        Vec::with_capacity(working_target_schema.fields().len());
                    for tf in working_target_schema.fields() {
                        if let Some((_, raw_arr)) = evaluated_map
                            .iter()
                            .find(|(c, _)| c.eq_ignore_ascii_case(tf.name()))
                        {
                            ins_cols.push(cast_array_flexible_with_field(
                                raw_arr,
                                tf.data_type(),
                                Some(tf.as_ref()),
                                None,
                            )?);
                        } else {
                            ins_cols.push(crate::table::create_missing_column_fill(
                                tf.as_ref(),
                                n_ins,
                            )?);
                        }
                    }
                    let mut iopts = RecordBatchOptions::new();
                    iopts = iopts.with_row_count(Some(n_ins));
                    let ins_batch = RecordBatch::try_new_with_options(
                        Arc::clone(&working_target_schema),
                        ins_cols,
                        &iopts,
                    )
                    .map_err(|e| Error::Cache(format!("MERGE INSERT batch build failed: {e}")))?;
                    rows_inserted += n_ins as u64;
                    final_batches.push(ins_batch);
                }
            }
        }
    }

    if final_batches.is_empty() && !working_target_schema.fields().is_empty() {
        final_batches.push(RecordBatch::new_empty(Arc::clone(&working_target_schema)));
    }

    let mut write_opts = TableWriteOptions::overwrite();
    if merge.target_uri.contains('#') || merge.target_uri.contains("sheet=") {
        if let Ok(u) = crate::uri::URI::try_from(merge.target_uri.as_str()) {
            if let Some(sh) = crate::table::resolve_excel_sheet_from_uri(&u, None) {
                write_opts = write_opts.with_excel_sheet(sh);
            }
        }
    }
    let raw_rep = tbl.write_batches(final_batches, &write_opts).await?;
    let report = TableWriteReport {
        rows_written: raw_rep.rows_written,
        batches_written: raw_rep.batches_written,
        files_written: raw_rep.files_written,
        created_table: raw_rep.created_table,
        added_columns,
        casted_columns: raw_rep.casted_columns,
        rows_inserted,
        rows_updated,
        rows_deleted,
        rows_skipped: (ns as u64).saturating_sub(rows_inserted + rows_updated + rows_deleted),
    };

    Ok(SqlDmlOutcome {
        batches: Vec::new(),
        write_report: Some(report),
        target_uri: Some(merge.target_uri.clone()),
        rows_deleted,
    })
}

fn infer_initial_merge_target_schema(
    merge: &MergeIntoExpr,
    source_batch: &RecordBatch,
) -> Result<Arc<Schema>> {
    for wnm in &merge.when_not_matched {
        if let MergeNotMatchedAction::InsertValues { columns, values } = &wnm.action {
            if !columns.is_empty() && columns.len() == values.len() {
                let s_alias = merge.source_alias.as_deref().unwrap_or("__source");
                let sample = build_single_aliased_batch(source_batch, Some(s_alias), None)?;
                let mut fields = Vec::with_capacity(columns.len());
                for (cname, vexpr) in columns.iter().zip(values.iter()) {
                    let arr = evaluate_scalar(vexpr, &sample)?;
                    let dt = if matches!(arr.data_type(), DataType::Null) {
                        DataType::Utf8
                    } else {
                        arr.data_type().clone()
                    };
                    fields.push(Field::new(cname, dt, true));
                }
                return Ok(Arc::new(Schema::new(fields)));
            }
        }
    }
    if !source_batch.schema().fields().is_empty() {
        return Ok(source_batch.schema());
    }
    Err(Error::Config(
        "cannot infer MERGE INTO target schema from empty source and non-existent target"
            .to_string(),
    ))
}

fn find_merge_matched_pairs(
    target_batch: &RecordBatch,
    source_batch: &RecordBatch,
    t_alias: &str,
    s_alias: &str,
    on_expr: &Expression,
    join_keys: &[(String, String)],
    pure_equi_on: bool,
) -> Result<Vec<(usize, usize)>> {
    let nt = target_batch.num_rows();
    let ns = source_batch.num_rows();
    if nt == 0 || ns == 0 {
        return Ok(Vec::new());
    }

    // Fast O(N + M) hash probe when at least one equi-join key pair `(t_col, s_col)` was extracted!
    if !join_keys.is_empty() {
        let t_sch = target_batch.schema();
        let s_sch = source_batch.schema();
        let mut t_key_cols = Vec::with_capacity(join_keys.len());
        let mut s_key_cols = Vec::with_capacity(join_keys.len());
        let mut all_resolved = true;
        for (tk, sk) in join_keys {
            match (
                crate::table::resolve_column_index(&t_sch, tk),
                crate::table::resolve_column_index(&s_sch, sk),
            ) {
                (Some(ti), Some(si)) => {
                    t_key_cols.push(target_batch.column(ti));
                    s_key_cols.push(source_batch.column(si));
                }
                _ => {
                    all_resolved = false;
                    break;
                }
            }
        }

        if all_resolved {
            let mut src_hash: HashMap<String, Vec<usize>> = HashMap::with_capacity(ns);
            let mut sig = String::with_capacity(48);
            for si in 0..ns {
                if s_key_cols.iter().any(|c| c.is_null(si)) {
                    continue;
                }
                sig.clear();
                for c in &s_key_cols {
                    append_join_key_sig(&mut sig, c.as_ref(), si);
                    sig.push('\x1F');
                }
                src_hash.entry(sig.clone()).or_default().push(si);
            }

            let mut candidate_t = Vec::new();
            let mut candidate_s = Vec::new();
            for ti in 0..nt {
                if t_key_cols.iter().any(|c| c.is_null(ti)) {
                    continue;
                }
                sig.clear();
                for c in &t_key_cols {
                    append_join_key_sig(&mut sig, c.as_ref(), ti);
                    sig.push('\x1F');
                }
                if let Some(matches) = src_hash.get(&sig) {
                    for &si in matches {
                        candidate_t.push(ti);
                        candidate_s.push(si);
                    }
                }
            }

            if pure_equi_on || candidate_t.is_empty() {
                return Ok(candidate_t.into_iter().zip(candidate_s).collect());
            }

            let pair_batch = build_aliased_pair_batch(
                target_batch,
                t_alias,
                &candidate_t,
                source_batch,
                s_alias,
                &candidate_s,
            )?;
            let mask = evaluate_boolean_mask(on_expr, &pair_batch)?;
            let mut verified = Vec::new();
            for i in 0..candidate_t.len() {
                if !mask.is_null(i) && mask.value(i) {
                    verified.push((candidate_t[i], candidate_s[i]));
                }
            }
            return Ok(verified);
        }
    }

    // Fallback nested-loop evaluation for arbitrary non-equi `ON` conditions
    let mut cand_t = Vec::with_capacity(nt * ns);
    let mut cand_s = Vec::with_capacity(nt * ns);
    for ti in 0..nt {
        for si in 0..ns {
            cand_t.push(ti);
            cand_s.push(si);
        }
    }
    let pair_batch =
        build_aliased_pair_batch(target_batch, t_alias, &cand_t, source_batch, s_alias, &cand_s)?;
    let mask = evaluate_boolean_mask(on_expr, &pair_batch)?;
    let mut out = Vec::new();
    for i in 0..cand_t.len() {
        if !mask.is_null(i) && mask.value(i) {
            out.push((cand_t[i], cand_s[i]));
        }
    }
    Ok(out)
}

fn build_single_aliased_batch(
    batch: &RecordBatch,
    alias: Option<&str>,
    row_indices: Option<&[usize]>,
) -> Result<RecordBatch> {
    let taken = match row_indices {
        Some(idxs) => {
            let u32_arr = UInt32Array::from(idxs.iter().map(|&i| i as u32).collect::<Vec<_>>());
            take_record_batch(batch, &u32_arr)
                .map_err(|e| Error::Cache(format!("aliased take_record_batch failed: {e}")))?
        }
        None => batch.clone(),
    };
    let Some(a) = alias else {
        return Ok(taken);
    };
    let sch = taken.schema();
    let mut fields = Vec::with_capacity(sch.fields().len());
    for f in sch.fields() {
        let mut meta = f.metadata().clone();
        meta.insert(JOIN_UNQUALIFIED_META_KEY.to_string(), f.name().clone());
        fields.push(Arc::new(
            Field::new(format!("{a}.{}", f.name()), f.data_type().clone(), true)
                .with_metadata(meta),
        ));
    }
    let mut opts = RecordBatchOptions::new();
    opts = opts.with_row_count(Some(taken.num_rows()));
    RecordBatch::try_new_with_options(
        Arc::new(Schema::new_with_metadata(fields, sch.metadata().clone())),
        taken.columns().to_vec(),
        &opts,
    )
    .map_err(|e| Error::Cache(format!("build_single_aliased_batch failed: {e}")))
}

fn build_aliased_pair_batch(
    left: &RecordBatch,
    left_alias: &str,
    left_indices: &[usize],
    right: &RecordBatch,
    right_alias: &str,
    right_indices: &[usize],
) -> Result<RecordBatch> {
    let n = left_indices.len().min(right_indices.len());
    let l_idx = UInt32Array::from(left_indices[..n].iter().map(|&i| i as u32).collect::<Vec<_>>());
    let r_idx = UInt32Array::from(
        right_indices[..n]
            .iter()
            .map(|&i| i as u32)
            .collect::<Vec<_>>(),
    );
    let mut fields = Vec::with_capacity(left.num_columns() + right.num_columns());
    let mut cols = Vec::with_capacity(left.num_columns() + right.num_columns());

    for (ci, f) in left.schema().fields().iter().enumerate() {
        let mut meta = f.metadata().clone();
        meta.insert(JOIN_UNQUALIFIED_META_KEY.to_string(), f.name().clone());
        fields.push(Arc::new(
            Field::new(
                format!("{left_alias}.{}", f.name()),
                f.data_type().clone(),
                true,
            )
            .with_metadata(meta),
        ));
        cols.push(
            arrow_take_array(left.column(ci).as_ref(), &l_idx, None)
                .map_err(|e| Error::Cache(format!("pair left take failed: {e}")))?,
        );
    }
    for (ci, f) in right.schema().fields().iter().enumerate() {
        let mut meta = f.metadata().clone();
        meta.insert(JOIN_UNQUALIFIED_META_KEY.to_string(), f.name().clone());
        fields.push(Arc::new(
            Field::new(
                format!("{right_alias}.{}", f.name()),
                f.data_type().clone(),
                true,
            )
            .with_metadata(meta),
        ));
        cols.push(
            arrow_take_array(right.column(ci).as_ref(), &r_idx, None)
                .map_err(|e| Error::Cache(format!("pair right take failed: {e}")))?,
        );
    }

    let mut opts = RecordBatchOptions::new();
    opts = opts.with_row_count(Some(n));
    RecordBatch::try_new_with_options(Arc::new(Schema::new(fields)), cols, &opts)
        .map_err(|e| Error::Cache(format!("build_aliased_pair_batch failed: {e}")))
}

fn append_join_key_sig(buf: &mut String, col: &dyn Array, row: usize) {
    match extract_literal_at(col, row) {
        LiteralValue::Null => buf.push_str("\x00NULL"),
        LiteralValue::Bool(b) => buf.push_str(if b { "B1" } else { "B0" }),
        LiteralValue::Int64(i) => {
            use std::fmt::Write;
            let _ = write!(buf, "N{}", i as i128);
        }
        LiteralValue::UInt64(u) => {
            use std::fmt::Write;
            let _ = write!(buf, "N{}", u as i128);
        }
        LiteralValue::TimestampNs(ns) => {
            use std::fmt::Write;
            let _ = write!(buf, "T{ns}");
        }
        LiteralValue::Float64(v) => {
            use std::fmt::Write;
            if v.fract() == 0.0 && v.is_finite() && v >= (i64::MIN as f64) && v <= (i64::MAX as f64)
            {
                let _ = write!(buf, "N{}", v as i128);
            } else {
                let norm = if v == 0.0 { 0.0 } else { v };
                let _ = write!(buf, "F{:016x}", norm.to_bits());
            }
        }
        LiteralValue::Utf8(s) => {
            buf.push('S');
            buf.push_str(&s);
        }
    }
}

fn execute_portable_select<'a>(
    select: &'a SelectExpr,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Vec<RecordBatch>>> + Send + 'a>> {
    Box::pin(async move {
        use crate::table::BaseTable;

        match &select.from {
            None => {
                // `SELECT xxh3_64('abc') AS h, uuid_v7() AS id` without `FROM` -> 1-row unit batch!
                let dummy_schema = Arc::new(Schema::new(vec![Field::new(
                    "__dual",
                    DataType::Int8,
                    false,
                )]));
                let dummy_batch = RecordBatch::try_new(
                    Arc::clone(&dummy_schema),
                    vec![Arc::new(Int8Array::from(vec![1i8]))],
                )
                .map_err(|e| Error::Cache(format!("dummy SELECT batch failed: {e}")))?;
                let in_stream: RecordBatchStream =
                    Box::pin(stream::once(async { Ok(dummy_batch) }));
                let expr = Expression::Select(Box::new(select.clone()));
                let out_stream = execute_expression_stream(&expr, in_stream, dummy_schema)?;
                collect_non_empty_batches(out_stream).await
            }
            Some(from_expr) => match from_expr.as_ref() {
                Expression::TableRef { name, .. } => {
                    // Single-URI fast path with full predicate/projection pushdown through `BaseTable::query_batches`!
                    let tbl = crate::table::Table::open(name.as_str()).await?;
                    let expr = Expression::Select(Box::new(select.clone()));
                    tbl.query_batches(&expr).await
                }
                _ => {
                    // Multi-table `JOIN` tree or subquery `FROM (SELECT ...)`!
                    let (rel_batches, rel_schema) = materialize_from_relation(from_expr).await?;
                    let in_stream: RecordBatchStream =
                        Box::pin(stream::iter(rel_batches.into_iter().map(Ok)));
                    let mut flat_select = select.clone();
                    if matches!(from_expr.as_ref(), Expression::Select(_)) {
                        flat_select.from = None;
                    }
                    let expr = Expression::Select(Box::new(flat_select));
                    let out_stream = execute_expression_stream(&expr, in_stream, rel_schema)?;
                    collect_non_empty_batches(out_stream).await
                }
            },
        }
    })
}

type MaterializedRelationFuture<'a> = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<(Vec<RecordBatch>, Arc<Schema>)>> + Send + 'a>,
>;

fn materialize_from_relation<'a>(from_expr: &'a Expression) -> MaterializedRelationFuture<'a> {
    Box::pin(async move {
        use crate::table::{BaseTable, Table, TableReadOptions};

        match from_expr {
            Expression::TableRef { name, alias, .. } => {
                let tbl = Table::open(name.as_str()).await?;
                let raw_batches = tbl.read_batches(&TableReadOptions::default()).await?;
                let raw_schema = if let Some(b) = raw_batches.first() {
                    b.schema()
                } else {
                    tbl.schema().await.unwrap_or_else(|_| Arc::new(Schema::empty()))
                };
                let eff_alias = alias.clone().unwrap_or_else(|| derive_uri_stem_alias(name));
                if raw_batches.is_empty() {
                    let empty = RecordBatch::new_empty(Arc::clone(&raw_schema));
                    let aliased = build_single_aliased_batch(&empty, Some(&eff_alias), None)?;
                    let sch = aliased.schema();
                    Ok((vec![aliased], sch))
                } else {
                    let mut out = Vec::with_capacity(raw_batches.len());
                    for b in &raw_batches {
                        out.push(build_single_aliased_batch(b, Some(&eff_alias), None)?);
                    }
                    let sch = out[0].schema();
                    Ok((out, sch))
                }
            }
            Expression::Select(sub_sel) => {
                let batches = execute_portable_select(sub_sel).await?;
                let sch = batches
                    .first()
                    .map(|b| b.schema())
                    .unwrap_or_else(|| Arc::new(Schema::empty()));
                Ok((batches, sch))
            }
            Expression::Join(j) => {
                let (l_batches, l_schema) = materialize_from_relation(&j.left).await?;
                let (r_batches, r_schema) = materialize_from_relation(&j.right).await?;
                let joined = join_two_relations(&l_batches, &l_schema, &r_batches, &r_schema, j)?;
                let sch = joined.schema();
                Ok((vec![joined], sch))
            }
            other => Err(Error::Config(format!(
                "unsupported FROM relation '{}'",
                other.expr_kind()
            ))),
        }
    })
}

fn derive_uri_stem_alias(uri_str: &str) -> String {
    let no_frag = uri_str.split(['#', '?']).next().unwrap_or(uri_str);
    let base = no_frag
        .trim_end_matches('/')
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(no_frag);
    let stem = base.split('.').next().unwrap_or(base).trim();
    if stem.is_empty() {
        "tbl".to_string()
    } else {
        stem.to_string()
    }
}

fn join_two_relations(
    left_batches: &[RecordBatch],
    left_schema: &Arc<Schema>,
    right_batches: &[RecordBatch],
    right_schema: &Arc<Schema>,
    join: &JoinExpr,
) -> Result<RecordBatch> {
    let l_non_empty: Vec<RecordBatch> = left_batches
        .iter()
        .filter(|b| b.num_rows() > 0)
        .cloned()
        .collect();
    let r_non_empty: Vec<RecordBatch> = right_batches
        .iter()
        .filter(|b| b.num_rows() > 0)
        .cloned()
        .collect();

    let left_batch = if l_non_empty.is_empty() {
        RecordBatch::new_empty(Arc::clone(left_schema))
    } else if l_non_empty.len() == 1 {
        l_non_empty.into_iter().next().unwrap()
    } else {
        concat_batches(left_schema, &l_non_empty)
            .map_err(|e| Error::Cache(format!("join left concat failed: {e}")))?
    };

    let right_batch = if r_non_empty.is_empty() {
        RecordBatch::new_empty(Arc::clone(right_schema))
    } else if r_non_empty.len() == 1 {
        r_non_empty.into_iter().next().unwrap()
    } else {
        concat_batches(right_schema, &r_non_empty)
            .map_err(|e| Error::Cache(format!("join right concat failed: {e}")))?
    };

    let nl = left_batch.num_rows();
    let nr = right_batch.num_rows();

    // Extract equi-join column index pairs `(left_col_idx, right_col_idx)` from `ON` or `USING`
    let (equi_pairs, pure_equi) = extract_relation_equi_indices(
        left_batch.schema().as_ref(),
        right_batch.schema().as_ref(),
        join.on.as_deref(),
        &join.using_columns,
    );

    let mut out_left_idx: Vec<Option<u32>> = Vec::new();
    let mut out_right_idx: Vec<Option<u32>> = Vec::new();

    if join.kind != JoinKind::Cross && !equi_pairs.is_empty() {
        // Fast O(N + M) Hash Join
        let mut right_map: HashMap<String, Vec<usize>> = HashMap::with_capacity(nr);
        let mut sig = String::with_capacity(48);
        for ri in 0..nr {
            if equi_pairs
                .iter()
                .any(|&(_, rc)| right_batch.column(rc).is_null(ri))
            {
                continue;
            }
            sig.clear();
            for &(_, rc) in &equi_pairs {
                append_join_key_sig(&mut sig, right_batch.column(rc).as_ref(), ri);
                sig.push('\x1F');
            }
            right_map.entry(sig.clone()).or_default().push(ri);
        }

        let mut right_matched = vec![false; nr];
        for li in 0..nl {
            let has_null_key = equi_pairs
                .iter()
                .any(|&(lc, _)| left_batch.column(lc).is_null(li));
            let mut matched_any = false;
            if !has_null_key {
                sig.clear();
                for &(lc, _) in &equi_pairs {
                    append_join_key_sig(&mut sig, left_batch.column(lc).as_ref(), li);
                    sig.push('\x1F');
                }
                if let Some(candidates) = right_map.get(&sig) {
                    if pure_equi || join.on.is_none() {
                        for &ri in candidates {
                            out_left_idx.push(Some(li as u32));
                            out_right_idx.push(Some(ri as u32));
                            right_matched[ri] = true;
                            matched_any = true;
                        }
                    } else if let Some(on_pred) = join.on.as_deref() {
                        let cand_l = vec![Some(li as u32); candidates.len()];
                        let cand_r: Vec<Option<u32>> =
                            candidates.iter().map(|&r| Some(r as u32)).collect();
                        let cand_batch =
                            gather_joined_batch(&left_batch, &right_batch, &cand_l, &cand_r)?;
                        let mask = evaluate_boolean_mask(on_pred, &cand_batch)?;
                        for (ci, &ri) in candidates.iter().enumerate() {
                            if !mask.is_null(ci) && mask.value(ci) {
                                out_left_idx.push(Some(li as u32));
                                out_right_idx.push(Some(ri as u32));
                                right_matched[ri] = true;
                                matched_any = true;
                            }
                        }
                    }
                }
            }
            if !matched_any && matches!(join.kind, JoinKind::Left | JoinKind::Full) {
                out_left_idx.push(Some(li as u32));
                out_right_idx.push(None);
            }
        }
        if matches!(join.kind, JoinKind::Right | JoinKind::Full) {
            for (ri, &was_matched) in right_matched.iter().enumerate() {
                if !was_matched {
                    out_left_idx.push(None);
                    out_right_idx.push(Some(ri as u32));
                }
            }
        }
    } else {
        // Cross / general non-equi nested-loop join
        let mut cand_l = Vec::with_capacity(nl * nr);
        let mut cand_r = Vec::with_capacity(nl * nr);
        for li in 0..nl {
            for ri in 0..nr {
                cand_l.push(Some(li as u32));
                cand_r.push(Some(ri as u32));
            }
        }
        let mut left_matched = vec![false; nl];
        let mut right_matched = vec![false; nr];

        if !cand_l.is_empty() {
            if let Some(on_pred) = join.on.as_deref() {
                let cand_batch = gather_joined_batch(&left_batch, &right_batch, &cand_l, &cand_r)?;
                let mask = evaluate_boolean_mask(on_pred, &cand_batch)?;
                for idx in 0..cand_l.len() {
                    if !mask.is_null(idx) && mask.value(idx) {
                        let li = cand_l[idx].unwrap() as usize;
                        let ri = cand_r[idx].unwrap() as usize;
                        left_matched[li] = true;
                        right_matched[ri] = true;
                        out_left_idx.push(Some(li as u32));
                        out_right_idx.push(Some(ri as u32));
                    }
                }
            } else {
                left_matched.fill(true);
                right_matched.fill(true);
                out_left_idx.extend_from_slice(&cand_l);
                out_right_idx.extend_from_slice(&cand_r);
            }
        }
        if matches!(join.kind, JoinKind::Left | JoinKind::Full) {
            for (li, &m) in left_matched.iter().enumerate() {
                if !m {
                    out_left_idx.push(Some(li as u32));
                    out_right_idx.push(None);
                }
            }
        }
        if matches!(join.kind, JoinKind::Right | JoinKind::Full) {
            for (ri, &m) in right_matched.iter().enumerate() {
                if !m {
                    out_left_idx.push(None);
                    out_right_idx.push(Some(ri as u32));
                }
            }
        }
    }

    gather_joined_batch(&left_batch, &right_batch, &out_left_idx, &out_right_idx)
}

fn gather_joined_batch(
    left_batch: &RecordBatch,
    right_batch: &RecordBatch,
    left_indices: &[Option<u32>],
    right_indices: &[Option<u32>],
) -> Result<RecordBatch> {
    let n = left_indices.len();
    let l_arr = UInt32Array::from(left_indices.to_vec());
    let r_arr = UInt32Array::from(right_indices.to_vec());

    let mut fields = Vec::with_capacity(left_batch.num_columns() + right_batch.num_columns());
    let mut cols = Vec::with_capacity(left_batch.num_columns() + right_batch.num_columns());

    for (ci, f) in left_batch.schema().fields().iter().enumerate() {
        fields.push(Arc::new(
            Field::new(f.name(), f.data_type().clone(), true).with_metadata(f.metadata().clone()),
        ));
        cols.push(
            arrow_take_array(left_batch.column(ci).as_ref(), &l_arr, None)
                .map_err(|e| Error::Cache(format!("join gather left take failed: {e}")))?,
        );
    }
    for (ci, f) in right_batch.schema().fields().iter().enumerate() {
        fields.push(Arc::new(
            Field::new(f.name(), f.data_type().clone(), true).with_metadata(f.metadata().clone()),
        ));
        cols.push(
            arrow_take_array(right_batch.column(ci).as_ref(), &r_arr, None)
                .map_err(|e| Error::Cache(format!("join gather right take failed: {e}")))?,
        );
    }

    let mut opts = RecordBatchOptions::new();
    opts = opts.with_row_count(Some(n));
    RecordBatch::try_new_with_options(Arc::new(Schema::new(fields)), cols, &opts)
        .map_err(|e| Error::Cache(format!("gather_joined_batch build failed: {e}")))
}

fn find_join_schema_col(schema: &Schema, col_ref: &str) -> Option<usize> {
    if let Some(idx) = crate::table::resolve_column_index(schema, col_ref) {
        return Some(idx);
    }
    if !col_ref.contains('.') {
        let matches: Vec<usize> = schema
            .fields()
            .iter()
            .enumerate()
            .filter_map(|(i, f)| {
                f.metadata()
                    .get(JOIN_UNQUALIFIED_META_KEY)
                    .is_some_and(|u| u.eq_ignore_ascii_case(col_ref))
                    .then_some(i)
            })
            .collect();
        if matches.len() == 1 {
            return Some(matches[0]);
        }
    }
    None
}

fn extract_relation_equi_indices(
    left_schema: &Schema,
    right_schema: &Schema,
    on_opt: Option<&Expression>,
    using_columns: &[String],
) -> (Vec<(usize, usize)>, bool) {
    if !using_columns.is_empty() {
        let mut pairs = Vec::new();
        for u in using_columns {
            if let (Some(li), Some(ri)) = (
                find_join_schema_col(left_schema, u),
                find_join_schema_col(right_schema, u),
            ) {
                pairs.push((li, ri));
            } else {
                return (Vec::new(), false);
            }
        }
        return (pairs, true);
    }

    let Some(on_expr) = on_opt else {
        return (Vec::new(), false);
    };

    fn flatten_and<'a>(e: &'a Expression, out: &mut Vec<&'a Expression>) {
        if let Expression::Binary {
            left,
            op: BinaryOp::And,
            right,
        } = e
        {
            flatten_and(left, out);
            flatten_and(right, out);
        } else {
            out.push(e);
        }
    }

    let mut conjuncts = Vec::new();
    flatten_and(on_expr, &mut conjuncts);
    let mut pairs = Vec::new();
    let mut pure = !conjuncts.is_empty();

    for conj in conjuncts {
        if let Expression::Binary {
            left,
            op: BinaryOp::Eq,
            right,
        } = conj
        {
            if let (Expression::Column { name: ln }, Expression::Column { name: rn }) =
                (left.as_ref(), right.as_ref())
            {
                if let (Some(li), Some(ri)) = (
                    find_join_schema_col(left_schema, ln),
                    find_join_schema_col(right_schema, rn),
                ) {
                    pairs.push((li, ri));
                    continue;
                }
                if let (Some(ri), Some(li)) = (
                    find_join_schema_col(right_schema, ln),
                    find_join_schema_col(left_schema, rn),
                ) {
                    pairs.push((li, ri));
                    continue;
                }
            }
        }
        pure = false;
    }

    (pairs, pure)
}
