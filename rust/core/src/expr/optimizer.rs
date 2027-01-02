//! Expression Simplifier, Constant Folder, Three-Valued Zone-Map Pruner (`PruningVerdict`),
//! and Apache Iceberg v3 Pushdown Query Planner (`IcebergPushdownPlan`).

use std::collections::BTreeSet;

use arrow_schema::{DataType, Schema, TimeUnit};
use chrono::{DateTime, NaiveDate, NaiveDateTime};
use serde_json::Value as JsonValue;

use crate::expr::ast::{
    BaseExpression, BinaryOp, Expression, FilterExpr, GroupExpr, LimitExpr, LiteralValue,
    ProjectExpr, PruningVerdict, SelectExpr, SortExpr, SortOrder, UnaryOp, ViewExpr,
};
use crate::iceberg::{ChunkZoneStats, IcebergScanRequest, normalize_branch_name, normalize_to_nanos};
use crate::memory::{ContextCategory, MemoryRecordKind};

/// Compiled pushdown execution plan for running an `Expression` against `IcebergTable`.
#[derive(Debug, Clone)]
pub struct IcebergPushdownPlan {
    /// Simplified expression to execute over the projected Arrow stream.
    pub simplified_expr: Expression,
    /// Storage-level Iceberg scan request (branch, time-travel, partition/bitmap bounds, column projection).
    pub scan: IcebergScanRequest,
    /// Simplified row-level/chunk-level filter predicate (`WHERE`), if any.
    pub filter: Option<Expression>,
    /// Projected column indices in the table's full Arrow `Schema` (`None` = all columns).
    pub projected_indices: Option<Vec<usize>>,
    /// Projected column names corresponding to `projected_indices`.
    pub projected_columns: Vec<String>,
    /// Exact early-stop row budget (`limit + offset`) when query has no `ORDER BY`, `GROUP BY`, `DISTINCT`, or aggregates.
    pub unordered_early_limit: Option<usize>,
    /// Exact hour-partition watermark Top-K budget (`(descending, limit + offset)`) when sorting purely by `timestamp_col`!
    pub timestamp_top_k_early_limit: Option<(bool, usize)>,
}

// =============================================================================
// 1. Domain Enum Name <-> Compact UInt8 Code Resolution
// =============================================================================

/// Maps human-readable domain enum names (`'coding'`, `'assistant_turn'`, `'train'`) to their
/// compact `UInt8` codes when targeting integer-encoded Yggdryl columns (`category`, `record_kind`, `train_split`).
pub fn resolve_domain_enum_code(
    col_name: &str,
    lit: &LiteralValue,
    schema: Option<&Schema>,
) -> Option<u8> {
    let col_lower = col_name.trim().to_ascii_lowercase();
    if let Some(sch) = schema {
        if let Ok(field) = sch.field_with_name(col_name).or_else(|_| {
            sch.fields()
                .iter()
                .find(|f| f.name().eq_ignore_ascii_case(col_name))
                .map(|f| f.as_ref())
                .ok_or(arrow_schema::ArrowError::SchemaError(String::new()))
        }) {
            if !matches!(
                field.data_type(),
                DataType::UInt8
                    | DataType::UInt16
                    | DataType::UInt32
                    | DataType::UInt64
                    | DataType::Int8
                    | DataType::Int16
                    | DataType::Int32
                    | DataType::Int64
            ) {
                return None;
            }
        }
    }

    if let Some(i) = lit.as_i64() {
        if (0..=30).contains(&i) {
            return Some(i as u8);
        }
    }

    let LiteralValue::Utf8(s) = lit else {
        return None;
    };
    let norm = s.trim().to_ascii_lowercase().replace('-', "_");

    match col_lower.as_str() {
        "category" => match norm.as_str() {
            "coding" | "code" => Some(ContextCategory::Coding.to_code()),
            "reasoning" | "reason" => Some(ContextCategory::Reasoning.to_code()),
            "math" | "mathematics" => Some(ContextCategory::Math.to_code()),
            "system_ops" | "systemops" | "sysops" | "devops" => {
                Some(ContextCategory::SystemOps.to_code())
            }
            "knowledge" | "facts" => Some(ContextCategory::Knowledge.to_code()),
            "conversation" | "chat" => Some(ContextCategory::Conversation.to_code()),
            "self_improvement" | "selfimprovement" | "self_improve" => {
                Some(ContextCategory::SelfImprovement.to_code())
            }
            _ => None,
        },
        "record_kind" | "kind" => match norm.as_str() {
            "memory" => Some(MemoryRecordKind::Memory.to_code()),
            "user_turn" | "user" => Some(MemoryRecordKind::UserTurn.to_code()),
            "assistant_turn" | "assistant" => Some(MemoryRecordKind::AssistantTurn.to_code()),
            "tool_call" => Some(MemoryRecordKind::ToolCall.to_code()),
            "tool_result" => Some(MemoryRecordKind::ToolResult.to_code()),
            "critique" => Some(MemoryRecordKind::Critique.to_code()),
            "correction" => Some(MemoryRecordKind::Correction.to_code()),
            "reflection" => Some(MemoryRecordKind::Reflection.to_code()),
            "a2a_wire" | "a2a" => Some(MemoryRecordKind::A2AWire.to_code()),
            "benchmark" => Some(MemoryRecordKind::Benchmark.to_code()),
            "checkpoint" => Some(MemoryRecordKind::Checkpoint.to_code()),
            "compacted_digest" | "digest" => Some(MemoryRecordKind::CompactedDigest.to_code()),
            _ => None,
        },
        "train_split" | "split" => match norm.as_str() {
            "train" => Some(0),
            "validation" | "val" => Some(1),
            "test" => Some(2),
            "none" | "excluded" => Some(3),
            _ => None,
        },
        _ => None,
    }
}

/// Parses a `LiteralValue` (epoch integer OR ISO-8601 / RFC-3339 date/datetime string) into 64-bit UTC nanoseconds.
pub fn parse_literal_timestamp_ns(lit: &LiteralValue) -> Option<i64> {
    match lit {
        LiteralValue::TimestampNs(ns) => Some(*ns),
        LiteralValue::Int64(v) => Some(normalize_to_nanos(*v)),
        LiteralValue::UInt64(u) => i64::try_from(*u).ok().map(normalize_to_nanos),
        LiteralValue::Utf8(s) => parse_str_timestamp_ns(s),
        _ => None,
    }
}

/// Parses an ISO-8601 / RFC-3339 string or numeric string into 64-bit UTC nanoseconds.
pub fn parse_str_timestamp_ns(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(v) = s.parse::<i64>() {
        return Some(normalize_to_nanos(v));
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return dt.timestamp_nanos_opt();
    }
    for fmt in [
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M:%S",
    ] {
        if let Ok(ndt) = NaiveDateTime::parse_from_str(s, fmt) {
            return ndt.and_utc().timestamp_nanos_opt();
        }
    }
    if let Ok(nd) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        if let Some(ndt) = nd.and_hms_opt(0, 0, 0) {
            return ndt.and_utc().timestamp_nanos_opt();
        }
    }
    None
}

// =============================================================================
// 2. Algebraic Simplifier & Constant Folder
// =============================================================================

