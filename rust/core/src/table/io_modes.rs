//! Centralized Planner & Vectorized Execution Kernels for Generic Table I/O Modes
//! ([`WriteMode::Append`], [`WriteMode::Overwrite`], [`WriteMode::OverwriteRange`],
//! [`WriteMode::AppendBy`], [`WriteMode::MergeBy`]) and [`BySelector`] Read/Write Operations.
//!
//! All `BySelector` column lookups use the universal 3-pass column resolver
//! (`exact` -> `case-insensitive` -> `snake_case`).

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use arrow_array::{
    Array, ArrayRef, BinaryArray, BooleanArray, FixedSizeBinaryArray, Float32Array, Float64Array,
    Int8Array, Int16Array, Int32Array, Int64Array, LargeBinaryArray, LargeStringArray, RecordBatch,
    RecordBatchOptions, StringArray, UInt8Array, UInt16Array, UInt32Array, UInt64Array,
};
use arrow_schema::{DataType, Schema};
use arrow_select::concat::concat_batches;
use arrow_select::filter::filter_record_batch as arrow_filter_batch;
use arrow_select::take::take;
use futures_util::{StreamExt, stream};

use crate::error::{Error, Result};
use crate::expr::{
    BinaryOp, Expression, LiteralValue, compare_literals, extract_literal_at, simplify_expr,
};
use crate::iceberg::normalize_to_nanos;
use crate::memory::{RecordBatchStream, chunk_record_batch};
use crate::table::options::{ByKeepStrategy, BySelector, TableReadOptions, WriteMode};
use crate::table::schema_ops::{align_existing_batch_to_schema, resolve_column_index};

/// Compact, type-normalized composite row key across 1..N `BySelector` columns.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CompositeRowKey(Vec<u8>);