/// Recursively simplifies and constant-folds an `Expression`.
pub fn simplify_expr(expr: &Expression) -> Expression {
    match expr {
        Expression::Select(s) => Expression::Select(Box::new(SelectExpr {
            distinct: s.distinct,
            projections: s.projections.iter().map(simplify_expr).collect(),
            from: s.from.as_ref().map(|f| Box::new(simplify_expr(f))),
            filter: s.filter.as_ref().map(|f| Box::new(simplify_expr(f))),
            group_by: s.group_by.iter().map(simplify_expr).collect(),
            having: s.having.as_ref().map(|h| Box::new(simplify_expr(h))),
            order_by: s
                .order_by
                .iter()
                .map(|o| SortOrder {
                    expr: simplify_expr(&o.expr),
                    ascending: o.ascending,
                    nulls_first: o.nulls_first,
                })
                .collect(),
            limit: s.limit,
            offset: s.offset,
        })),
        Expression::Filter(f) => Expression::Filter(Box::new(FilterExpr {
            input: f.input.as_ref().map(|i| Box::new(simplify_expr(i))),
            predicate: Box::new(simplify_expr(&f.predicate)),
        })),
        Expression::Group(g) => Expression::Group(Box::new(GroupExpr {
            input: g.input.as_ref().map(|i| Box::new(simplify_expr(i))),
            keys: g.keys.iter().map(simplify_expr).collect(),
            aggregates: g.aggregates.iter().map(simplify_expr).collect(),
            having: g.having.as_ref().map(|h| Box::new(simplify_expr(h))),
        })),
        Expression::View(v) => Expression::View(Box::new(ViewExpr {
            name: v.name.clone(),
            query: Box::new(simplify_expr(&v.query)),
            materialized: v.materialized,
        })),
        Expression::Project(p) => Expression::Project(Box::new(ProjectExpr {
            input: p.input.as_ref().map(|i| Box::new(simplify_expr(i))),
            exprs: p.exprs.iter().map(simplify_expr).collect(),
        })),
        Expression::Sort(s) => Expression::Sort(Box::new(SortExpr {
            input: s.input.as_ref().map(|i| Box::new(simplify_expr(i))),
            order_by: s
                .order_by
                .iter()
                .map(|o| SortOrder {
                    expr: simplify_expr(&o.expr),
                    ascending: o.ascending,
                    nulls_first: o.nulls_first,
                })
                .collect(),
        })),
        Expression::Limit(l) => Expression::Limit(Box::new(LimitExpr {
            input: l.input.as_ref().map(|i| Box::new(simplify_expr(i))),
            limit: l.limit,
            offset: l.offset,
        })),
        Expression::Alias { expr: inner, alias } => Expression::Alias {
            expr: Box::new(simplify_expr(inner)),
            alias: alias.clone(),
        },
        Expression::Unary { op, expr: inner } => {
            let simp = simplify_expr(inner);
            match (op, &simp) {
                (UnaryOp::Not, Expression::Unary { op: UnaryOp::Not, expr: twice }) => {
                    *twice.clone()
                }
                (UnaryOp::Not, Expression::Literal { value: LiteralValue::Bool(b) }) => {
                    Expression::lit_bool(!b)
                }
                (UnaryOp::Not, Expression::Literal { value: LiteralValue::Null }) => {
                    Expression::null()
                }
                (UnaryOp::Neg, Expression::Literal { value: LiteralValue::Int64(v) }) => {
                    Expression::lit_i64(v.wrapping_neg())
                }
                (UnaryOp::Neg, Expression::Literal { value: LiteralValue::Float64(v) }) => {
                    Expression::lit_f64(-v)
                }
                (UnaryOp::IsNull, Expression::Literal { value }) => {
                    Expression::lit_bool(value.is_null())
                }
                (UnaryOp::IsNotNull, Expression::Literal { value }) => {
                    Expression::lit_bool(!value.is_null())
                }
                (UnaryOp::IsTrue, Expression::Literal { value }) => {
                    Expression::lit_bool(matches!(value, LiteralValue::Bool(true)))
                }
                (UnaryOp::IsFalse, Expression::Literal { value }) => {
                    Expression::lit_bool(matches!(value, LiteralValue::Bool(false)))
                }
                _ => Expression::Unary {
                    op: *op,
                    expr: Box::new(simp),
                },
            }
        }
        Expression::Binary { left, op, right } => {
            let l = simplify_expr(left);
            let r = simplify_expr(right);

            // Boolean short-circuit absorption
            match op {
                BinaryOp::And => {
                    if matches!(&l, Expression::Literal { value: LiteralValue::Bool(false) })
                        || matches!(&r, Expression::Literal { value: LiteralValue::Bool(false) })
                    {
                        return Expression::lit_bool(false);
                    }
                    if matches!(&l, Expression::Literal { value: LiteralValue::Bool(true) }) {
                        return r;
                    }
                    if matches!(&r, Expression::Literal { value: LiteralValue::Bool(true) }) {
                        return l;
                    }
                }
                BinaryOp::Or => {
                    if matches!(&l, Expression::Literal { value: LiteralValue::Bool(true) })
                        || matches!(&r, Expression::Literal { value: LiteralValue::Bool(true) })
                    {
                        return Expression::lit_bool(true);
                    }
                    if matches!(&l, Expression::Literal { value: LiteralValue::Bool(false) }) {
                        return r;
                    }
                    if matches!(&r, Expression::Literal { value: LiteralValue::Bool(false) }) {
                        return l;
                    }
                }
                _ => {}
            }

            // Literal-on-literal folding
            if let (
                Expression::Literal { value: lv },
                Expression::Literal { value: rv },
            ) = (&l, &r)
            {
                if let Some(folded) = fold_binary_literals(lv, *op, rv) {
                    return Expression::Literal { value: folded };
                }
            }

            Expression::Binary {
                left: Box::new(l),
                op: *op,
                right: Box::new(r),
            }
        }
        Expression::Between {
            expr: target,
            low,
            high,
            negated,
        } => {
            let t = simplify_expr(target);
            let lo = simplify_expr(low);
            let hi = simplify_expr(high);
            if let (
                Expression::Literal { value: tv },
                Expression::Literal { value: lov },
                Expression::Literal { value: hiv },
            ) = (&t, &lo, &hi)
            {
                if tv.is_null() || lov.is_null() || hiv.is_null() {
                    return Expression::null();
                }
                if let (Some(ge), Some(le)) = (
                    compare_literals(tv, lov).map(|ord| ord.is_ge()),
                    compare_literals(tv, hiv).map(|ord| ord.is_le()),
                ) {
                    let inside = ge && le;
                    return Expression::lit_bool(if *negated { !inside } else { inside });
                }
            }
            Expression::Between {
                expr: Box::new(t),
                low: Box::new(lo),
                high: Box::new(hi),
                negated: *negated,
            }
        }
        Expression::InList {
            expr: target,
            list,
            negated,
        } => {
            let t = simplify_expr(target);
            let items: Vec<Expression> = list.iter().map(simplify_expr).collect();
            if items.is_empty() {
                return Expression::lit_bool(*negated);
            }
            Expression::InList {
                expr: Box::new(t),
                list: items,
                negated: *negated,
            }
        }
        Expression::Like {
            expr: target,
            pattern,
            case_insensitive,
            negated,
        } => Expression::Like {
            expr: Box::new(simplify_expr(target)),
            pattern: pattern.clone(),
            case_insensitive: *case_insensitive,
            negated: *negated,
        },
        Expression::Cast {
            expr: target,
            target_type,
        } => Expression::Cast {
            expr: Box::new(simplify_expr(target)),
            target_type: target_type.clone(),
        },
        Expression::Case {
            operand,
            when_then,
            else_expr,
        } => {
            let op = operand.as_ref().map(|o| Box::new(simplify_expr(o)));
            let branches: Vec<(Expression, Expression)> = when_then
                .iter()
                .map(|(w, t)| (simplify_expr(w), simplify_expr(t)))
                .collect();
            let el = else_expr.as_ref().map(|e| Box::new(simplify_expr(e)));
            if op.is_none() {
                if let Some((
                    Expression::Literal {
                        value: LiteralValue::Bool(true),
                    },
                    then_expr,
                )) = branches.first()
                {
                    return then_expr.clone();
                }
            }
            Expression::Case {
                operand: op,
                when_then: branches,
                else_expr: el,
            }
        }
        Expression::Function {
            name,
            args,
            distinct,
        } => {
            let sargs: Vec<Expression> = args.iter().map(simplify_expr).collect();
            let upper = name.to_ascii_uppercase();
            if upper == "TIMESTAMP_NS" && sargs.len() == 1 {
                if let Expression::Literal { value } = &sargs[0] {
                    if let Some(ns) = parse_literal_timestamp_ns(value) {
                        return Expression::lit_ts_ns(ns);
                    }
                }
            }
            Expression::Function {
                name: name.clone(),
                args: sargs,
                distinct: *distinct,
            }
        }
        other => other.clone(),
    }
}

fn fold_binary_literals(l: &LiteralValue, op: BinaryOp, r: &LiteralValue) -> Option<LiteralValue> {
    if l.is_null() || r.is_null() {
        return Some(LiteralValue::Null);
    }
    match op {
        BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod => {
            let is_float = matches!(l, LiteralValue::Float64(_))
                || matches!(r, LiteralValue::Float64(_))
                || op == BinaryOp::Div;
            if !is_float {
                if let (Some(li), Some(ri)) = (l.as_i64(), r.as_i64()) {
                    return match op {
                        BinaryOp::Add => li.checked_add(ri).map(LiteralValue::Int64),
                        BinaryOp::Sub => li.checked_sub(ri).map(LiteralValue::Int64),
                        BinaryOp::Mul => li.checked_mul(ri).map(LiteralValue::Int64),
                        BinaryOp::Mod if ri != 0 => Some(LiteralValue::Int64(li % ri)),
                        _ => None,
                    };
                }
            }
            let (lf, rf) = (l.as_f64()?, r.as_f64()?);
            match op {
                BinaryOp::Add => Some(LiteralValue::Float64(lf + rf)),
                BinaryOp::Sub => Some(LiteralValue::Float64(lf - rf)),
                BinaryOp::Mul => Some(LiteralValue::Float64(lf * rf)),
                BinaryOp::Div if rf != 0.0 => Some(LiteralValue::Float64(lf / rf)),
                BinaryOp::Mod if rf != 0.0 => Some(LiteralValue::Float64(lf % rf)),
                _ => None,
            }
        }
        BinaryOp::Concat => Some(LiteralValue::Utf8(format!(
            "{}{}",
            l.as_str_cow()?,
            r.as_str_cow()?
        ))),
        BinaryOp::And => Some(LiteralValue::Bool(l.as_bool()? && r.as_bool()?)),
        BinaryOp::Or => Some(LiteralValue::Bool(l.as_bool()? || r.as_bool()?)),
        BinaryOp::Eq
        | BinaryOp::NotEq
        | BinaryOp::Lt
        | BinaryOp::LtEq
        | BinaryOp::Gt
        | BinaryOp::GtEq => {
            let ord = compare_literals(l, r)?;
            let res = match op {
                BinaryOp::Eq => ord.is_eq(),
                BinaryOp::NotEq => ord.is_ne(),
                BinaryOp::Lt => ord.is_lt(),
                BinaryOp::LtEq => ord.is_le(),
                BinaryOp::Gt => ord.is_gt(),
                BinaryOp::GtEq => ord.is_ge(),
                _ => unreachable!(),
            };
            Some(LiteralValue::Bool(res))
        }
    }
}

/// Type-aware total ordering comparison between two non-null literals.
pub fn compare_literals(a: &LiteralValue, b: &LiteralValue) -> Option<std::cmp::Ordering> {
    if a.is_null() || b.is_null() {
        return None;
    }
    match (a, b) {
        (LiteralValue::Bool(x), LiteralValue::Bool(y)) => Some(x.cmp(y)),
        (LiteralValue::Int64(x), LiteralValue::Int64(y)) => Some(x.cmp(y)),
        (LiteralValue::TimestampNs(x), LiteralValue::TimestampNs(y)) => Some(x.cmp(y)),
        (LiteralValue::TimestampNs(x), other) => {
            let y = parse_literal_timestamp_ns(other)?;
            Some(x.cmp(&y))
        }
        (other, LiteralValue::TimestampNs(y)) => {
            let x = parse_literal_timestamp_ns(other)?;
            Some(x.cmp(y))
        }
        (LiteralValue::UInt64(x), LiteralValue::UInt64(y)) => Some(x.cmp(y)),
        (LiteralValue::Utf8(x), LiteralValue::Utf8(y)) => Some(x.cmp(y)),
        _ => {
            // Numeric cross-comparison
            if let (Some(xf), Some(yf)) = (a.as_f64(), b.as_f64()) {
                xf.partial_cmp(&yf)
            } else if let (Some(xs), Some(ys)) = (a.as_str_cow(), b.as_str_cow()) {
                Some(xs.cmp(&ys))
            } else {
                None
            }
        }
    }
}

// =============================================================================
// 3. Three-Valued Zone-Map & Partition Bitmap Pruner (`PruningVerdict`)
// =============================================================================