impl CompositeRowKey {
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

/// Validates that `options.by` satisfies `mode` requirements and resolves canonical column indices
/// against `schema` via the 3-pass column resolver.
pub fn require_by_selector_for_mode(
    mode: WriteMode,
    by_opt: Option<&BySelector>,
) -> Result<&BySelector> {
    let Some(by) = by_opt else {
        return Err(Error::Config(format!(
            "WriteMode::{mode:?} requires a non-empty `by` selector (`TableWriteOptions::by`)"
        )));
    };
    match mode {
        WriteMode::AppendBy | WriteMode::MergeBy if by.columns.is_empty() => {
            return Err(Error::Config(format!(
                "WriteMode::{mode:?} requires at least one key column in `BySelector::columns`"
            )));
        }
        WriteMode::OverwriteRange if by.columns.is_empty() && by.predicate.is_none() => {
            return Err(Error::Config(
                "WriteMode::OverwriteRange requires `BySelector::columns` or `BySelector::predicate`"
                    .to_string(),
            ));
        }
        _ => {}
    }
    Ok(by)
}

/// Resolves `BySelector::columns` against `schema` via the 3-pass resolver, returning `(canonical_names, indices)`.
pub fn resolve_by_columns(schema: &Schema, cols: &[String]) -> Result<(Vec<String>, Vec<usize>)> {
    let mut names = Vec::with_capacity(cols.len());
    let mut indices = Vec::with_capacity(cols.len());
    for col in cols {
        let idx = resolve_column_index(schema, col).ok_or_else(|| {
            Error::Config(format!(
                "`by` selector column '{col}' not found in table schema (fields: [{}])",
                schema
                    .fields()
                    .iter()
                    .map(|f| f.name().as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
        })?;
        names.push(schema.field(idx).name().clone());
        indices.push(idx);
    }
    Ok((names, indices))
}

/// Encodes composite row keys for every row `0..batch.num_rows()` over `key_col_indices`.
pub fn extract_batch_composite_keys(
    batch: &RecordBatch,
    key_col_indices: &[usize],
) -> Vec<CompositeRowKey> {
    let nrows = batch.num_rows();
    let cols: Vec<&ArrayRef> = key_col_indices.iter().map(|&i| batch.column(i)).collect();
    let mut keys = Vec::with_capacity(nrows);
    for row in 0..nrows {
        let mut buf = Vec::with_capacity(cols.len() * 12);
        for col in &cols {
            append_cell_key_bytes(col.as_ref(), row, &mut buf);
        }
        keys.push(CompositeRowKey(buf));
    }
    keys
}

fn append_cell_key_bytes(col: &dyn Array, row: usize, out: &mut Vec<u8>) {
    if col.is_null(row) {
        out.push(0x00);
        return;
    }
    match col.data_type() {
        DataType::Boolean => {
            let v = col
                .as_any()
                .downcast_ref::<BooleanArray>()
                .is_some_and(|a| a.value(row));
            out.push(0x01);
            out.push(u8::from(v));
        }
        DataType::Int8 => {
            let v = col
                .as_any()
                .downcast_ref::<Int8Array>()
                .map_or(0, |a| a.value(row) as i128);
            out.push(0x02);
            out.extend_from_slice(&v.to_le_bytes());
        }
        DataType::Int16 => {
            let v = col
                .as_any()
                .downcast_ref::<Int16Array>()
                .map_or(0, |a| a.value(row) as i128);
            out.push(0x02);
            out.extend_from_slice(&v.to_le_bytes());
        }
        DataType::Int32 => {
            let v = col
                .as_any()
                .downcast_ref::<Int32Array>()
                .map_or(0, |a| a.value(row) as i128);
            out.push(0x02);
            out.extend_from_slice(&v.to_le_bytes());
        }
        DataType::Int64 => {
            let v = col
                .as_any()
                .downcast_ref::<Int64Array>()
                .map_or(0, |a| a.value(row) as i128);
            out.push(0x02);
            out.extend_from_slice(&v.to_le_bytes());
        }
        DataType::UInt8 => {
            let v = col
                .as_any()
                .downcast_ref::<UInt8Array>()
                .map_or(0, |a| a.value(row) as i128);
            out.push(0x02);
            out.extend_from_slice(&v.to_le_bytes());
        }
        DataType::UInt16 => {
            let v = col
                .as_any()
                .downcast_ref::<UInt16Array>()
                .map_or(0, |a| a.value(row) as i128);
            out.push(0x02);
            out.extend_from_slice(&v.to_le_bytes());
        }
        DataType::UInt32 => {
            let v = col
                .as_any()
                .downcast_ref::<UInt32Array>()
                .map_or(0, |a| a.value(row) as i128);
            out.push(0x02);
            out.extend_from_slice(&v.to_le_bytes());
        }
        DataType::UInt64 => {
            let v = col
                .as_any()
                .downcast_ref::<UInt64Array>()
                .map_or(0, |a| a.value(row) as i128);
            out.push(0x02);
            out.extend_from_slice(&v.to_le_bytes());
        }
        DataType::Float32 => {
            let mut v = col
                .as_any()
                .downcast_ref::<Float32Array>()
                .map_or(0.0, |a| a.value(row) as f64);
            if v == 0.0 {
                v = 0.0;
            }
            out.push(0x03);
            out.extend_from_slice(&v.to_bits().to_le_bytes());
        }
        DataType::Float64 => {
            let mut v = col
                .as_any()
                .downcast_ref::<Float64Array>()
                .map_or(0.0, |a| a.value(row));
            if v == 0.0 {
                v = 0.0;
            }
            out.push(0x03);
            out.extend_from_slice(&v.to_bits().to_le_bytes());
        }
        DataType::Timestamp(_, _) => {
            let ns = match extract_literal_at(col, row) {
                LiteralValue::TimestampNs(t) => t,
                LiteralValue::Int64(t) => normalize_to_nanos(t),
                _ => 0,
            };
            out.push(0x04);
            out.extend_from_slice(&ns.to_le_bytes());
        }
        DataType::Utf8 => {
            let s = col
                .as_any()
                .downcast_ref::<StringArray>()
                .map_or("", |a| a.value(row));
            out.push(0x05);
            out.extend_from_slice(&(s.len() as u32).to_le_bytes());
            out.extend_from_slice(s.as_bytes());
        }
        DataType::LargeUtf8 => {
            let s = col
                .as_any()
                .downcast_ref::<LargeStringArray>()
                .map_or("", |a| a.value(row));
            out.push(0x05);
            out.extend_from_slice(&(s.len() as u32).to_le_bytes());
            out.extend_from_slice(s.as_bytes());
        }
        DataType::FixedSizeBinary(_) => {
            let b = col
                .as_any()
                .downcast_ref::<FixedSizeBinaryArray>()
                .map_or(&[][..], |a| a.value(row));
            out.push(0x06);
            out.extend_from_slice(&(b.len() as u32).to_le_bytes());
            out.extend_from_slice(b);
        }
        DataType::Binary => {
            let b = col
                .as_any()
                .downcast_ref::<BinaryArray>()
                .map_or(&[][..], |a| a.value(row));
            out.push(0x06);
            out.extend_from_slice(&(b.len() as u32).to_le_bytes());
            out.extend_from_slice(b);
        }
        DataType::LargeBinary => {
            let b = col
                .as_any()
                .downcast_ref::<LargeBinaryArray>()
                .map_or(&[][..], |a| a.value(row));
            out.push(0x06);
            out.extend_from_slice(&(b.len() as u32).to_le_bytes());
            out.extend_from_slice(b);
        }
        _ => {
            let lit = extract_literal_at(col, row);
            let s = lit.to_sql();
            out.push(0x07);
            out.extend_from_slice(&(s.len() as u32).to_le_bytes());
            out.extend_from_slice(s.as_bytes());
        }
    }
}

/// Concatenates aligned `batches` and deduplicates rows sharing the same `BySelector` composite key,
/// honoring `by.order_by` and `by.keep` (`Last` vs `First`).
///
/// Returns `(deduplicated_batch_opt, skipped_duplicates)`.
pub fn deduplicate_batches_by(
    schema: &Arc<Schema>,
    batches: &[RecordBatch],
    by: &BySelector,
) -> Result<(Option<RecordBatch>, u64)> {
    let non_empty: Vec<RecordBatch> = batches
        .iter()
        .filter(|b| b.num_rows() > 0)
        .map(|b| {
            if b.schema().as_ref() == schema.as_ref() {
                Ok(b.clone())
            } else {
                align_existing_batch_to_schema(b, schema)
            }
        })
        .collect::<Result<Vec<_>>>()?;

    if non_empty.is_empty() {
        return Ok((None, 0));
    }

    let merged = if non_empty.len() == 1 {
        non_empty.into_iter().next().unwrap()
    } else {
        concat_batches(schema, &non_empty)
            .map_err(|e| Error::Cache(format!("deduplicate_batches_by concat failed: {e}")))?
    };

    if by.columns.is_empty() {
        return Ok((Some(merged), 0));
    }

    let (_, key_indices) = resolve_by_columns(schema.as_ref(), &by.columns)?;
    let order_idx_opt = match &by.order_by {
        Some(ob) => Some(resolve_column_index(schema.as_ref(), ob).ok_or_else(|| {
            Error::Config(format!(
                "`by.order_by` column '{ob}' not found in table schema"
            ))
        })?),
        None => None,
    };

    let keys = extract_batch_composite_keys(&merged, &key_indices);
    let nrows = merged.num_rows();

    // Map key -> (winning_row_idx, winning_order_literal_opt)
    let mut winners: HashMap<CompositeRowKey, (usize, Option<LiteralValue>)> =
        HashMap::with_capacity(nrows);

    for (row_idx, key) in keys.into_iter().enumerate() {
        let ord_lit = order_idx_opt.map(|oidx| extract_literal_at(merged.column(oidx).as_ref(), row_idx));
        match winners.get_mut(&key) {
            None => {
                winners.insert(key, (row_idx, ord_lit));
            }
            Some((prev_row, prev_ord)) => {
                let replace = should_replace_duplicate(
                    by.keep,
                    prev_ord.as_ref(),
                    ord_lit.as_ref(),
                );
                if replace {
                    *prev_row = row_idx;
                    *prev_ord = ord_lit;
                }
            }
        }
    }

    if winners.len() == nrows {
        return Ok((Some(merged), 0));
    }

    let mut chosen_indices: Vec<u32> = winners.values().map(|&(idx, _)| idx as u32).collect();
    chosen_indices.sort_unstable();
    let skipped = (nrows - chosen_indices.len()) as u64;
    let take_idx = UInt32Array::from(chosen_indices);

    let mut out_cols = Vec::with_capacity(merged.num_columns());
    for c in merged.columns() {
        out_cols.push(
            take(c.as_ref(), &take_idx, None)
                .map_err(|e| Error::Cache(format!("deduplicate_batches_by take failed: {e}")))?,
        );
    }
    let mut opts = RecordBatchOptions::new();
    opts = opts.with_row_count(Some(take_idx.len()));
    let deduped = RecordBatch::try_new_with_options(Arc::clone(schema), out_cols, &opts)
        .map_err(|e| Error::Cache(format!("deduplicate_batches_by build failed: {e}")))?;

    Ok((Some(deduped), skipped))
}

fn should_replace_duplicate(
    keep: ByKeepStrategy,
    prev_ord: Option<&LiteralValue>,
    new_ord: Option<&LiteralValue>,
) -> bool {
    match (prev_ord, new_ord) {
        (Some(p), Some(n)) => {
            if p.is_null() && !n.is_null() {
                return true;
            }
            if !p.is_null() && n.is_null() {
                return false;
            }
            match compare_literals(n, p) {
                Some(Ordering::Greater) => matches!(keep, ByKeepStrategy::Last),
                Some(Ordering::Less) => matches!(keep, ByKeepStrategy::First),
                _ => matches!(keep, ByKeepStrategy::Last),
            }
        }
        _ => matches!(keep, ByKeepStrategy::Last),
    }
}

/// Builds the target row-replacement `Expression` predicate for [`WriteMode::OverwriteRange`]:
/// - Explicit `by.predicate`: returns `by.predicate` (intersected with `range_min`/`range_max` if also set).
/// - 1 column `[range_col]`: computes `[min, max]` across `incoming` (overridden by `by.range_min`/`by.range_max`)
///   and emits `range_col >= min AND range_col <= max`.
/// - N columns `[p_1, ..., p_{n-1}, range_col]`: computes `[min_p, max_p]` of `range_col` for each
///   distinct incoming prefix tuple `(p_1, ..., p_{n-1})` and emits a disjunction of partitioned range clauses!
pub fn build_overwrite_range_predicate(
    schema: &Schema,
    incoming_batches: &[RecordBatch],
    by: &BySelector,
) -> Result<Option<Expression>> {
    let mut clauses: Vec<Expression> = Vec::new();
    if let Some(ref pred) = by.predicate {
        clauses.push(pred.clone());
    }

    if !by.columns.is_empty() {
        let (canonical_names, col_indices) = resolve_by_columns(schema, &by.columns)?;
        let range_col_name = canonical_names.last().unwrap().clone();
        let range_col_idx = *col_indices.last().unwrap();
        let prefix_names = &canonical_names[..canonical_names.len() - 1];
        let prefix_indices = &col_indices[..col_indices.len() - 1];

        if prefix_indices.is_empty() {
            let (obs_min, obs_max) = observe_column_min_max(incoming_batches, range_col_idx);
            let eff_min = by.range_min.clone().or(obs_min);
            let eff_max = by.range_max.clone().or(obs_max);

            match (eff_min, eff_max) {
                (None, None) if clauses.is_empty() => return Ok(None),
                (Some(lo), Some(hi)) => {
                    clauses.push(make_column_range_expr(&range_col_name, Some(lo), Some(hi)));
                }
                (Some(lo), None) => {
                    clauses.push(make_column_range_expr(&range_col_name, Some(lo), None));
                }
                (None, Some(hi)) => {
                    clauses.push(make_column_range_expr(&range_col_name, None, Some(hi)));
                }
                (None, None) => {}
            }
        } else {
            // Group `[min, max]` of `range_col` per distinct prefix tuple `(p_1, ..., p_{n-1})`
            type PartitionRangeGroup = (
                CompositeRowKey,
                Vec<LiteralValue>,
                Option<LiteralValue>,
                Option<LiteralValue>,
            );
            let mut groups: Vec<PartitionRangeGroup> = Vec::new();
            let mut group_pos: HashMap<CompositeRowKey, usize> = HashMap::new();

            for batch in incoming_batches {
                if batch.num_rows() == 0 {
                    continue;
                }
                let p_keys = extract_batch_composite_keys(batch, prefix_indices);
                let range_arr = batch.column(range_col_idx).as_ref();
                for (row, p_key) in p_keys.into_iter().enumerate() {
                    let r_val = extract_literal_at(range_arr, row);
                    let g_idx = match group_pos.get(&p_key) {
                        Some(&idx) => idx,
                        None => {
                            let p_lits: Vec<LiteralValue> = prefix_indices
                                .iter()
                                .map(|&pi| extract_literal_at(batch.column(pi).as_ref(), row))
                                .collect();
                            let idx = groups.len();
                            group_pos.insert(p_key.clone(), idx);
                            groups.push((p_key, p_lits, None, None));
                            idx
                        }
                    };
                    if !r_val.is_null() {
                        let (_, _, ref mut cur_min, ref mut cur_max) = groups[g_idx];
                        update_min_max(cur_min, cur_max, r_val);
                    }
                }
            }

            if groups.is_empty() && clauses.is_empty() {
                return Ok(None);
            }

            let mut or_branches = Vec::with_capacity(groups.len());
            for (_, p_lits, obs_min, obs_max) in groups {
                let mut and_terms = Vec::with_capacity(prefix_names.len() + 2);
                for (p_name, p_lit) in prefix_names.iter().zip(p_lits) {
                    and_terms.push(make_col_eq_lit(p_name, p_lit));
                }
                let eff_min = by.range_min.clone().or(obs_min);
                let eff_max = by.range_max.clone().or(obs_max);
                if eff_min.is_some() || eff_max.is_some() {
                    and_terms.push(make_column_range_expr(&range_col_name, eff_min, eff_max));
                }
                if let Some(branch_expr) = fold_binary_chain(and_terms, BinaryOp::And) {
                    or_branches.push(branch_expr);
                }
            }
            if let Some(disj) = fold_binary_chain(or_branches, BinaryOp::Or) {
                clauses.push(disj);
            }
        }
    }

    Ok(fold_binary_chain(clauses, BinaryOp::And).map(|e| simplify_expr(&e)))
}

fn observe_column_min_max(
    batches: &[RecordBatch],
    col_idx: usize,
) -> (Option<LiteralValue>, Option<LiteralValue>) {
    let mut cur_min: Option<LiteralValue> = None;
    let mut cur_max: Option<LiteralValue> = None;
    for b in batches {
        let arr = b.column(col_idx).as_ref();
        for r in 0..b.num_rows() {
            let v = extract_literal_at(arr, r);
            if !v.is_null() {
                update_min_max(&mut cur_min, &mut cur_max, v);
            }
        }
    }
    (cur_min, cur_max)
}

fn update_min_max(
    cur_min: &mut Option<LiteralValue>,
    cur_max: &mut Option<LiteralValue>,
    val: LiteralValue,
) {
    match cur_min {
        None => *cur_min = Some(val.clone()),
        Some(m) => {
            if compare_literals(&val, m) == Some(Ordering::Less) {
                *cur_min = Some(val.clone());
            }
        }
    }
    match cur_max {
        None => *cur_max = Some(val),
        Some(m) => {
            if compare_literals(&val, m) == Some(Ordering::Greater) {
                *cur_max = Some(val);
            }
        }
    }
}

fn make_col_eq_lit(col_name: &str, lit: LiteralValue) -> Expression {
    if lit.is_null() {
        Expression::Unary {
            op: crate::expr::UnaryOp::IsNull,
            expr: Box::new(Expression::Column {
                name: col_name.to_string(),
            }),
        }
    } else {
        Expression::Binary {
            left: Box::new(Expression::Column {
                name: col_name.to_string(),
            }),
            op: BinaryOp::Eq,
            right: Box::new(Expression::Literal { value: lit }),
        }
    }
}

fn make_column_range_expr(
    col_name: &str,
    min_opt: Option<LiteralValue>,
    max_opt: Option<LiteralValue>,
) -> Expression {
    let col_expr = || {
        Box::new(Expression::Column {
            name: col_name.to_string(),
        })
    };
    match (min_opt, max_opt) {
        (Some(lo), Some(hi)) if lo == hi => Expression::Binary {
            left: col_expr(),
            op: BinaryOp::Eq,
            right: Box::new(Expression::Literal { value: lo }),
        },
        (Some(lo), Some(hi)) => Expression::Binary {
            left: Box::new(Expression::Binary {
                left: col_expr(),
                op: BinaryOp::GtEq,
                right: Box::new(Expression::Literal { value: lo }),
            }),
            op: BinaryOp::And,
            right: Box::new(Expression::Binary {
                left: col_expr(),
                op: BinaryOp::LtEq,
                right: Box::new(Expression::Literal { value: hi }),
            }),
        },
        (Some(lo), None) => Expression::Binary {
            left: col_expr(),
            op: BinaryOp::GtEq,
            right: Box::new(Expression::Literal { value: lo }),
        },
        (None, Some(hi)) => Expression::Binary {
            left: col_expr(),
            op: BinaryOp::LtEq,
            right: Box::new(Expression::Literal { value: hi }),
        },
        (None, None) => Expression::Literal {
            value: LiteralValue::Bool(true),
        },
    }
}

fn fold_binary_chain(items: Vec<Expression>, op: BinaryOp) -> Option<Expression> {
    let mut iter = items.into_iter();
    let first = iter.next()?;
    Some(iter.fold(first, |acc, next| Expression::Binary {
        left: Box::new(acc),
        op,
        right: Box::new(next),
    }))
}

/// Filters `deduped_incoming` for [`WriteMode::AppendBy`], keeping ONLY rows whose `BySelector`
/// composite key is NOT present in `existing_keys`.
///
/// Returns `(new_rows_batch_opt, inserted_rows, skipped_existing_rows)`.
pub fn filter_incoming_for_append_by(
    deduped_incoming: &RecordBatch,
    key_col_indices: &[usize],
    existing_keys: &HashSet<CompositeRowKey>,
) -> Result<(Option<RecordBatch>, u64, u64)> {
    let nrows = deduped_incoming.num_rows();
    if nrows == 0 {
        return Ok((None, 0, 0));
    }
    if existing_keys.is_empty() {
        return Ok((Some(deduped_incoming.clone()), nrows as u64, 0));
    }
    let inc_keys = extract_batch_composite_keys(deduped_incoming, key_col_indices);
    let mut keep_flags = Vec::with_capacity(nrows);
    let mut inserted = 0u64;
    let mut skipped = 0u64;
    for k in &inc_keys {
        if existing_keys.contains(k) {
            keep_flags.push(false);
            skipped += 1;
        } else {
            keep_flags.push(true);
            inserted += 1;
        }
    }
    if inserted == 0 {
        return Ok((None, 0, skipped));
    }
    if skipped == 0 {
        return Ok((Some(deduped_incoming.clone()), inserted, 0));
    }
    let mask = BooleanArray::from(keep_flags);
    let filtered = arrow_filter_batch(deduped_incoming, &mask)
        .map_err(|e| Error::Cache(format!("AppendBy filter_record_batch failed: {e}")))?;
    Ok((Some(filtered), inserted, skipped))
}

/// Stateful upsert coordinator for [`WriteMode::MergeBy`] across single-file, multi-part folder,
/// `DramTable`, and Apache Iceberg v3 tables.
///
/// Tracks which incoming keys matched existing rows and preserves values of unmentioned target
/// columns on matched keys when `preserve_unmentioned == true`!
pub struct MergeByPlanner {
    evolved_schema: Arc<Schema>,
    deduped_incoming: RecordBatch,
    key_col_indices: Vec<usize>,
    incoming_key_to_row: HashMap<CompositeRowKey, usize>,
    matched_incoming: Vec<bool>,
    /// Indices in `evolved_schema` that were NOT present in the caller's raw incoming batches.
    unmentioned_col_indices: Vec<usize>,
    /// For each unmentioned column `u_pos` (indexing `unmentioned_col_indices`), stores
    /// `(existing_batch, existing_row)` per matched incoming row index so we can splice preserved cells!
    preserved_sources: Vec<Option<(RecordBatch, usize)>>,
}

/// Result of inspecting one existing chunk / part-file `RecordBatch` against a [`MergeByPlanner`].
pub enum ExistingPartMergeOutcome {
    /// Zero rows in this part/chunk matched any incoming `by` key -> leave part untouched on disk/RAM!
    Untouched,
    /// `matched_rows` matched incoming `by` keys; `surviving_existing` holds the remaining unmatched rows (if any),
    /// and `matched_existing_row_indices` lists the 0-based row positions in the scanned batch that matched.
    Matched {
        surviving_existing: Option<RecordBatch>,
        matched_rows: u64,
        matched_existing_row_indices: Vec<usize>,
    },
}

impl MergeByPlanner {
    pub fn new(
        evolved_schema: Arc<Schema>,
        deduped_incoming: RecordBatch,
        by: &BySelector,
        mentioned_raw_columns: &HashSet<String>,
        preserve_unmentioned: bool,
    ) -> Result<Self> {
        let (_, key_col_indices) = resolve_by_columns(evolved_schema.as_ref(), &by.columns)?;
        let inc_keys = extract_batch_composite_keys(&deduped_incoming, &key_col_indices);
        let nrows = deduped_incoming.num_rows();
        let mut incoming_key_to_row = HashMap::with_capacity(nrows);
        for (r, k) in inc_keys.into_iter().enumerate() {
            incoming_key_to_row.insert(k, r);
        }

        let mut unmentioned_col_indices = Vec::new();
        if preserve_unmentioned {
            for (c_idx, field) in evolved_schema.fields().iter().enumerate() {
                if key_col_indices.contains(&c_idx) {
                    continue;
                }
                let was_mentioned = mentioned_raw_columns.iter().any(|raw_name| {
                    raw_name == field.name()
                        || raw_name.eq_ignore_ascii_case(field.name())
                        || (!crate::table::schema_ops::to_snake_case(raw_name).is_empty()
                            && crate::table::schema_ops::to_snake_case(raw_name)
                                == crate::table::schema_ops::to_snake_case(field.name()))
                });
                if !was_mentioned {
                    unmentioned_col_indices.push(c_idx);
                }
            }
        }

        Ok(Self {
            evolved_schema,
            deduped_incoming,
            key_col_indices,
            incoming_key_to_row,
            matched_incoming: vec![false; nrows],
            unmentioned_col_indices,
            preserved_sources: vec![None; nrows],
        })
    }

    pub fn key_col_indices(&self) -> &[usize] {
        &self.key_col_indices
    }

    /// Inspects one existing `RecordBatch` against incoming keys:
    /// - Returns [`ExistingPartMergeOutcome::Untouched`] if zero keys match (enabling O(1) untouched part skipping!).
    /// - Otherwise records preserved unmentioned columns and returns surviving unmatched rows.
    pub fn inspect_existing_batch(
        &mut self,
        existing_raw: &RecordBatch,
    ) -> Result<ExistingPartMergeOutcome> {
        if existing_raw.num_rows() == 0 {
            return Ok(ExistingPartMergeOutcome::Untouched);
        }
        let existing = if existing_raw.schema().as_ref() == self.evolved_schema.as_ref() {
            existing_raw.clone()
        } else {
            align_existing_batch_to_schema(existing_raw, &self.evolved_schema)?
        };

        let ex_keys = extract_batch_composite_keys(&existing, &self.key_col_indices);
        let mut keep_flags = Vec::with_capacity(existing.num_rows());
        let mut matched_indices = Vec::new();

        for (ex_row, key) in ex_keys.into_iter().enumerate() {
            if let Some(&inc_row) = self.incoming_key_to_row.get(&key) {
                keep_flags.push(false);
                matched_indices.push(ex_row);
                self.matched_incoming[inc_row] = true;
                if !self.unmentioned_col_indices.is_empty() {
                    self.preserved_sources[inc_row] = Some((existing.clone(), ex_row));
                }
            } else {
                keep_flags.push(true);
            }
        }

        if matched_indices.is_empty() {
            return Ok(ExistingPartMergeOutcome::Untouched);
        }

        let matched_rows = matched_indices.len() as u64;
        let surviving_existing = if matched_indices.len() == existing.num_rows() {
            None
        } else {
            let mask = BooleanArray::from(keep_flags);
            let fb = arrow_filter_batch(&existing, &mask)
                .map_err(|e| Error::Cache(format!("MergeBy existing filter failed: {e}")))?;
            (fb.num_rows() > 0).then_some(fb)
        };

        Ok(ExistingPartMergeOutcome::Matched {
            surviving_existing,
            matched_rows,
            matched_existing_row_indices: matched_indices,
        })
    }

    /// Builds an exact `Expression` predicate matching only the incoming key tuples that actually
    /// matched at least one existing row (used by Apache Iceberg v3 to emit row-level `DeletionVector`s!).
    pub fn build_matched_keys_predicate(&self) -> Option<Expression> {
        let mut or_clauses = Vec::new();
        for (inc_row, &was_matched) in self.matched_incoming.iter().enumerate() {
            if !was_matched {
                continue;
            }
            let mut and_terms = Vec::with_capacity(self.key_col_indices.len());
            for &k_idx in &self.key_col_indices {
                let col_name = self.evolved_schema.field(k_idx).name();
                let col_arr = self.deduped_incoming.column(k_idx).as_ref();
                let lit = if let Some(fsb) = col_arr.as_any().downcast_ref::<FixedSizeBinaryArray>()
                {
                    if fsb.is_null(inc_row) {
                        LiteralValue::Null
                    } else if fsb.value_length() == 16 {
                        uuid::Uuid::from_slice(fsb.value(inc_row))
                            .map(|u| LiteralValue::Utf8(u.to_string()))
                            .unwrap_or_else(|_| extract_literal_at(col_arr, inc_row))
                    } else {
                        extract_literal_at(col_arr, inc_row)
                    }
                } else {
                    extract_literal_at(col_arr, inc_row)
                };
                and_terms.push(make_col_eq_lit(col_name, lit));
            }
            if let Some(row_pred) = fold_binary_chain(and_terms, BinaryOp::And) {
                or_clauses.push(row_pred);
            }
        }
        fold_binary_chain(or_clauses, BinaryOp::Or)
    }

    /// Produces `(final_upserted_incoming_batch, rows_updated, rows_inserted)`, splicing any
    /// preserved unmentioned existing column values onto matched rows!
    pub fn finalize(self) -> Result<(RecordBatch, u64, u64)> {
        let nrows = self.deduped_incoming.num_rows();
        let rows_updated = self.matched_incoming.iter().filter(|&&m| m).count() as u64;
        let rows_inserted = (nrows as u64).saturating_sub(rows_updated);

        if rows_updated == 0 || self.unmentioned_col_indices.is_empty() {
            return Ok((self.deduped_incoming, rows_updated, rows_inserted));
        }

        // Splice preserved unmentioned columns via 1-row slices + `concat`!
        let mut out_cols: Vec<ArrayRef> = self.deduped_incoming.columns().to_vec();
        for &col_idx in &self.unmentioned_col_indices {
            let inc_col = self.deduped_incoming.column(col_idx);
            let mut row_slices: Vec<ArrayRef> = Vec::with_capacity(nrows);
            for r in 0..nrows {
                if let Some((ref ex_batch, ex_row)) = self.preserved_sources[r] {
                    row_slices.push(ex_batch.column(col_idx).slice(ex_row, 1));
                } else {
                    row_slices.push(inc_col.slice(r, 1));
                }
            }
            let slice_refs: Vec<&dyn Array> = row_slices.iter().map(|a| a.as_ref()).collect();
            let spliced = arrow_select::concat::concat(&slice_refs)
                .map_err(|e| Error::Cache(format!("MergeBy column splice failed: {e}")))?;
            out_cols[col_idx] = spliced;
        }

        let mut opts = RecordBatchOptions::new();
        opts = opts.with_row_count(Some(nrows));
        let final_batch =
            RecordBatch::try_new_with_options(self.evolved_schema, out_cols, &opts)
                .map_err(|e| Error::Cache(format!("MergeBy final batch build failed: {e}")))?;
        Ok((final_batch, rows_updated, rows_inserted))
    }
}

/// Computes effective [`TableReadOptions`] when `options.by` is provided:
/// - Synthesizes any `BySelector` range bounds (`range_min` / `range_max`) or `predicate` into
///   `effective.filter` so downstream Parquet / `DramTable` / Iceberg v3 readers push it down!
/// - When `by.deduplicate_on_read` is active and `options.projection` omits `by.columns` or `by.order_by`,
///   temporarily widens `inner_opts.projection` (and defers `limit`) so [`apply_read_by_postprocess`]
///   can deduplicate accurately before projecting and limiting!
pub fn prepare_read_options_for_by(
    table_schema: Option<&Schema>,
    options: &TableReadOptions,
) -> Result<(TableReadOptions, bool)> {
    let Some(ref by) = options.by else {
        return Ok((options.clone(), false));
    };

    let mut eff = options.clone();
    let mut by_filters: Vec<Expression> = Vec::new();
    if let Some(ref f) = options.filter {
        by_filters.push(f.clone());
    }
    if let Some(ref p) = by.predicate {
        by_filters.push(p.clone());
    }
    if (by.range_min.is_some() || by.range_max.is_some()) && !by.columns.is_empty() {
        let raw_col = by.columns.last().unwrap();
        let resolved_col = match table_schema {
            Some(sch) => resolve_column_index(sch, raw_col)
                .map(|i| sch.field(i).name().clone())
                .unwrap_or_else(|| raw_col.clone()),
            None => raw_col.clone(),
        };
        by_filters.push(make_column_range_expr(
            &resolved_col,
            by.range_min.clone(),
            by.range_max.clone(),
        ));
    }
    if !by_filters.is_empty() {
        eff.filter = fold_binary_chain(by_filters, BinaryOp::And);
    }

    let needs_dedup = by.deduplicate_on_read && !by.columns.is_empty();
    if needs_dedup {
        // Defer `limit` until AFTER `by` deduplication!
        eff.limit = None;
        if let Some(ref proj) = eff.projection {
            let mut widened = proj.clone();
            for c in &by.columns {
                if !widened.iter().any(|p| p.eq_ignore_ascii_case(c)) {
                    widened.push(c.clone());
                }
            }
            if let Some(ref ob) = by.order_by {
                if !widened.iter().any(|p| p.eq_ignore_ascii_case(ob)) {
                    widened.push(ob.clone());
                }
            }
            eff.projection = Some(widened);
        }
    }

    Ok((eff, needs_dedup))
}

/// Wraps a raw `RecordBatchStream` with `BySelector` key deduplication (`by.deduplicate_on_read`),
/// restoring the caller's requested `projection` and `limit` afterward!
pub fn wrap_stream_with_read_by_dedup(
    mut stream_in: RecordBatchStream,
    original_options: &TableReadOptions,
) -> RecordBatchStream {
    let Some(by) = original_options.by.clone() else {
        return stream_in;
    };
    if !by.deduplicate_on_read || by.columns.is_empty() {
        return stream_in;
    }

    let requested_proj = original_options.projection.clone();
    let requested_limit = original_options.limit;
    let batch_size = original_options.batch_size.max(1);

    // Fast streaming O(1)-latency path when `keep == First` and `order_by.is_none()`!
    if by.keep == ByKeepStrategy::First && by.order_by.is_none() {
        let mut seen: HashSet<CompositeRowKey> = HashSet::new();
        let mut emitted_rows = 0usize;

        let fast_stream = stream::poll_fn(move |cx| {
            loop {
                if let Some(lim) = requested_limit {
                    if emitted_rows >= lim {
                        return std::task::Poll::Ready(None);
                    }
                }
                match stream_in.as_mut().poll_next(cx) {
                    std::task::Poll::Pending => return std::task::Poll::Pending,
                    std::task::Poll::Ready(None) => return std::task::Poll::Ready(None),
                    std::task::Poll::Ready(Some(Err(e))) => {
                        return std::task::Poll::Ready(Some(Err(e)));
                    }
                    std::task::Poll::Ready(Some(Ok(batch))) => {
                        if batch.num_rows() == 0 {
                            continue;
                        }
                        let (_, key_idx) = match resolve_by_columns(batch.schema().as_ref(), &by.columns) {
                            Ok(v) => v,
                            Err(e) => return std::task::Poll::Ready(Some(Err(e))),
                        };
                        let keys = extract_batch_composite_keys(&batch, &key_idx);
                        let mut mask_vec = Vec::with_capacity(keys.len());
                        let mut kept = 0usize;
                        for k in keys {
                            if seen.insert(k) {
                                mask_vec.push(true);
                                kept += 1;
                            } else {
                                mask_vec.push(false);
                            }
                        }
                        if kept == 0 {
                            continue;
                        }
                        let mut fb = if kept == batch.num_rows() {
                            batch
                        } else {
                            match arrow_filter_batch(&batch, &BooleanArray::from(mask_vec)) {
                                Ok(b) => b,
                                Err(e) => {
                                    return std::task::Poll::Ready(Some(Err(Error::Cache(
                                        format!("read by-dedup filter failed: {e}"),
                                    ))));
                                }
                            }
                        };
                        if let Some(ref cols) = requested_proj {
                            let (proj_sch, _) = match crate::table::schema_ops::resolve_projection_indices(
                                fb.schema().as_ref(),
                                cols,
                            ) {
                                Ok(p) => p,
                                Err(e) => return std::task::Poll::Ready(Some(Err(e))),
                            };
                            if fb.schema().as_ref() != proj_sch.as_ref() {
                                fb = match align_existing_batch_to_schema(&fb, &proj_sch) {
                                    Ok(b) => b,
                                    Err(e) => return std::task::Poll::Ready(Some(Err(e))),
                                };
                            }
                        }
                        if let Some(lim) = requested_limit {
                            let rem = lim.saturating_sub(emitted_rows);
                            if fb.num_rows() > rem {
                                fb = fb.slice(0, rem);
                            }
                        }
                        emitted_rows += fb.num_rows();
                        return std::task::Poll::Ready(Some(Ok(fb)));
                    }
                }
            }
        });
        return Box::pin(fast_stream);
    }

    // General path (`keep == Last` or `order_by.is_some()`): collect & deduplicate globally across stream
    Box::pin(
        stream::once(async move {
            let mut batches = Vec::new();
            while let Some(item) = stream_in.next().await {
                let b = item?;
                if b.num_rows() > 0 {
                    batches.push(b);
                }
            }
            if batches.is_empty() {
                return Ok::<Vec<Result<RecordBatch>>, Error>(Vec::new());
            }
            let sch = batches[0].schema();
            let (deduped_opt, _) = deduplicate_batches_by(&sch, &batches, &by)?;
            let Some(mut deduped) = deduped_opt else {
                return Ok(Vec::new());
            };
            if let Some(ref cols) = requested_proj {
                let (proj_sch, _) =
                    crate::table::schema_ops::resolve_projection_indices(deduped.schema().as_ref(), cols)?;
                if deduped.schema().as_ref() != proj_sch.as_ref() {
                    deduped = align_existing_batch_to_schema(&deduped, &proj_sch)?;
                }
            }
            if let Some(lim) = requested_limit {
                if deduped.num_rows() > lim {
                    deduped = deduped.slice(0, lim);
                }
            }
            Ok(chunk_record_batch(&deduped, batch_size)
                .into_iter()
                .map(Ok)
                .collect())
        })
        .flat_map(|res| match res {
            Ok(vec) => stream::iter(vec),
            Err(e) => stream::iter(vec![Err(e)]),
        }),
    )
}