/// Evaluates whether an Iceberg/Table chunk with `stats` can be skipped with ZERO I/O!
pub fn prune_chunk_stats(
    expr: &Expression,
    stats: &ChunkZoneStats,
    schema: &Schema,
) -> PruningVerdict {
    if stats.record_count == 0 {
        return PruningVerdict::AlwaysFalse;
    }

    match expr {
        Expression::Select(s) => match &s.filter {
            Some(pred) => prune_chunk_stats(pred, stats, schema),
            None => PruningVerdict::AlwaysTrue,
        },
        Expression::Filter(f) => prune_chunk_stats(&f.predicate, stats, schema),
        Expression::View(v) => prune_chunk_stats(&v.query, stats, schema),
        Expression::Group(g) => g
            .input
            .as_ref()
            .map(|inp| prune_chunk_stats(inp, stats, schema))
            .unwrap_or(PruningVerdict::AlwaysTrue),
        Expression::Project(p) => p
            .input
            .as_ref()
            .map(|inp| prune_chunk_stats(inp, stats, schema))
            .unwrap_or(PruningVerdict::AlwaysTrue),
        Expression::Sort(s) => s
            .input
            .as_ref()
            .map(|inp| prune_chunk_stats(inp, stats, schema))
            .unwrap_or(PruningVerdict::AlwaysTrue),
        Expression::Limit(l) => l
            .input
            .as_ref()
            .map(|inp| prune_chunk_stats(inp, stats, schema))
            .unwrap_or(PruningVerdict::AlwaysTrue),
        Expression::Alias { expr: inner, .. } => prune_chunk_stats(inner, stats, schema),

        Expression::Literal { value } => match value.as_bool() {
            Some(true) => PruningVerdict::AlwaysTrue,
            Some(false) => PruningVerdict::AlwaysFalse,
            None => PruningVerdict::AlwaysFalse, // SQL `WHERE NULL` filters out all rows
        },

        // Bare boolean column (`WHERE is_training_ready`)
        Expression::Column { name } => prune_column_cmp(
            name,
            BinaryOp::Eq,
            &LiteralValue::Bool(true),
            stats,
            schema,
        ),

        Expression::Unary { op, expr: inner } => match op {
            UnaryOp::Not => {
                let v = prune_chunk_stats(inner, stats, schema);
                match v {
                    PruningVerdict::AlwaysTrue => PruningVerdict::AlwaysFalse,
                    PruningVerdict::AlwaysFalse => {
                        // Soundness check: `NOT FALSE` is `TRUE`, whereas `NOT NULL` is `NULL` (falsy).
                        // Only promote `AlwaysFalse -> AlwaysTrue` if every referenced column has 0 nulls!
                        let cols = inner.referenced_columns();
                        let zero_nulls = cols
                            .iter()
                            .all(|c| column_known_zero_nulls(c, stats, schema));
                        if zero_nulls {
                            PruningVerdict::AlwaysTrue
                        } else {
                            PruningVerdict::Maybe
                        }
                    }
                    PruningVerdict::Maybe => PruningVerdict::Maybe,
                }
            }
            UnaryOp::IsNull => {
                if let Some(col) = extract_direct_column(inner) {
                    if column_known_zero_nulls(col, stats, schema) {
                        return PruningVerdict::AlwaysFalse;
                    }
                    if let Some(&nc) = stats.column_nulls.get(col) {
                        if nc == stats.record_count {
                            return PruningVerdict::AlwaysTrue;
                        }
                    }
                }
                PruningVerdict::Maybe
            }
            UnaryOp::IsNotNull => {
                if let Some(col) = extract_direct_column(inner) {
                    if let Some(&nc) = stats.column_nulls.get(col) {
                        if nc == stats.record_count {
                            return PruningVerdict::AlwaysFalse;
                        }
                    }
                    if column_known_zero_nulls(col, stats, schema) {
                        return PruningVerdict::AlwaysTrue;
                    }
                }
                PruningVerdict::Maybe
            }
            UnaryOp::IsTrue => {
                let v = prune_chunk_stats(inner, stats, schema);
                if v == PruningVerdict::AlwaysFalse {
                    PruningVerdict::AlwaysFalse
                } else if v == PruningVerdict::AlwaysTrue {
                    PruningVerdict::AlwaysTrue
                } else {
                    PruningVerdict::Maybe
                }
            }
            UnaryOp::IsFalse => {
                if let Some(col) = extract_direct_column(inner) {
                    return prune_column_cmp(
                        col,
                        BinaryOp::Eq,
                        &LiteralValue::Bool(false),
                        stats,
                        schema,
                    );
                }
                PruningVerdict::Maybe
            }
            UnaryOp::Neg => PruningVerdict::Maybe,
        },

        Expression::Binary { left, op, right } => match op {
            BinaryOp::And => {
                let lv = prune_chunk_stats(left, stats, schema);
                if lv == PruningVerdict::AlwaysFalse {
                    return PruningVerdict::AlwaysFalse;
                }
                let rv = prune_chunk_stats(right, stats, schema);
                if rv == PruningVerdict::AlwaysFalse {
                    return PruningVerdict::AlwaysFalse;
                }
                if lv == PruningVerdict::AlwaysTrue && rv == PruningVerdict::AlwaysTrue {
                    PruningVerdict::AlwaysTrue
                } else {
                    PruningVerdict::Maybe
                }
            }
            BinaryOp::Or => {
                let lv = prune_chunk_stats(left, stats, schema);
                if lv == PruningVerdict::AlwaysTrue {
                    return PruningVerdict::AlwaysTrue;
                }
                let rv = prune_chunk_stats(right, stats, schema);
                if rv == PruningVerdict::AlwaysTrue {
                    return PruningVerdict::AlwaysTrue;
                }
                if lv == PruningVerdict::AlwaysFalse && rv == PruningVerdict::AlwaysFalse {
                    PruningVerdict::AlwaysFalse
                } else {
                    PruningVerdict::Maybe
                }
            }
            BinaryOp::Eq
            | BinaryOp::NotEq
            | BinaryOp::Lt
            | BinaryOp::LtEq
            | BinaryOp::Gt
            | BinaryOp::GtEq => {
                if let (Some(col), Some(lit)) =
                    (extract_direct_column(left), extract_literal(right))
                {
                    return prune_column_cmp(col, *op, &lit, stats, schema);
                }
                if let (Some(lit), Some(col)) =
                    (extract_literal(left), extract_direct_column(right))
                {
                    if let Some(flipped) = op.flip_comparison() {
                        return prune_column_cmp(col, flipped, &lit, stats, schema);
                    }
                }
                PruningVerdict::Maybe
            }
            _ => PruningVerdict::Maybe,
        },

        Expression::Between {
            expr: target,
            low,
            high,
            negated,
        } => {
            if let (Some(col), Some(lo), Some(hi)) = (
                extract_direct_column(target),
                extract_literal(low),
                extract_literal(high),
            ) {
                if !*negated {
                    let ge = prune_column_cmp(col, BinaryOp::GtEq, &lo, stats, schema);
                    if ge == PruningVerdict::AlwaysFalse {
                        return PruningVerdict::AlwaysFalse;
                    }
                    let le = prune_column_cmp(col, BinaryOp::LtEq, &hi, stats, schema);
                    if le == PruningVerdict::AlwaysFalse {
                        return PruningVerdict::AlwaysFalse;
                    }
                    if ge == PruningVerdict::AlwaysTrue && le == PruningVerdict::AlwaysTrue {
                        return PruningVerdict::AlwaysTrue;
                    }
                } else {
                    let lt = prune_column_cmp(col, BinaryOp::Lt, &lo, stats, schema);
                    let gt = prune_column_cmp(col, BinaryOp::Gt, &hi, stats, schema);
                    if lt == PruningVerdict::AlwaysTrue || gt == PruningVerdict::AlwaysTrue {
                        return PruningVerdict::AlwaysTrue;
                    }
                    if lt == PruningVerdict::AlwaysFalse && gt == PruningVerdict::AlwaysFalse {
                        return PruningVerdict::AlwaysFalse;
                    }
                }
            }
            PruningVerdict::Maybe
        }

        Expression::InList {
            expr: target,
            list,
            negated,
        } => {
            let Some(col) = extract_direct_column(target) else {
                return PruningVerdict::Maybe;
            };
            let mut lits = Vec::with_capacity(list.len());
            for item in list {
                let Some(l) = extract_literal(item) else {
                    return PruningVerdict::Maybe;
                };
                lits.push(l);
            }
            if !*negated {
                let mut any_maybe = false;
                for lit in &lits {
                    match prune_column_cmp(col, BinaryOp::Eq, lit, stats, schema) {
                        PruningVerdict::AlwaysTrue => return PruningVerdict::AlwaysTrue,
                        PruningVerdict::Maybe => any_maybe = true,
                        PruningVerdict::AlwaysFalse => {}
                    }
                }
                if any_maybe {
                    PruningVerdict::Maybe
                } else {
                    PruningVerdict::AlwaysFalse
                }
            } else {
                let mut all_true = true;
                for lit in &lits {
                    match prune_column_cmp(col, BinaryOp::NotEq, lit, stats, schema) {
                        PruningVerdict::AlwaysFalse => return PruningVerdict::AlwaysFalse,
                        PruningVerdict::Maybe => all_true = false,
                        PruningVerdict::AlwaysTrue => {}
                    }
                }
                if all_true {
                    PruningVerdict::AlwaysTrue
                } else {
                    PruningVerdict::Maybe
                }
            }
        }

        Expression::Like {
            expr: target,
            pattern,
            case_insensitive: false,
            negated: false,
        } => {
            // Prefix zone-map pruning for case-sensitive `col LIKE 'prefix%'`!
            if let Some(col) = extract_direct_column(target) {
                let prefix: String = pattern
                    .chars()
                    .take_while(|&c| c != '%' && c != '_' && c != '\\')
                    .collect();
                if !prefix.is_empty() {
                    if let (Some(JsonValue::String(cmin)), Some(JsonValue::String(cmax))) = (
                        stats.column_mins.get(col),
                        stats.column_maxs.get(col),
                    ) {
                        // Any string starting with `prefix` is `>= prefix` and `<= prefix + '\u{10FFFF}'`!
                        let hi = format!("{prefix}\u{10FFFF}");
                        if cmax.as_str() < prefix.as_str() || cmin.as_str() > hi.as_str() {
                            return PruningVerdict::AlwaysFalse;
                        }
                    }
                }
            }
            PruningVerdict::Maybe
        }

        _ => PruningVerdict::Maybe,
    }
}

fn extract_direct_column(expr: &Expression) -> Option<&str> {
    match expr {
        Expression::Column { name } if !name.contains('.') => Some(name.as_str()),
        Expression::Alias { expr: inner, .. } => extract_direct_column(inner),
        _ => None,
    }
}

fn extract_literal(expr: &Expression) -> Option<LiteralValue> {
    match expr {
        Expression::Literal { value } => Some(value.clone()),
        Expression::Function { name, args, .. }
            if name.eq_ignore_ascii_case("TIMESTAMP_NS") && args.len() == 1 =>
        {
            let inner = extract_literal(&args[0])?;
            parse_literal_timestamp_ns(&inner).map(LiteralValue::TimestampNs)
        }
        Expression::Unary {
            op: UnaryOp::Neg,
            expr: inner,
        } => match extract_literal(inner)? {
            LiteralValue::Int64(v) => Some(LiteralValue::Int64(-v)),
            LiteralValue::Float64(v) => Some(LiteralValue::Float64(-v)),
            _ => None,
        },
        _ => None,
    }
}

fn column_known_zero_nulls(col: &str, stats: &ChunkZoneStats, schema: &Schema) -> bool {
    if let Some(&nc) = stats.column_nulls.get(col) {
        return nc == 0;
    }
    if let Ok(field) = schema.field_with_name(col) {
        return !field.is_nullable();
    }
    false
}

fn prune_column_cmp(
    col: &str,
    op: BinaryOp,
    lit: &LiteralValue,
    stats: &ChunkZoneStats,
    schema: &Schema,
) -> PruningVerdict {
    if lit.is_null() {
        // In SQL, `col = NULL`, `col != NULL`, `col < NULL` all evaluate to `NULL` (falsy in WHERE)!
        return PruningVerdict::AlwaysFalse;
    }

    // If every row in the chunk has NULL for `col`, any binary comparison yields NULL (falsy)!
    if let Some(&nc) = stats.column_nulls.get(col) {
        if nc == stats.record_count {
            return PruningVerdict::AlwaysFalse;
        }
    }

    let zero_nulls = column_known_zero_nulls(col, stats, schema);

    // 1. Specialized bitmap pruning for `category` (`UInt8` codes `0..=6` or names `'coding'`, ...)
    if col.eq_ignore_ascii_case("category") && stats.categories_mask != 0 {
        if let Some(code) = resolve_domain_enum_code(col, lit, Some(schema)) {
            let bit = 1u32 << (code.min(30) as u32);
            match op {
                BinaryOp::Eq => {
                    if (stats.categories_mask & bit) == 0 {
                        return PruningVerdict::AlwaysFalse;
                    }
                    if stats.categories_mask == bit && zero_nulls {
                        return PruningVerdict::AlwaysTrue;
                    }
                }
                BinaryOp::NotEq => {
                    if stats.categories_mask == bit {
                        return PruningVerdict::AlwaysFalse;
                    }
                    if (stats.categories_mask & bit) == 0 && zero_nulls {
                        return PruningVerdict::AlwaysTrue;
                    }
                }
                _ => {}
            }
        }
    }

    // 2. Specialized bitmap pruning for `record_kind` (`UInt8` codes `0..=11` or names `'assistant_turn'`, ...)
    if col.eq_ignore_ascii_case("record_kind") && stats.kinds_mask != 0 {
        if let Some(code) = resolve_domain_enum_code(col, lit, Some(schema)) {
            let bit = 1u32 << (code.min(30) as u32);
            match op {
                BinaryOp::Eq => {
                    if (stats.kinds_mask & bit) == 0 {
                        return PruningVerdict::AlwaysFalse;
                    }
                    if stats.kinds_mask == bit && zero_nulls {
                        return PruningVerdict::AlwaysTrue;
                    }
                }
                BinaryOp::NotEq => {
                    if stats.kinds_mask == bit {
                        return PruningVerdict::AlwaysFalse;
                    }
                    if (stats.kinds_mask & bit) == 0 && zero_nulls {
                        return PruningVerdict::AlwaysTrue;
                    }
                }
                _ => {}
            }
        }
    }

    // 3. Specialized boolean count pruning for `is_training_ready`
    if col.eq_ignore_ascii_case("is_training_ready") {
        if let Some(b) = lit.as_bool() {
            let want_true = match op {
                BinaryOp::Eq => Some(b),
                BinaryOp::NotEq => Some(!b),
                _ => None,
            };
            if let Some(target_bool) = want_true {
                if target_bool {
                    if stats.training_ready_count == 0 {
                        return PruningVerdict::AlwaysFalse;
                    }
                    if stats.training_ready_count == stats.record_count && zero_nulls {
                        return PruningVerdict::AlwaysTrue;
                    }
                } else {
                    if stats.training_ready_count == stats.record_count {
                        return PruningVerdict::AlwaysFalse;
                    }
                    if stats.training_ready_count == 0 && zero_nulls {
                        return PruningVerdict::AlwaysTrue;
                    }
                }
            }
        }
    }

    // 4. Primary timestamp zone-map (`created_at_ns` / `created_at_us`)
    if col.eq_ignore_ascii_case("created_at_ns") || col.eq_ignore_ascii_case("created_at_us") {
        if let Some(target_ns) = parse_literal_timestamp_ns(lit) {
            let cmin = stats.effective_min_ns();
            let cmax = stats.effective_max_ns();
            if cmin <= cmax && (cmin != 0 || cmax != 0) {
                return evaluate_interval_verdict(
                    &LiteralValue::Int64(cmin),
                    &LiteralValue::Int64(cmax),
                    op,
                    &LiteralValue::Int64(target_ns),
                    zero_nulls,
                );
            }
        }
    }

    // 5. Hourly partition integer (`partition_hour`) & string (`hour_bucket`)
    if col.eq_ignore_ascii_case("partition_hour") && stats.partition_hour > 0 {
        if let Some(target_h) = lit.as_i64() {
            let ph = LiteralValue::Int64(stats.partition_hour as i64);
            return evaluate_interval_verdict(&ph, &ph, op, &LiteralValue::Int64(target_h), zero_nulls);
        }
    }
    if col.eq_ignore_ascii_case("hour_bucket") && !stats.hour_bucket.is_empty() {
        if let Some(target_s) = lit.as_str_cow() {
            let hb = LiteralValue::Utf8(stats.hour_bucket.clone());
            return evaluate_interval_verdict(&hb, &hb, op, &LiteralValue::Utf8(target_s), zero_nulls);
        }
    }

    // 6. Dedicated float bounds (`importance`, `quality_score`) when generic `column_mins`/`column_maxs` absent
    if !stats.column_mins.contains_key(col) {
        if col.eq_ignore_ascii_case("importance") {
            if let Some(target_f) = lit.as_f64() {
                return evaluate_interval_verdict(
                    &LiteralValue::Float64(stats.min_importance as f64),
                    &LiteralValue::Float64(stats.max_importance as f64),
                    op,
                    &LiteralValue::Float64(target_f),
                    zero_nulls,
                );
            }
        }
        if col.eq_ignore_ascii_case("quality_score") && stats.max_quality_score > 0.0 {
            if let Some(target_f) = lit.as_f64() {
                if matches!(op, BinaryOp::Gt) && (stats.max_quality_score as f64) <= target_f {
                    return PruningVerdict::AlwaysFalse;
                }
                if matches!(op, BinaryOp::GtEq) && (stats.max_quality_score as f64) < target_f {
                    return PruningVerdict::AlwaysFalse;
                }
            }
        }
    }

    // 7. Generic per-column 256-bit Bloom filter (`column_blooms`) for point-lookup (`=`, `IN`) pruning!
    if op == BinaryOp::Eq {
        if let Some(bloom) = stats.column_blooms.get(col) {
            let field_dt = schema.field_with_name(col).ok().map(|f| f.data_type());
            match field_dt {
                Some(DataType::Utf8) | None => {
                    if let LiteralValue::Utf8(s) = lit {
                        if !crate::iceberg::bloom256_may_contain(bloom, s.as_bytes()) {
                            return PruningVerdict::AlwaysFalse;
                        }
                    }
                }
                Some(
                    DataType::Int32
                    | DataType::Int64
                    | DataType::UInt32
                    | DataType::UInt64,
                ) => {
                    if let Some(iv) = lit.as_i64() {
                        if !crate::iceberg::bloom256_may_contain(bloom, &iv.to_le_bytes()) {
                            return PruningVerdict::AlwaysFalse;
                        }
                    }
                }
                _ => {}
            }
        }
    }

    // 8. Generic per-column zone-map (`column_mins` & `column_maxs`) across ALL schema types!
    if let (Some(min_js), Some(max_js)) = (stats.column_mins.get(col), stats.column_maxs.get(col)) {
        let field_dt = schema.field_with_name(col).ok().map(|f| f.data_type());
        let mut cmin = LiteralValue::from_json_value(min_js);
        let mut cmax = LiteralValue::from_json_value(max_js);
        let mut target = if let Some(code) = resolve_domain_enum_code(col, lit, Some(schema)) {
            LiteralValue::Int64(code as i64)
        } else {
            lit.clone()
        };

        // Normalize timestamp columns so ISO-8601 strings compare cleanly against nanosecond integer bounds!
        if matches!(field_dt, Some(DataType::Timestamp(_, _))) || col.ends_with("_ns") {
            if let (Some(lo_ns), Some(hi_ns), Some(t_ns)) = (
                parse_literal_timestamp_ns(&cmin),
                parse_literal_timestamp_ns(&cmax),
                parse_literal_timestamp_ns(&target),
            ) {
                cmin = LiteralValue::Int64(lo_ns);
                cmax = LiteralValue::Int64(hi_ns);
                target = LiteralValue::Int64(t_ns);
            }
        }

        return evaluate_interval_verdict(&cmin, &cmax, op, &target, zero_nulls);
    }

    PruningVerdict::Maybe
}

/// Evaluates `col <op> target` given closed interval `[cmin, cmax]` of non-null values in the chunk.
fn evaluate_interval_verdict(
    cmin: &LiteralValue,
    cmax: &LiteralValue,
    op: BinaryOp,
    target: &LiteralValue,
    zero_nulls: bool,
) -> PruningVerdict {
    let (Some(min_vs_t), Some(max_vs_t)) = (
        compare_literals(cmin, target),
        compare_literals(cmax, target),
    ) else {
        return PruningVerdict::Maybe;
    };

    match op {
        BinaryOp::Eq => {
            if max_vs_t.is_lt() || min_vs_t.is_gt() {
                PruningVerdict::AlwaysFalse
            } else if min_vs_t.is_eq() && max_vs_t.is_eq() && zero_nulls {
                PruningVerdict::AlwaysTrue
            } else {
                PruningVerdict::Maybe
            }
        }
        BinaryOp::NotEq => {
            if min_vs_t.is_eq() && max_vs_t.is_eq() {
                PruningVerdict::AlwaysFalse
            } else if (max_vs_t.is_lt() || min_vs_t.is_gt()) && zero_nulls {
                PruningVerdict::AlwaysTrue
            } else {
                PruningVerdict::Maybe
            }
        }
        BinaryOp::Gt => {
            if max_vs_t.is_le() {
                PruningVerdict::AlwaysFalse
            } else if min_vs_t.is_gt() && zero_nulls {
                PruningVerdict::AlwaysTrue
            } else {
                PruningVerdict::Maybe
            }
        }
        BinaryOp::GtEq => {
            if max_vs_t.is_lt() {
                PruningVerdict::AlwaysFalse
            } else if min_vs_t.is_ge() && zero_nulls {
                PruningVerdict::AlwaysTrue
            } else {
                PruningVerdict::Maybe
            }
        }
        BinaryOp::Lt => {
            if min_vs_t.is_ge() {
                PruningVerdict::AlwaysFalse
            } else if max_vs_t.is_lt() && zero_nulls {
                PruningVerdict::AlwaysTrue
            } else {
                PruningVerdict::Maybe
            }
        }
        BinaryOp::LtEq => {
            if min_vs_t.is_gt() {
                PruningVerdict::AlwaysFalse
            } else if max_vs_t.is_le() && zero_nulls {
                PruningVerdict::AlwaysTrue
            } else {
                PruningVerdict::Maybe
            }
        }
        _ => PruningVerdict::Maybe,
    }
}

// =============================================================================
// 4. Iceberg v3 Storage Pushdown Query Planner (`plan_iceberg_pushdown`)
// =============================================================================

/// Compiles any `Expression` (SQL `Select`, `Filter`, `Group`, `View`, or standalone predicate)
/// into an `IcebergPushdownPlan` with minimal Arrow column projection, hourly partition bounds,
/// category/kind bitmap masks, time-travel options, and streaming early-stop limits.
pub fn plan_iceberg_pushdown(
    expr: &Expression,
    schema: &Schema,
    default_branch: &str,
    timestamp_col: &str,
) -> IcebergPushdownPlan {
    let simplified = simplify_expr(expr);
    let mut scan = IcebergScanRequest::on_branch(default_branch);

    // Unwrap `CREATE VIEW ... AS <query>` transparently when queried
    let root = match &simplified {
        Expression::View(v) => v.query.as_ref(),
        other => other,
    };

    // 1. Extract `FROM table@branch FOR VERSION|TIMESTAMP AS OF ...`
    if let Some(Expression::TableRef {
        branch,
        snapshot_id,
        as_of_ns,
        ..
    }) = find_table_ref(root)
    {
        if let Some(b) = branch {
            scan.branch = normalize_branch_name(b);
        }
        if let Some(sid) = snapshot_id {
            scan.snapshot_id = Some(*sid);
            scan.include_realtime_buffer = false;
        }
        if let Some(ts) = as_of_ns {
            scan.as_of_timestamp_ns = Some(normalize_to_nanos(*ts));
            scan.include_realtime_buffer = false;
        }
    }

    // 2. Extract top-level filter predicate (`WHERE` or `Filter` or standalone boolean expression)
    let filter_opt: Option<Expression> = match root {
        Expression::Select(s) => s.filter.as_ref().map(|f| *f.clone()),
        Expression::Filter(f) => Some(*f.predicate.clone()),
        Expression::Group(g) => g.input.as_ref().and_then(|inp| match inp.as_ref() {
            Expression::Filter(f) => Some(*f.predicate.clone()),
            _ => None,
        }),
        Expression::Project(_) | Expression::Sort(_) | Expression::Limit(_) => {
            extract_nested_filter(root)
        }
        Expression::TableRef { .. } | Expression::Wildcard => None,
        // Standalone predicate (`quality_score >= 0.85 AND category = 'coding'`)
        other => Some(other.clone()),
    };

    // 3. Push conjunctive range/bitmap constraints from `filter_opt` directly into `IcebergScanRequest`
    if let Some(ref pred) = filter_opt {
        extract_scan_constraints(pred, &mut scan, schema, timestamp_col);
    }

    // 4. Determine minimal Arrow column projection
    let needs_all_cols = query_requires_all_columns(root);
    let (projected_indices, projected_columns) = if needs_all_cols {
        let all_names = schema.fields().iter().map(|f| f.name().clone()).collect();
        (None, all_names)
    } else {
        let ref_cols = root.referenced_columns();
        let mut indices = Vec::new();
        let mut names = Vec::new();
        for (idx, field) in schema.fields().iter().enumerate() {
            if ref_cols.contains(field.name())
                || ref_cols
                    .iter()
                    .any(|c| column_names_match_or_ts_alias(c, field.name()))
            {
                indices.push(idx);
                names.push(field.name().clone());
            }
        }
        // For `SELECT COUNT(*) FROM table` (zero referenced columns!), project ONLY column 0
        // so Arrow IPC FileReader decodes 1 lightweight scalar column instead of all 34 columns!
        if indices.is_empty() && !schema.fields().is_empty() {
            indices.push(0);
            names.push(schema.field(0).name().clone());
        }
        if indices.len() == schema.fields().len() {
            (None, names)
        } else {
            (Some(indices), names)
        }
    };
    scan.projection = projected_indices.clone();

    // 5. Align hourly partition scan direction & compute early-stop row budgets!
    let mut unordered_early_limit = None;
    let mut timestamp_top_k_early_limit = None;

    match root {
        Expression::Select(s) => {
            let has_agg = !s.group_by.is_empty()
                || s.having.is_some()
                || s.projections.iter().any(contains_aggregate_function);

            if s.order_by.len() == 1 {
                if let Some(col) = extract_order_column_for_select(&s.order_by[0].expr, &s.projections) {
                    if column_names_match_or_ts_alias(col, timestamp_col)
                        || col.eq_ignore_ascii_case("partition_hour")
                        || col.eq_ignore_ascii_case("hour_bucket")
                    {
                        scan.newest_hours_first = !s.order_by[0].ascending;
                        if !has_agg && !s.distinct && column_names_match_or_ts_alias(col, timestamp_col) {
                            if let Some(lim) = s.limit {
                                timestamp_top_k_early_limit =
                                    Some((!s.order_by[0].ascending, lim.saturating_add(s.offset)));
                            }
                        }
                    }
                }
            }

            if !has_agg && !s.distinct && s.order_by.is_empty() {
                if let Some(lim) = s.limit {
                    unordered_early_limit = Some(lim.saturating_add(s.offset));
                }
            }
        }
        Expression::Limit(l) if !query_has_sort_or_agg(root) => {
            unordered_early_limit = Some(l.limit.saturating_add(l.offset));
        }
        _ => {}
    }

    IcebergPushdownPlan {
        simplified_expr: simplified,
        scan,
        filter: filter_opt,
        projected_indices,
        projected_columns,
        unordered_early_limit,
        timestamp_top_k_early_limit,
    }
}

/// Matches column identifiers case-insensitively, transparently aliasing `*_ns` <-> `*_us`
/// timestamp suffixes so legacy microsecond schemas seamlessly execute 64-bit nanosecond SQL.
pub fn column_names_match_or_ts_alias(a: &str, b: &str) -> bool {
    if a.eq_ignore_ascii_case(b) {
        return true;
    }
    if a.len() == b.len() && a.len() > 3 {
        let (a_stem, a_suf) = a.split_at(a.len() - 3);
        let (b_stem, b_suf) = b.split_at(b.len() - 3);
        if a_stem.eq_ignore_ascii_case(b_stem)
            && ((a_suf.eq_ignore_ascii_case("_ns") && b_suf.eq_ignore_ascii_case("_us"))
                || (a_suf.eq_ignore_ascii_case("_us") && b_suf.eq_ignore_ascii_case("_ns")))
        {
            return true;
        }
    }
    false
}

fn find_table_ref(expr: &Expression) -> Option<&Expression> {
    match expr {
        Expression::TableRef { .. } => Some(expr),
        Expression::Select(s) => s.from.as_deref().and_then(find_table_ref),
        Expression::Filter(f) => f.input.as_deref().and_then(find_table_ref),
        Expression::Group(g) => g.input.as_deref().and_then(find_table_ref),
        Expression::View(v) => find_table_ref(&v.query),
        Expression::Project(p) => p.input.as_deref().and_then(find_table_ref),
        Expression::Sort(s) => s.input.as_deref().and_then(find_table_ref),
        Expression::Limit(l) => l.input.as_deref().and_then(find_table_ref),
        _ => None,
    }
}

fn extract_nested_filter(expr: &Expression) -> Option<Expression> {
    match expr {
        Expression::Filter(f) => Some(*f.predicate.clone()),
        Expression::Select(s) => s.filter.as_ref().map(|f| *f.clone()),
        Expression::Project(p) => p.input.as_deref().and_then(extract_nested_filter),
        Expression::Sort(s) => s.input.as_deref().and_then(extract_nested_filter),
        Expression::Limit(l) => l.input.as_deref().and_then(extract_nested_filter),
        _ => None,
    }
}

/// Returns `true` when `expr` requires all schema columns (`SELECT *`, standalone predicate, etc.).
pub fn query_requires_all_columns(expr: &Expression) -> bool {
    match expr {
        Expression::Select(s) => s.projections.iter().any(|p| matches!(p, Expression::Wildcard)),
        Expression::Project(p) => p.exprs.iter().any(|e| matches!(e, Expression::Wildcard)),
        Expression::Group(_) => false,
        Expression::Filter(f) => f
            .input
            .as_deref()
            .map(query_requires_all_columns)
            .unwrap_or(true),
        Expression::Sort(s) => s
            .input
            .as_deref()
            .map(query_requires_all_columns)
            .unwrap_or(true),
        Expression::Limit(l) => l
            .input
            .as_deref()
            .map(query_requires_all_columns)
            .unwrap_or(true),
        Expression::View(v) => query_requires_all_columns(&v.query),
        // Standalone filter predicate (`table.query_stream(&filter_expr)`): returns all table columns!
        _ => true,
    }
}

fn query_has_sort_or_agg(expr: &Expression) -> bool {
    match expr {
        Expression::Sort(_) | Expression::Group(_) => true,
        Expression::Select(s) => {
            s.distinct
                || !s.order_by.is_empty()
                || !s.group_by.is_empty()
                || s.projections.iter().any(contains_aggregate_function)
        }
        Expression::Filter(f) => f.input.as_deref().map(query_has_sort_or_agg).unwrap_or(false),
        Expression::Project(p) => p.input.as_deref().map(query_has_sort_or_agg).unwrap_or(false),
        Expression::Limit(l) => l.input.as_deref().map(query_has_sort_or_agg).unwrap_or(false),
        _ => false,
    }
}

fn extract_order_column_for_select<'a>(
    ord_expr: &'a Expression,
    projections: &'a [Expression],
) -> Option<&'a str> {
    if let Some(col) = extract_direct_column(ord_expr) {
        // Resolve projection alias if `SELECT created_at_ns AS ts ... ORDER BY ts DESC`
        for p in projections {
            if let Expression::Alias { expr: inner, alias } = p {
                if alias.eq_ignore_ascii_case(col) {
                    return extract_direct_column(inner);
                }
            }
        }
        return Some(col);
    }
    None
}

/// Returns `true` if `expr` contains any SQL aggregate function (`COUNT`, `SUM`, `AVG`, `MIN`, `MAX`).
pub fn contains_aggregate_function(expr: &Expression) -> bool {
    match expr {
        Expression::Function { name, args, .. } => {
            if is_aggregate_function_name(name) {
                return true;
            }
            args.iter().any(contains_aggregate_function)
        }
        Expression::Alias { expr: inner, .. }
        | Expression::Unary { expr: inner, .. }
        | Expression::Cast { expr: inner, .. }
        | Expression::Like { expr: inner, .. } => contains_aggregate_function(inner),
        Expression::Binary { left, right, .. } => {
            contains_aggregate_function(left) || contains_aggregate_function(right)
        }
        Expression::Between {
            expr: t, low, high, ..
        } => {
            contains_aggregate_function(t)
                || contains_aggregate_function(low)
                || contains_aggregate_function(high)
        }
        Expression::InList { expr: t, list, .. } => {
            contains_aggregate_function(t) || list.iter().any(contains_aggregate_function)
        }
        Expression::Case {
            operand,
            when_then,
            else_expr,
        } => {
            operand
                .as_deref()
                .map(contains_aggregate_function)
                .unwrap_or(false)
                || when_then.iter().any(|(w, t)| {
                    contains_aggregate_function(w) || contains_aggregate_function(t)
                })
                || else_expr
                    .as_deref()
                    .map(contains_aggregate_function)
                    .unwrap_or(false)
        }
        _ => false,
    }
}

/// Checks if a SQL function identifier is a standard aggregate function.
pub fn is_aggregate_function_name(name: &str) -> bool {
    matches!(
        name.to_ascii_uppercase().as_str(),
        "COUNT" | "SUM" | "AVG" | "MEAN" | "MIN" | "MAX"
    )
}

fn extract_scan_constraints(
    pred: &Expression,
    scan: &mut IcebergScanRequest,
    schema: &Schema,
    timestamp_col: &str,
) {
    match pred {
        Expression::Binary {
            left,
            op: BinaryOp::And,
            right,
        } => {
            extract_scan_constraints(left, scan, schema, timestamp_col);
            extract_scan_constraints(right, scan, schema, timestamp_col);
        }
        Expression::Column { name } if name.eq_ignore_ascii_case("is_training_ready") => {
            scan.training_only = true;
        }
        Expression::Binary { left, op, right } => {
            if let (Some(col), Some(lit)) = (extract_direct_column(left), extract_literal(right)) {
                apply_single_scan_constraint(col, *op, &lit, scan, schema, timestamp_col);
            } else if let (Some(lit), Some(col)) =
                (extract_literal(left), extract_direct_column(right))
            {
                if let Some(flipped) = op.flip_comparison() {
                    apply_single_scan_constraint(col, flipped, &lit, scan, schema, timestamp_col);
                }
            }
        }
        Expression::Between {
            expr: target,
            low,
            high,
            negated: false,
        } => {
            if let (Some(col), Some(lo), Some(hi)) = (
                extract_direct_column(target),
                extract_literal(low),
                extract_literal(high),
            ) {
                apply_single_scan_constraint(col, BinaryOp::GtEq, &lo, scan, schema, timestamp_col);
                apply_single_scan_constraint(col, BinaryOp::LtEq, &hi, scan, schema, timestamp_col);
            }
        }
        Expression::InList {
            expr: target,
            list,
            negated: false,
        } => {
            if let Some(col) = extract_direct_column(target) {
                if col.eq_ignore_ascii_case("record_kind") {
                    let mut mask = 0u32;
                    let mut all_valid = !list.is_empty();
                    for item in list {
                        if let Some(lit) = extract_literal(item) {
                            if let Some(code) = resolve_domain_enum_code(col, &lit, Some(schema)) {
                                mask |= 1u32 << (code.min(30) as u32);
                                continue;
                            }
                        }
                        all_valid = false;
                        break;
                    }
                    if all_valid && mask != 0 {
                        scan.kinds_mask = Some(scan.kinds_mask.map_or(mask, |m| m & mask));
                    }
                }
            }
        }
        _ => {}
    }
}

fn apply_single_scan_constraint(
    col: &str,
    op: BinaryOp,
    lit: &LiteralValue,
    scan: &mut IcebergScanRequest,
    schema: &Schema,
    timestamp_col: &str,
) {
    if col.eq_ignore_ascii_case(timestamp_col) || col.eq_ignore_ascii_case("created_at_us") {
        if let Some(ns) = parse_literal_timestamp_ns(lit) {
            match op {
                BinaryOp::Eq => {
                    scan.min_timestamp_ns = Some(scan.min_timestamp_ns.map_or(ns, |lo| lo.max(ns)));
                    scan.max_timestamp_ns = Some(scan.max_timestamp_ns.map_or(ns, |hi| hi.min(ns)));
                }
                BinaryOp::Gt => {
                    let lo = ns.saturating_add(1);
                    scan.min_timestamp_ns = Some(scan.min_timestamp_ns.map_or(lo, |m| m.max(lo)));
                }
                BinaryOp::GtEq => {
                    scan.min_timestamp_ns = Some(scan.min_timestamp_ns.map_or(ns, |m| m.max(ns)));
                }
                BinaryOp::Lt => {
                    let hi = ns.saturating_sub(1);
                    scan.max_timestamp_ns = Some(scan.max_timestamp_ns.map_or(hi, |m| m.min(hi)));
                }
                BinaryOp::LtEq => {
                    scan.max_timestamp_ns = Some(scan.max_timestamp_ns.map_or(ns, |m| m.min(ns)));
                }
                _ => {}
            }
        }
    } else if col.eq_ignore_ascii_case("category") && op == BinaryOp::Eq {
        if let Some(code) = resolve_domain_enum_code(col, lit, Some(schema)) {
            scan.category_code = Some(code);
        }
    } else if col.eq_ignore_ascii_case("record_kind") && op == BinaryOp::Eq {
        if let Some(code) = resolve_domain_enum_code(col, lit, Some(schema)) {
            let bit = 1u32 << (code.min(30) as u32);
            scan.kinds_mask = Some(scan.kinds_mask.map_or(bit, |m| m & bit));
        }
    } else if col.eq_ignore_ascii_case("is_training_ready") {
        if let Some(b) = lit.as_bool() {
            if (op == BinaryOp::Eq && b) || (op == BinaryOp::NotEq && !b) {
                scan.training_only = true;
            }
        }
    }
}

/// Helper verifying whether an `DataType` is a nanosecond timestamp.
pub fn is_nanosecond_timestamp_type(dt: &DataType) -> bool {
    matches!(dt, DataType::Timestamp(TimeUnit::Nanosecond, _))
}

/// Collects all base column names referenced inside a slice of expressions.
pub fn referenced_columns_for_list(exprs: &[Expression]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for e in exprs {
        out.extend(e.referenced_columns());
    }
    out
}
