//! Abstract Syntax Tree (`Expression` enum), `BaseExpression` trait, `LiteralValue`,
//! relational sub-expressions (`SelectExpr`, `FilterExpr`, `GroupExpr`, `ViewExpr`,
//! `ProjectExpr`, `SortExpr`, `LimitExpr`), and Apache Arrow `Schema`/`Field` metadata keys.

use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::sync::Arc;

use arrow_array::{ArrayRef, BooleanArray, RecordBatch};
use arrow_schema::{Field, Schema};
use serde::{Deserialize, Serialize};
use serde_json::{Value as JsonValue, json};

use crate::error::{Error, Result};
use crate::iceberg::ChunkZoneStats;
use crate::memory::RecordBatchStream;

// =============================================================================
// Standardized Apache Arrow Schema & Field Metadata Keys
// =============================================================================

/// Arrow `Schema` metadata key storing the canonical SQL representation of an `Expression`.
pub const ARROW_EXPR_SQL_META_KEY: &str = "yggdryl.expr.sql";
/// Arrow `Schema` metadata key storing the lossless JSON AST serialization of an `Expression`.
pub const ARROW_EXPR_JSON_META_KEY: &str = "yggdryl.expr.json";
/// Arrow `Schema` metadata key storing total output row count collected during streaming execution.
pub const ARROW_STATS_ROW_COUNT_META_KEY: &str = "yggdryl.stats.row_count";
/// Arrow `Schema` metadata key storing total output batch count collected during streaming execution.
pub const ARROW_STATS_BATCH_COUNT_META_KEY: &str = "yggdryl.stats.batch_count";
/// Arrow `Schema` metadata key storing number of Iceberg/Table data files scanned.
pub const ARROW_STATS_SCANNED_FILES_META_KEY: &str = "yggdryl.stats.scanned_files";
/// Arrow `Schema` metadata key storing number of Iceberg/Table data files pruned via zone-maps/partitions.
pub const ARROW_STATS_PRUNED_FILES_META_KEY: &str = "yggdryl.stats.pruned_files";
/// Arrow `Schema` metadata key storing number of rows skipped before I/O via zone-map pushdown.
pub const ARROW_STATS_PRUNED_ROWS_META_KEY: &str = "yggdryl.stats.pruned_rows";

/// Arrow `Field` metadata key storing observed null count for that column.
pub const ARROW_FIELD_NULL_COUNT_META_KEY: &str = "yggdryl.stats.null_count";
/// Arrow `Field` metadata key storing observed non-null count for that column.
pub const ARROW_FIELD_NON_NULL_COUNT_META_KEY: &str = "yggdryl.stats.non_null_count";
/// Arrow `Field` metadata key storing observed minimum value (JSON-serialized) for that column.
pub const ARROW_FIELD_MIN_META_KEY: &str = "yggdryl.stats.min";
/// Arrow `Field` metadata key storing observed maximum value (JSON-serialized) for that column.
pub const ARROW_FIELD_MAX_META_KEY: &str = "yggdryl.stats.max";
/// Arrow `Field` metadata key storing the source `Expression` SQL that computed that field.
pub const ARROW_FIELD_SOURCE_EXPR_META_KEY: &str = "yggdryl.expr.source";

/// Three-valued zone-map pruning verdict for zero-I/O chunk & hourly partition skipping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PruningVerdict {
    /// Predicate is provably `false` for EVERY row in the chunk -> skip chunk with ZERO I/O!
    AlwaysFalse,
    /// Predicate is provably `true` for EVERY row in the chunk (when no nulls falsify it).
    AlwaysTrue,
    /// Chunk might contain matching rows -> scan and apply row-level vectorized filter.
    Maybe,
}

/// Scalar literal value inside an `Expression`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum LiteralValue {
    Null,
    Bool(bool),
    Int64(i64),
    UInt64(u64),
    Float64(f64),
    Utf8(String),
    /// 64-bit UTC nanosecond timestamp (`TimeUnit::Nanosecond`).
    TimestampNs(i64),
}

impl LiteralValue {
    pub fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            Self::Int64(i) => Some(*i != 0),
            Self::UInt64(u) => Some(*u != 0),
            Self::Utf8(s) => match s.trim().to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" => Some(true),
                "false" | "0" | "no" => Some(false),
                _ => None,
            },
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Int64(v) => Some(*v),
            Self::TimestampNs(v) => Some(*v),
            Self::UInt64(v) => i64::try_from(*v).ok(),
            Self::Float64(v) if v.is_finite() => Some(*v as i64),
            Self::Bool(b) => Some(if *b { 1 } else { 0 }),
            Self::Utf8(s) => s.trim().parse::<i64>().ok(),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Float64(v) => Some(*v),
            Self::Int64(v) => Some(*v as f64),
            Self::TimestampNs(v) => Some(*v as f64),
            Self::UInt64(v) => Some(*v as f64),
            Self::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
            Self::Utf8(s) => s.trim().parse::<f64>().ok(),
            Self::Null => None,
        }
    }

    pub fn as_str_cow(&self) -> Option<String> {
        match self {
            Self::Null => None,
            Self::Utf8(s) => Some(s.clone()),
            Self::Bool(b) => Some(b.to_string()),
            Self::Int64(i) => Some(i.to_string()),
            Self::UInt64(u) => Some(u.to_string()),
            Self::Float64(f) => Some(f.to_string()),
            Self::TimestampNs(ns) => Some(ns.to_string()),
        }
    }

    pub fn to_json_value(&self) -> JsonValue {
        match self {
            Self::Null => JsonValue::Null,
            Self::Bool(b) => json!(*b),
            Self::Int64(i) => json!(*i),
            Self::UInt64(u) => json!(*u),
            Self::Float64(f) => json!(*f),
            Self::Utf8(s) => json!(s),
            Self::TimestampNs(ns) => json!(*ns),
        }
    }

    pub fn from_json_value(v: &JsonValue) -> Self {
        match v {
            JsonValue::Null => Self::Null,
            JsonValue::Bool(b) => Self::Bool(*b),
            JsonValue::Number(n) => {
                if let Some(i) = n.as_i64() {
                    Self::Int64(i)
                } else if let Some(u) = n.as_u64() {
                    Self::UInt64(u)
                } else {
                    Self::Float64(n.as_f64().unwrap_or(0.0))
                }
            }
            JsonValue::String(s) => Self::Utf8(s.clone()),
            other => Self::Utf8(other.to_string()),
        }
    }

    pub fn to_sql(&self) -> String {
        match self {
            Self::Null => "NULL".to_string(),
            Self::Bool(b) => if *b { "TRUE" } else { "FALSE" }.to_string(),
            Self::Int64(i) => i.to_string(),
            Self::UInt64(u) => u.to_string(),
            Self::Float64(f) => {
                if f.fract() == 0.0 && f.is_finite() {
                    format!("{f:.1}")
                } else {
                    f.to_string()
                }
            }
            Self::Utf8(s) => format!("'{}'", s.replace('\'', "''")),
            Self::TimestampNs(ns) => format!("TIMESTAMP_NS({ns})"),
        }
    }
}

/// Binary operators supported across SQL and Eval expressions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BinaryOp {
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    And,
    Or,
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Concat,
}

impl BinaryOp {
    pub const fn sql_symbol(self) -> &'static str {
        match self {
            Self::Eq => "=",
            Self::NotEq => "!=",
            Self::Lt => "<",
            Self::LtEq => "<=",
            Self::Gt => ">",
            Self::GtEq => ">=",
            Self::And => "AND",
            Self::Or => "OR",
            Self::Add => "+",
            Self::Sub => "-",
            Self::Mul => "*",
            Self::Div => "/",
            Self::Mod => "%",
            Self::Concat => "||",
        }
    }

    /// Flips comparison direction when swapping `left op right` -> `right flipped_op left`.
    pub const fn flip_comparison(self) -> Option<Self> {
        match self {
            Self::Eq => Some(Self::Eq),
            Self::NotEq => Some(Self::NotEq),
            Self::Lt => Some(Self::Gt),
            Self::LtEq => Some(Self::GtEq),
            Self::Gt => Some(Self::Lt),
            Self::GtEq => Some(Self::LtEq),
            _ => None,
        }
    }
}

/// Unary operators supported across SQL and Eval expressions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnaryOp {
    Not,
    Neg,
    IsNull,
    IsNotNull,
    IsTrue,
    IsFalse,
}

/// `ORDER BY` sort specification.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SortOrder {
    pub expr: Expression,
    pub ascending: bool,
    pub nulls_first: bool,
}

impl SortOrder {
    pub fn asc(expr: Expression) -> Self {
        Self {
            expr,
            ascending: true,
            nulls_first: false,
        }
    }

    pub fn desc(expr: Expression) -> Self {
        Self {
            expr,
            ascending: false,
            nulls_first: false,
        }
    }

    pub fn to_sql(&self) -> String {
        let dir = if self.ascending { "ASC" } else { "DESC" };
        if self.nulls_first {
            format!("{} {dir} NULLS FIRST", self.expr.to_sql())
        } else {
            format!("{} {dir}", self.expr.to_sql())
        }
    }
}

/// Full relational SQL `SELECT` sub-expression (`SELECT ... FROM ... WHERE ... GROUP BY ... HAVING ... ORDER BY ... LIMIT ... OFFSET ...`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct SelectExpr {
    pub distinct: bool,
    pub projections: Vec<Expression>,
    pub from: Option<Box<Expression>>,
    pub filter: Option<Box<Expression>>,
    pub group_by: Vec<Expression>,
    pub having: Option<Box<Expression>>,
    pub order_by: Vec<SortOrder>,
    pub limit: Option<usize>,
    pub offset: usize,
}

/// Relational `Filter` sub-expression (`WHERE` / streaming predicate filter).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FilterExpr {
    pub input: Option<Box<Expression>>,
    pub predicate: Box<Expression>,
}

/// Relational `Group` sub-expression (`GROUP BY keys` + aggregate projections + optional `HAVING`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GroupExpr {
    pub input: Option<Box<Expression>>,
    pub keys: Vec<Expression>,
    pub aggregates: Vec<Expression>,
    pub having: Option<Box<Expression>>,
}

/// Logical or materialized `View` sub-expression (`CREATE [MATERIALIZED] VIEW <name> AS <query>`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ViewExpr {
    pub name: String,
    pub query: Box<Expression>,
    pub materialized: bool,
}

/// Columnar projection sub-expression.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProjectExpr {
    pub input: Option<Box<Expression>>,
    pub exprs: Vec<Expression>,
}

/// Relational sort sub-expression.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SortExpr {
    pub input: Option<Box<Expression>>,
    pub order_by: Vec<SortOrder>,
}

/// Relational limit/offset slice sub-expression.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LimitExpr {
    pub input: Option<Box<Expression>>,
    pub limit: usize,
    pub offset: usize,
}

/// Relational SQL `JOIN` type (`INNER`, `LEFT`, `RIGHT`, `FULL`, `CROSS`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JoinKind {
    Inner,
    Left,
    Right,
    Full,
    Cross,
}

impl JoinKind {
    pub const fn sql_keyword(self) -> &'static str {
        match self {
            Self::Inner => "INNER JOIN",
            Self::Left => "LEFT JOIN",
            Self::Right => "RIGHT JOIN",
            Self::Full => "FULL OUTER JOIN",
            Self::Cross => "CROSS JOIN",
        }
    }
}

/// Relational `JOIN` AST node stored inside `SelectExpr.from` (preserving `SelectExpr` field layout).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JoinExpr {
    pub left: Box<Expression>,
    pub right: Box<Expression>,
    pub kind: JoinKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on: Option<Box<Expression>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub using_columns: Vec<String>,
}

/// URI-native SQL `WRITE INTO` / `INSERT [OVERWRITE] INTO` / `CREATE [OR REPLACE] TABLE ... AS SELECT` / `COPY ... TO` AST node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WriteIntoExpr {
    pub target_uri: String,
    pub mode: crate::table::WriteMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<crate::table::BySelector>,
    pub query: Box<Expression>,
    /// Optional raw SQL text of the `SELECT` query so native DuckDB can execute full analytical SQL (`WITH`, `OVER`, `QUALIFY`, etc.).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_query_sql: Option<String>,
}

/// Source relation for `MERGE INTO <target> USING <source> ON <cond>`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "source_kind", rename_all = "snake_case")]
pub enum MergeSource {
    Uri {
        uri: String,
    },
    Query {
        query: Box<Expression>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        raw_query_sql: Option<String>,
    },
}

/// Action for a `WHEN MATCHED [AND <predicate>] THEN ...` clause in `MERGE INTO`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum MergeMatchedAction {
    /// `UPDATE SET *` — updates all incoming source columns on matched target rows.
    UpdateAll,
    /// `UPDATE SET col1 = expr1, col2 = expr2, ...`
    UpdateSet {
        assignments: Vec<(String, Expression)>,
    },
    /// `DELETE` — deletes matched target rows.
    Delete,
}

/// A single `WHEN MATCHED [AND <predicate>] THEN ...` clause.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MergeWhenMatched {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub predicate: Option<Expression>,
    pub action: MergeMatchedAction,
}

/// Action for a `WHEN NOT MATCHED [AND <predicate>] THEN ...` clause in `MERGE INTO`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum MergeNotMatchedAction {
    /// `INSERT *` — inserts all incoming source columns (auto-evolving/aligning target schema).
    InsertAll,
    /// `INSERT [(col1, col2, ...)] VALUES (expr1, expr2, ...)`
    InsertValues {
        columns: Vec<String>,
        values: Vec<Expression>,
    },
}

/// A single `WHEN NOT MATCHED [AND <predicate>] THEN ...` clause.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MergeWhenNotMatched {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub predicate: Option<Expression>,
    pub action: MergeNotMatchedAction,
}

/// Full ANSI / Delta / Iceberg / DuckDB `MERGE INTO '<target_uri>' ...` AST node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MergeIntoExpr {
    pub target_uri: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_alias: Option<String>,
    pub source: MergeSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_alias: Option<String>,
    pub on: Box<Expression>,
    /// Extracted `(target_col, source_col)` equi-join key pairs from `ON t.<k> = s.<k> [AND ...]`.
    #[serde(default)]
    pub join_keys: Vec<(String, String)>,
    #[serde(default)]
    pub pure_equi_on: bool,
    pub when_matched: Vec<MergeWhenMatched>,
    pub when_not_matched: Vec<MergeWhenNotMatched>,
}

impl MergeIntoExpr {
    /// Converts extracted target equi-join keys into a [`crate::table::BySelector`] when present.
    pub fn by_selector(&self) -> Option<crate::table::BySelector> {
        if self.join_keys.is_empty() {
            None
        } else {
            Some(crate::table::BySelector::columns(
                self.join_keys.iter().map(|(t, _)| t.clone()).collect::<Vec<_>>(),
            ))
        }
    }

    /// Returns `true` when this `MERGE INTO` statement is a standard full upsert
    /// (`ON t.k = s.k WHEN MATCHED THEN UPDATE SET * WHEN NOT MATCHED THEN INSERT *` with matching column names)
    /// that can be pushed straight down to `TableWriteOptions::merge_by(by_keys)`!
    pub fn is_standard_full_upsert(&self) -> bool {
        !self.join_keys.is_empty()
            && self.pure_equi_on
            && self
                .join_keys
                .iter()
                .all(|(tk, sk)| tk.eq_ignore_ascii_case(sk))
            && self.when_matched.len() == 1
            && self.when_matched[0].predicate.is_none()
            && matches!(self.when_matched[0].action, MergeMatchedAction::UpdateAll)
            && self.when_not_matched.len() == 1
            && self.when_not_matched[0].predicate.is_none()
            && matches!(
                self.when_not_matched[0].action,
                MergeNotMatchedAction::InsertAll
            )
    }
}

/// Extracts `(target_col, source_col)` equi-join key pairs from a `MERGE ... ON <expr>` condition,
/// returning `(join_keys, all_conjuncts_are_equi_joins)`.
pub fn extract_merge_equi_join_keys(
    on: &Expression,
    target_alias: Option<&str>,
    source_alias: Option<&str>,
) -> (Vec<(String, String)>, bool) {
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

    fn split_qual(raw: &str) -> (Option<&str>, &str) {
        if let Some((prefix, rest)) = raw.split_once('.') {
            if !rest.is_empty() && !rest.contains('.') {
                return (Some(prefix), rest);
            }
        }
        (None, raw)
    }

    let mut conjuncts = Vec::new();
    flatten_and(on, &mut conjuncts);
    let mut keys = Vec::new();
    let mut pure_equi = !conjuncts.is_empty();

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
                let (lt, lc) = split_qual(ln);
                let (rt, rc) = split_qual(rn);
                let pair = match (target_alias, source_alias) {
                    (Some(ta), Some(sa)) => {
                        if lt.is_some_and(|x| x.eq_ignore_ascii_case(ta))
                            && rt.is_some_and(|x| x.eq_ignore_ascii_case(sa))
                        {
                            Some((lc.to_string(), rc.to_string()))
                        } else if lt.is_some_and(|x| x.eq_ignore_ascii_case(sa))
                            && rt.is_some_and(|x| x.eq_ignore_ascii_case(ta))
                        {
                            Some((rc.to_string(), lc.to_string()))
                        } else if lt.is_some_and(|x| x.eq_ignore_ascii_case(ta)) {
                            Some((lc.to_string(), rc.to_string()))
                        } else if rt.is_some_and(|x| x.eq_ignore_ascii_case(ta)) {
                            Some((rc.to_string(), lc.to_string()))
                        } else {
                            Some((lc.to_string(), rc.to_string()))
                        }
                    }
                    (Some(ta), None) => {
                        if rt.is_some_and(|x| x.eq_ignore_ascii_case(ta))
                            && !lt.is_some_and(|x| x.eq_ignore_ascii_case(ta))
                        {
                            Some((rc.to_string(), lc.to_string()))
                        } else {
                            Some((lc.to_string(), rc.to_string()))
                        }
                    }
                    (None, Some(sa)) => {
                        if lt.is_some_and(|x| x.eq_ignore_ascii_case(sa))
                            && !rt.is_some_and(|x| x.eq_ignore_ascii_case(sa))
                        {
                            Some((rc.to_string(), lc.to_string()))
                        } else {
                            Some((lc.to_string(), rc.to_string()))
                        }
                    }
                    (None, None) => Some((lc.to_string(), rc.to_string())),
                };
                if let Some(p) = pair {
                    keys.push(p);
                    continue;
                }
            }
        }
        pure_equi = false;
    }

    (keys, pure_equi)
}

/// Unified execution result for URI-native SQL `SELECT` queries and `WRITE INTO` / `INSERT INTO` /
/// `CREATE TABLE AS` / `COPY ... TO` / `MERGE INTO` DML statements.
#[derive(Debug, Clone)]
pub struct SqlDmlOutcome {
    /// Result `RecordBatch`es for `SELECT` queries (or written/merged summary batch for DML).
    pub batches: Vec<RecordBatch>,
    /// Populated when the statement was a DML write/merge (`WRITE INTO`, `INSERT`, `CREATE TABLE AS`, `COPY`, `MERGE INTO`).
    pub write_report: Option<crate::table::TableWriteReport>,
    /// Target table URI when a DML statement wrote to a URI.
    pub target_uri: Option<String>,
    /// Number of rows deleted during a `MERGE INTO ... WHEN MATCHED THEN DELETE` statement.
    pub rows_deleted: u64,
}

impl SqlDmlOutcome {
    pub fn from_query_batches(batches: Vec<RecordBatch>) -> Self {
        Self {
            batches,
            write_report: None,
            target_uri: None,
            rows_deleted: 0,
        }
    }

    pub fn total_rows(&self) -> usize {
        self.batches.iter().map(|b| b.num_rows()).sum()
    }
}

/// Generic abstract `BaseExpression` interface unifying SQL-like relational queries,
/// scalar/boolean eval expressions, vectorized Arrow `RecordBatch` evaluation, zone-map pruning,
/// and centralized Arrow `Schema` / `Field` metadata serialization.
pub trait BaseExpression: Send + Sync {
    /// Short human-readable expression variant tag (`"select"`, `"filter"`, `"group"`, `"view"`, `"binary"`, ...).
    fn expr_kind(&self) -> &'static str;

    /// Converts this expression into a canonical SQL / eval string.
    fn to_sql(&self) -> String;

    /// Converts this expression into a concrete [`Expression`] enum value.
    fn to_expression(&self) -> Expression;

    /// Collects all referenced input column names (stripping Variant sub-field suffixes like `variant_meta.layer` -> `variant_meta`).
    fn referenced_columns(&self) -> BTreeSet<String>;

    /// Returns a constant-folded, algebraically simplified copy of this expression.
    fn simplify(&self) -> Expression;

    /// Evaluates this expression against a single Arrow `RecordBatch`, producing a column `ArrayRef`.
    fn evaluate_batch(&self, batch: &RecordBatch) -> Result<ArrayRef>;

    /// Evaluates this expression as a boolean predicate mask over `batch`.
    fn evaluate_predicate(&self, batch: &RecordBatch) -> Result<BooleanArray>;

    /// Filters `batch` in vectorized fashion, keeping only rows where this expression evaluates to `true`.
    fn filter_batch(&self, batch: &RecordBatch) -> Result<RecordBatch>;

    /// Executes this relational or filter expression over an async [`RecordBatchStream`]!
    fn execute_stream(
        &self,
        input: RecordBatchStream,
        input_schema: Arc<Schema>,
    ) -> Result<RecordBatchStream>;

    /// Tests whether an Iceberg / Table chunk with `ChunkZoneStats` can be skipped with ZERO I/O.
    fn prune_chunk(&self, stats: &ChunkZoneStats, schema: &Schema) -> PruningVerdict;

    /// Serializes this expression into centralized Arrow `Schema` metadata key-value pairs.
    fn to_arrow_metadata(&self) -> HashMap<String, String> {
        let mut meta = HashMap::new();
        meta.insert(ARROW_EXPR_SQL_META_KEY.to_string(), self.to_sql());
        if let Ok(js) = serde_json::to_string(&self.to_expression()) {
            meta.insert(ARROW_EXPR_JSON_META_KEY.to_string(), js);
        }
        meta
    }

    /// Returns a cloned Arrow `Schema` annotated with this expression's SQL & JSON metadata.
    fn attach_to_schema(&self, schema: &Schema) -> Schema {
        let mut meta = schema.metadata().clone();
        meta.extend(self.to_arrow_metadata());
        Schema::new_with_metadata(schema.fields().to_vec(), meta)
    }

    /// Returns a cloned Arrow `Field` annotated with this expression as its computed source metadata.
    fn attach_to_field(&self, field: &Field) -> Field {
        let mut f = field.clone();
        let mut meta = f.metadata().clone();
        meta.insert(ARROW_FIELD_SOURCE_EXPR_META_KEY.to_string(), self.to_sql());
        f.set_metadata(meta);
        f
    }
}

/// Unified `Expression` enum encompassing relational plans (`Select`, `Filter`, `Group`, `View`,
/// `Project`, `Sort`, `Limit`, `Join`, `WriteInto`, `MergeInto`, `TableRef`) and scalar/filter AST nodes (`Column`, `Literal`,
/// `Binary`, `Unary`, `Between`, `InList`, `Like`, `Cast`, `Case`, `Function`, `Alias`, `Wildcard`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Expression {
    // --- Relational Query & DML Expressions ---
    Select(Box<SelectExpr>),
    Filter(Box<FilterExpr>),
    Group(Box<GroupExpr>),
    View(Box<ViewExpr>),
    Project(Box<ProjectExpr>),
    Sort(Box<SortExpr>),
    Limit(Box<LimitExpr>),
    Join(Box<JoinExpr>),
    WriteInto(Box<WriteIntoExpr>),
    MergeInto(Box<MergeIntoExpr>),
    TableRef {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        alias: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        snapshot_id: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        as_of_ns: Option<i64>,
    },

    // --- Scalar & Predicate Expressions ---
    Wildcard,
    Column {
        name: String,
    },
    Alias {
        expr: Box<Expression>,
        alias: String,
    },
    Literal {
        value: LiteralValue,
    },
    Binary {
        left: Box<Expression>,
        op: BinaryOp,
        right: Box<Expression>,
    },
    Unary {
        op: UnaryOp,
        expr: Box<Expression>,
    },
    Between {
        expr: Box<Expression>,
        low: Box<Expression>,
        high: Box<Expression>,
        negated: bool,
    },
    InList {
        expr: Box<Expression>,
        list: Vec<Expression>,
        negated: bool,
    },
    Like {
        expr: Box<Expression>,
        pattern: String,
        case_insensitive: bool,
        negated: bool,
    },
    Cast {
        expr: Box<Expression>,
        target_type: String,
    },
    Case {
        operand: Option<Box<Expression>>,
        when_then: Vec<(Expression, Expression)>,
        else_expr: Option<Box<Expression>>,
    },
    Function {
        name: String,
        args: Vec<Expression>,
        #[serde(default)]
        distinct: bool,
    },
}

impl Expression {
    /// Parses either a full SQL statement (`SELECT ...`, `CREATE VIEW ...`) OR a standalone
    /// filter/eval expression (`importance >= 0.8 AND category = 'coding'`) into an `Expression`.
    pub fn parse(input: &str) -> Result<Self> {
        crate::expr::parser::parse_expression(input)
    }

    /// Parses a SQL query string (`SELECT ...` or `CREATE VIEW ...`).
    pub fn parse_sql(sql: &str) -> Result<Self> {
        crate::expr::parser::parse_expression(sql)
    }

    /// Parses a standalone boolean/scalar filter expression (`quality_score > 0.85 && is_training_ready`).
    pub fn parse_filter(expr_str: &str) -> Result<Self> {
        crate::expr::parser::parse_filter_only(expr_str)
    }

    /// Restores an `Expression` from centralized Arrow `Schema` metadata (preferring lossless JSON AST,
    /// falling back to re-parsing `yggdryl.expr.sql`).
    pub fn from_arrow_schema(schema: &Schema) -> Result<Option<Self>> {
        let map: HashMap<String, String> = schema.metadata().clone().into();
        Self::from_arrow_metadata(&map)
    }

    /// Restores an `Expression` from an Arrow metadata `HashMap<String, String>`.
    pub fn from_arrow_metadata(meta: &HashMap<String, String>) -> Result<Option<Self>> {
        if let Some(js) = meta.get(ARROW_EXPR_JSON_META_KEY) {
            let parsed: Self = serde_json::from_str(js)
                .map_err(|e| Error::Config(format!("invalid Arrow expression JSON metadata: {e}")))?;
            return Ok(Some(parsed));
        }
        if let Some(sql) = meta.get(ARROW_EXPR_SQL_META_KEY) {
            return Ok(Some(Self::parse(sql)?));
        }
        Ok(None)
    }

    // --- Ergonomic Fluent Constructors ---

    pub fn col(name: impl Into<String>) -> Self {
        Self::Column { name: name.into() }
    }

    pub fn lit_i64(v: i64) -> Self {
        Self::Literal {
            value: LiteralValue::Int64(v),
        }
    }

    pub fn lit_f64(v: f64) -> Self {
        Self::Literal {
            value: LiteralValue::Float64(v),
        }
    }

    pub fn lit_bool(v: bool) -> Self {
        Self::Literal {
            value: LiteralValue::Bool(v),
        }
    }

    pub fn lit_str(v: impl Into<String>) -> Self {
        Self::Literal {
            value: LiteralValue::Utf8(v.into()),
        }
    }

    pub fn lit_ts_ns(ns: i64) -> Self {
        Self::Literal {
            value: LiteralValue::TimestampNs(ns),
        }
    }

    pub fn null() -> Self {
        Self::Literal {
            value: LiteralValue::Null,
        }
    }

    pub fn alias(self, alias: impl Into<String>) -> Self {
        Self::Alias {
            expr: Box::new(self),
            alias: alias.into(),
        }
    }

    pub fn eq(self, other: Self) -> Self {
        Self::Binary {
            left: Box::new(self),
            op: BinaryOp::Eq,
            right: Box::new(other),
        }
    }

    pub fn neq(self, other: Self) -> Self {
        Self::Binary {
            left: Box::new(self),
            op: BinaryOp::NotEq,
            right: Box::new(other),
        }
    }

    pub fn gt(self, other: Self) -> Self {
        Self::Binary {
            left: Box::new(self),
            op: BinaryOp::Gt,
            right: Box::new(other),
        }
    }

    pub fn gte(self, other: Self) -> Self {
        Self::Binary {
            left: Box::new(self),
            op: BinaryOp::GtEq,
            right: Box::new(other),
        }
    }

    pub fn lt(self, other: Self) -> Self {
        Self::Binary {
            left: Box::new(self),
            op: BinaryOp::Lt,
            right: Box::new(other),
        }
    }

    pub fn lte(self, other: Self) -> Self {
        Self::Binary {
            left: Box::new(self),
            op: BinaryOp::LtEq,
            right: Box::new(other),
        }
    }

    pub fn and(self, other: Self) -> Self {
        Self::Binary {
            left: Box::new(self),
            op: BinaryOp::And,
            right: Box::new(other),
        }
    }

    pub fn or(self, other: Self) -> Self {
        Self::Binary {
            left: Box::new(self),
            op: BinaryOp::Or,
            right: Box::new(other),
        }
    }

    /// Output display/column name for projections.
    pub fn output_name(&self) -> String {
        match self {
            Self::Alias { alias, .. } => alias.clone(),
            Self::Column { name } => name.clone(),
            Self::Wildcard => "*".to_string(),
            Self::Function {
                name,
                args,
                distinct,
            } => {
                let inner = if args.is_empty() {
                    String::new()
                } else if *distinct {
                    format!(
                        "distinct_{}",
                        args.iter()
                            .map(Self::output_name)
                            .collect::<Vec<_>>()
                            .join("_")
                    )
                } else {
                    args.iter()
                        .map(Self::output_name)
                        .collect::<Vec<_>>()
                        .join("_")
                };
                if inner == "*" || inner.is_empty() {
                    name.to_ascii_lowercase()
                } else {
                    format!("{}_{}", name.to_ascii_lowercase(), inner)
                }
            }
            other => other.to_sql(),
        }
    }

    /// Returns `true` if this expression tree contains an aggregate function (`COUNT`, `SUM`, `AVG`, `MIN`, `MAX`).
    pub fn contains_aggregate(&self) -> bool {
        match self {
            Self::Function { name, args, .. } => {
                matches!(
                    name.to_ascii_uppercase().as_str(),
                    "COUNT" | "SUM" | "AVG" | "MEAN" | "MIN" | "MAX"
                ) || args.iter().any(Self::contains_aggregate)
            }
            Self::Alias { expr, .. }
            | Self::Unary { expr, .. }
            | Self::Cast { expr, .. }
            | Self::Like { expr, .. } => expr.contains_aggregate(),
            Self::Binary { left, right, .. } => {
                left.contains_aggregate() || right.contains_aggregate()
            }
            Self::Between {
                expr, low, high, ..
            } => {
                expr.contains_aggregate()
                    || low.contains_aggregate()
                    || high.contains_aggregate()
            }
            Self::InList { expr, list, .. } => {
                expr.contains_aggregate() || list.iter().any(Self::contains_aggregate)
            }
            Self::Case {
                operand,
                when_then,
                else_expr,
            } => {
                operand
                    .as_deref()
                    .map(Self::contains_aggregate)
                    .unwrap_or(false)
                    || when_then
                        .iter()
                        .any(|(w, t)| w.contains_aggregate() || t.contains_aggregate())
                    || else_expr
                        .as_deref()
                        .map(Self::contains_aggregate)
                        .unwrap_or(false)
            }
            _ => false,
        }
    }
}

impl BaseExpression for Expression {
    fn expr_kind(&self) -> &'static str {
        match self {
            Self::Select(_) => "select",
            Self::Filter(_) => "filter",
            Self::Group(_) => "group",
            Self::View(_) => "view",
            Self::Project(_) => "project",
            Self::Sort(_) => "sort",
            Self::Limit(_) => "limit",
            Self::Join(_) => "join",
            Self::WriteInto(_) => "write_into",
            Self::MergeInto(_) => "merge_into",
            Self::TableRef { .. } => "table_ref",
            Self::Wildcard => "wildcard",
            Self::Column { .. } => "column",
            Self::Alias { .. } => "alias",
            Self::Literal { .. } => "literal",
            Self::Binary { .. } => "binary",
            Self::Unary { .. } => "unary",
            Self::Between { .. } => "between",
            Self::InList { .. } => "in_list",
            Self::Like { .. } => "like",
            Self::Cast { .. } => "cast",
            Self::Case { .. } => "case",
            Self::Function { .. } => "function",
        }
    }

    fn to_sql(&self) -> String {
        match self {
            Self::Select(s) => {
                let mut out = String::from("SELECT ");
                if s.distinct {
                    out.push_str("DISTINCT ");
                }
                if s.projections.is_empty() {
                    out.push('*');
                } else {
                    let projs: Vec<String> = s.projections.iter().map(Self::to_sql).collect();
                    out.push_str(&projs.join(", "));
                }
                if let Some(from) = &s.from {
                    out.push_str(" FROM ");
                    out.push_str(&from.to_sql());
                }
                if let Some(f) = &s.filter {
                    out.push_str(" WHERE ");
                    out.push_str(&f.to_sql());
                }
                if !s.group_by.is_empty() {
                    let keys: Vec<String> = s.group_by.iter().map(Self::to_sql).collect();
                    out.push_str(" GROUP BY ");
                    out.push_str(&keys.join(", "));
                }
                if let Some(h) = &s.having {
                    out.push_str(" HAVING ");
                    out.push_str(&h.to_sql());
                }
                if !s.order_by.is_empty() {
                    let ords: Vec<String> = s.order_by.iter().map(SortOrder::to_sql).collect();
                    out.push_str(" ORDER BY ");
                    out.push_str(&ords.join(", "));
                }
                if let Some(lim) = s.limit {
                    out.push_str(&format!(" LIMIT {lim}"));
                }
                if s.offset > 0 {
                    out.push_str(&format!(" OFFSET {}", s.offset));
                }
                out
            }
            Self::Filter(f) => match &f.input {
                Some(inp) => format!("SELECT * FROM ({}) WHERE {}", inp.to_sql(), f.predicate.to_sql()),
                None => f.predicate.to_sql(),
            },
            Self::Group(g) => {
                let mut projs: Vec<String> = g.keys.iter().map(Self::to_sql).collect();
                projs.extend(g.aggregates.iter().map(Self::to_sql));
                let mut out = format!("SELECT {}", projs.join(", "));
                if let Some(inp) = &g.input {
                    out.push_str(&format!(" FROM ({})", inp.to_sql()));
                }
                if !g.keys.is_empty() {
                    let ks: Vec<String> = g.keys.iter().map(Self::to_sql).collect();
                    out.push_str(&format!(" GROUP BY {}", ks.join(", ")));
                }
                if let Some(h) = &g.having {
                    out.push_str(&format!(" HAVING {}", h.to_sql()));
                }
                out
            }
            Self::View(v) => {
                let kw = if v.materialized {
                    "CREATE MATERIALIZED VIEW"
                } else {
                    "CREATE VIEW"
                };
                format!("{kw} {} AS {}", v.name, v.query.to_sql())
            }
            Self::Project(p) => {
                let cols: Vec<String> = p.exprs.iter().map(Self::to_sql).collect();
                match &p.input {
                    Some(inp) => format!("SELECT {} FROM ({})", cols.join(", "), inp.to_sql()),
                    None => format!("SELECT {}", cols.join(", ")),
                }
            }
            Self::Sort(s) => {
                let ords: Vec<String> = s.order_by.iter().map(SortOrder::to_sql).collect();
                match &s.input {
                    Some(inp) => format!("SELECT * FROM ({}) ORDER BY {}", inp.to_sql(), ords.join(", ")),
                    None => format!("ORDER BY {}", ords.join(", ")),
                }
            }
            Self::Limit(l) => match &l.input {
                Some(inp) => {
                    if l.offset > 0 {
                        format!(
                            "SELECT * FROM ({}) LIMIT {} OFFSET {}",
                            inp.to_sql(),
                            l.limit,
                            l.offset
                        )
                    } else {
                        format!("SELECT * FROM ({}) LIMIT {}", inp.to_sql(), l.limit)
                    }
                }
                None => format!("LIMIT {} OFFSET {}", l.limit, l.offset),
            },
            Self::Join(j) => {
                let left_sql = match j.left.as_ref() {
                    Self::Select(_) => format!("({})", j.left.to_sql()),
                    _ => j.left.to_sql(),
                };
                let right_sql = match j.right.as_ref() {
                    Self::Select(_) => format!("({})", j.right.to_sql()),
                    _ => j.right.to_sql(),
                };
                let mut out = format!("{left_sql} {} {right_sql}", j.kind.sql_keyword());
                if let Some(on) = &j.on {
                    out.push_str(&format!(" ON {}", on.to_sql()));
                } else if !j.using_columns.is_empty() {
                    out.push_str(&format!(" USING ({})", j.using_columns.join(", ")));
                }
                out
            }
            Self::WriteInto(w) => {
                let mut out = format!(
                    "WRITE INTO '{}' MODE {}",
                    w.target_uri.replace('\'', "''"),
                    w.mode.as_str().to_ascii_uppercase()
                );
                if let Some(by) = &w.by {
                    if !by.columns.is_empty() {
                        out.push_str(&format!(" BY ({})", by.columns.join(", ")));
                    }
                }
                out.push(' ');
                if let Some(raw) = &w.raw_query_sql {
                    out.push_str(raw);
                } else {
                    out.push_str(&w.query.to_sql());
                }
                out
            }
            Self::MergeInto(m) => {
                let mut out = format!("MERGE INTO '{}'", m.target_uri.replace('\'', "''"));
                if let Some(ta) = &m.target_alias {
                    out.push_str(&format!(" AS {ta}"));
                }
                out.push_str(" USING ");
                match &m.source {
                    MergeSource::Uri { uri } => {
                        out.push_str(&format!("'{}'", uri.replace('\'', "''")));
                    }
                    MergeSource::Query {
                        query,
                        raw_query_sql,
                    } => {
                        let q_str = raw_query_sql
                            .clone()
                            .unwrap_or_else(|| query.to_sql());
                        out.push_str(&format!("({q_str})"));
                    }
                }
                if let Some(sa) = &m.source_alias {
                    out.push_str(&format!(" AS {sa}"));
                }
                out.push_str(&format!(" ON {}", m.on.to_sql()));
                for wm in &m.when_matched {
                    out.push_str(" WHEN MATCHED");
                    if let Some(pred) = &wm.predicate {
                        out.push_str(&format!(" AND {}", pred.to_sql()));
                    }
                    match &wm.action {
                        MergeMatchedAction::UpdateAll => out.push_str(" THEN UPDATE SET *"),
                        MergeMatchedAction::UpdateSet { assignments } => {
                            let pairs: Vec<String> = assignments
                                .iter()
                                .map(|(c, e)| format!("{c} = {}", e.to_sql()))
                                .collect();
                            out.push_str(&format!(" THEN UPDATE SET {}", pairs.join(", ")));
                        }
                        MergeMatchedAction::Delete => out.push_str(" THEN DELETE"),
                    }
                }
                for wnm in &m.when_not_matched {
                    out.push_str(" WHEN NOT MATCHED");
                    if let Some(pred) = &wnm.predicate {
                        out.push_str(&format!(" AND {}", pred.to_sql()));
                    }
                    match &wnm.action {
                        MergeNotMatchedAction::InsertAll => out.push_str(" THEN INSERT *"),
                        MergeNotMatchedAction::InsertValues { columns, values } => {
                            let vals: Vec<String> = values.iter().map(Self::to_sql).collect();
                            if columns.is_empty() {
                                out.push_str(&format!(" THEN INSERT VALUES ({})", vals.join(", ")));
                            } else {
                                out.push_str(&format!(
                                    " THEN INSERT ({}) VALUES ({})",
                                    columns.join(", "),
                                    vals.join(", ")
                                ));
                            }
                        }
                    }
                }
                out
            }
            Self::TableRef {
                name,
                alias,
                branch,
                snapshot_id,
                as_of_ns,
            } => {
                let mut out = if name.contains(['/', ':', '-']) {
                    format!("\"{name}\"")
                } else {
                    name.clone()
                };
                if let Some(b) = branch {
                    out.push_str(&format!("@{b}"));
                }
                if let Some(sid) = snapshot_id {
                    out.push_str(&format!(" FOR VERSION AS OF {sid}"));
                } else if let Some(ts) = as_of_ns {
                    out.push_str(&format!(" FOR TIMESTAMP AS OF {ts}"));
                }
                if let Some(a) = alias {
                    out.push_str(&format!(" AS {a}"));
                }
                out
            }
            Self::Wildcard => "*".to_string(),
            Self::Column { name } => name.clone(),
            Self::Alias { expr, alias } => format!("{} AS {alias}", expr.to_sql()),
            Self::Literal { value } => value.to_sql(),
            Self::Binary { left, op, right } => {
                format!("({} {} {})", left.to_sql(), op.sql_symbol(), right.to_sql())
            }
            Self::Unary { op, expr } => match op {
                UnaryOp::Not => format!("(NOT {})", expr.to_sql()),
                UnaryOp::Neg => format!("(-{})", expr.to_sql()),
                UnaryOp::IsNull => format!("({} IS NULL)", expr.to_sql()),
                UnaryOp::IsNotNull => format!("({} IS NOT NULL)", expr.to_sql()),
                UnaryOp::IsTrue => format!("({} IS TRUE)", expr.to_sql()),
                UnaryOp::IsFalse => format!("({} IS FALSE)", expr.to_sql()),
            },
            Self::Between {
                expr,
                low,
                high,
                negated,
            } => {
                let kw = if *negated { "NOT BETWEEN" } else { "BETWEEN" };
                format!("({} {kw} {} AND {})", expr.to_sql(), low.to_sql(), high.to_sql())
            }
            Self::InList {
                expr,
                list,
                negated,
            } => {
                let kw = if *negated { "NOT IN" } else { "IN" };
                let items: Vec<String> = list.iter().map(Self::to_sql).collect();
                format!("({} {kw} ({}))", expr.to_sql(), items.join(", "))
            }
            Self::Like {
                expr,
                pattern,
                case_insensitive,
                negated,
            } => {
                let op = match (*negated, *case_insensitive) {
                    (false, false) => "LIKE",
                    (true, false) => "NOT LIKE",
                    (false, true) => "ILIKE",
                    (true, true) => "NOT ILIKE",
                };
                format!("({} {op} '{}')", expr.to_sql(), pattern.replace('\'', "''"))
            }
            Self::Cast { expr, target_type } => {
                format!("CAST({} AS {target_type})", expr.to_sql())
            }
            Self::Case {
                operand,
                when_then,
                else_expr,
            } => {
                let mut out = String::from("CASE");
                if let Some(op) = operand {
                    out.push(' ');
                    out.push_str(&op.to_sql());
                }
                for (w, t) in when_then {
                    out.push_str(&format!(" WHEN {} THEN {}", w.to_sql(), t.to_sql()));
                }
                if let Some(el) = else_expr {
                    out.push_str(&format!(" ELSE {}", el.to_sql()));
                }
                out.push_str(" END");
                out
            }
            Self::Function {
                name,
                args,
                distinct,
            } => {
                let items: Vec<String> = args.iter().map(Self::to_sql).collect();
                if *distinct {
                    format!("{} (DISTINCT {})", name.to_ascii_uppercase(), items.join(", "))
                } else {
                    format!("{}({})", name.to_ascii_uppercase(), items.join(", "))
                }
            }
        }
    }

    fn to_expression(&self) -> Expression {
        self.clone()
    }

    fn referenced_columns(&self) -> BTreeSet<String> {
        let mut cols = BTreeSet::new();
        let empty_tbl_aliases = BTreeSet::new();
        collect_referenced_cols(self, &empty_tbl_aliases, &mut cols);
        cols
    }

    fn simplify(&self) -> Expression {
        crate::expr::optimizer::simplify_expr(self)
    }

    fn evaluate_batch(&self, batch: &RecordBatch) -> Result<ArrayRef> {
        crate::expr::eval::evaluate_scalar(self, batch)
    }

    fn evaluate_predicate(&self, batch: &RecordBatch) -> Result<BooleanArray> {
        crate::expr::eval::evaluate_boolean_mask(self, batch)
    }

    fn filter_batch(&self, batch: &RecordBatch) -> Result<RecordBatch> {
        crate::expr::eval::filter_record_batch(self, batch)
    }

    fn execute_stream(
        &self,
        input: RecordBatchStream,
        input_schema: Arc<Schema>,
    ) -> Result<RecordBatchStream> {
        crate::expr::eval::execute_expression_stream(self, input, input_schema)
    }

    fn prune_chunk(&self, stats: &ChunkZoneStats, schema: &Schema) -> PruningVerdict {
        crate::expr::optimizer::prune_chunk_stats(self, stats, schema)
    }
}

impl fmt::Display for Expression {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.to_sql())
    }
}

fn collect_table_aliases(from_expr: &Expression, out: &mut BTreeSet<String>) {
    match from_expr {
        Expression::TableRef { alias: Some(a), .. } => {
            out.insert(a.to_ascii_lowercase());
        }
        Expression::Join(j) => {
            collect_table_aliases(&j.left, out);
            collect_table_aliases(&j.right, out);
        }
        Expression::Alias { expr, alias } => {
            out.insert(alias.to_ascii_lowercase());
            collect_table_aliases(expr, out);
        }
        _ => {}
    }
}

fn collect_referenced_cols(
    expr: &Expression,
    table_aliases: &BTreeSet<String>,
    out: &mut BTreeSet<String>,
) {
    match expr {
        Expression::Select(s) => {
            let mut local_tbl_aliases = table_aliases.clone();
            if let Some(from) = &s.from {
                collect_table_aliases(from, &mut local_tbl_aliases);
            }
            let mut aliases = BTreeSet::new();
            for p in &s.projections {
                if let Expression::Alias { alias, expr: inner } = p {
                    aliases.insert(alias.clone());
                    collect_referenced_cols(inner, &local_tbl_aliases, out);
                } else {
                    collect_referenced_cols(p, &local_tbl_aliases, out);
                }
            }
            if let Some(from) = &s.from {
                collect_referenced_cols(from, &local_tbl_aliases, out);
            }
            if let Some(f) = &s.filter {
                collect_referenced_cols(f, &local_tbl_aliases, out);
            }
            for g in &s.group_by {
                if let Expression::Column { name } = g {
                    if aliases.contains(name) {
                        continue;
                    }
                }
                collect_referenced_cols(g, &local_tbl_aliases, out);
            }
            if let Some(h) = &s.having {
                let mut h_cols = BTreeSet::new();
                collect_referenced_cols(h, &local_tbl_aliases, &mut h_cols);
                for c in h_cols {
                    if !aliases.contains(&c) {
                        out.insert(c);
                    }
                }
            }
            for ord in &s.order_by {
                let mut o_cols = BTreeSet::new();
                collect_referenced_cols(&ord.expr, &local_tbl_aliases, &mut o_cols);
                for c in o_cols {
                    if !aliases.contains(&c) {
                        out.insert(c);
                    }
                }
            }
        }
        Expression::Join(j) => {
            collect_referenced_cols(&j.left, table_aliases, out);
            collect_referenced_cols(&j.right, table_aliases, out);
            if let Some(on) = &j.on {
                collect_referenced_cols(on, table_aliases, out);
            }
            for u in &j.using_columns {
                out.insert(u.clone());
            }
        }
        Expression::WriteInto(w) => {
            collect_referenced_cols(&w.query, table_aliases, out);
        }
        Expression::MergeInto(m) => {
            let mut local_tbl_aliases = table_aliases.clone();
            if let Some(ta) = &m.target_alias {
                local_tbl_aliases.insert(ta.to_ascii_lowercase());
            }
            if let Some(sa) = &m.source_alias {
                local_tbl_aliases.insert(sa.to_ascii_lowercase());
            }
            if let MergeSource::Query { query, .. } = &m.source {
                collect_referenced_cols(query, &local_tbl_aliases, out);
            }
            collect_referenced_cols(&m.on, &local_tbl_aliases, out);
            for wm in &m.when_matched {
                if let Some(p) = &wm.predicate {
                    collect_referenced_cols(p, &local_tbl_aliases, out);
                }
                if let MergeMatchedAction::UpdateSet { assignments } = &wm.action {
                    for (_, e) in assignments {
                        collect_referenced_cols(e, &local_tbl_aliases, out);
                    }
                }
            }
            for wnm in &m.when_not_matched {
                if let Some(p) = &wnm.predicate {
                    collect_referenced_cols(p, &local_tbl_aliases, out);
                }
                if let MergeNotMatchedAction::InsertValues { values, .. } = &wnm.action {
                    for v in values {
                        collect_referenced_cols(v, &local_tbl_aliases, out);
                    }
                }
            }
        }
        Expression::Filter(f) => {
            if let Some(inp) = &f.input {
                collect_referenced_cols(inp, table_aliases, out);
            }
            collect_referenced_cols(&f.predicate, table_aliases, out);
        }
        Expression::Group(g) => {
            if let Some(inp) = &g.input {
                collect_referenced_cols(inp, table_aliases, out);
            }
            for k in &g.keys {
                collect_referenced_cols(k, table_aliases, out);
            }
            for a in &g.aggregates {
                collect_referenced_cols(a, table_aliases, out);
            }
            if let Some(h) = &g.having {
                collect_referenced_cols(h, table_aliases, out);
            }
        }
        Expression::View(v) => collect_referenced_cols(&v.query, table_aliases, out),
        Expression::Project(p) => {
            if let Some(inp) = &p.input {
                collect_referenced_cols(inp, table_aliases, out);
            }
            for e in &p.exprs {
                collect_referenced_cols(e, table_aliases, out);
            }
        }
        Expression::Sort(s) => {
            if let Some(inp) = &s.input {
                collect_referenced_cols(inp, table_aliases, out);
            }
            for o in &s.order_by {
                collect_referenced_cols(&o.expr, table_aliases, out);
            }
        }
        Expression::Limit(l) => {
            if let Some(inp) = &l.input {
                collect_referenced_cols(inp, table_aliases, out);
            }
        }
        Expression::Column { name } => {
            // Strip leading SQL table alias when `u.id` refers to table alias `u`,
            // while keeping `variant_meta` as physical root column for `variant_meta.layer`!
            let effective = match name.split_once('.') {
                Some((prefix, rest))
                    if !rest.is_empty()
                        && table_aliases.contains(&prefix.to_ascii_lowercase()) =>
                {
                    rest
                }
                _ => name.as_str(),
            };
            let base = effective.split('.').next().unwrap_or(effective);
            if !base.is_empty() && base != "*" {
                out.insert(base.to_string());
            }
        }
        Expression::Alias { expr, .. }
        | Expression::Unary { expr, .. }
        | Expression::Cast { expr, .. }
        | Expression::Like { expr, .. } => collect_referenced_cols(expr, table_aliases, out),
        Expression::Binary { left, right, .. } => {
            collect_referenced_cols(left, table_aliases, out);
            collect_referenced_cols(right, table_aliases, out);
        }
        Expression::Between {
            expr, low, high, ..
        } => {
            collect_referenced_cols(expr, table_aliases, out);
            collect_referenced_cols(low, table_aliases, out);
            collect_referenced_cols(high, table_aliases, out);
        }
        Expression::InList { expr, list, .. } => {
            collect_referenced_cols(expr, table_aliases, out);
            for item in list {
                collect_referenced_cols(item, table_aliases, out);
            }
        }
        Expression::Case {
            operand,
            when_then,
            else_expr,
        } => {
            if let Some(op) = operand {
                collect_referenced_cols(op, table_aliases, out);
            }
            for (w, t) in when_then {
                collect_referenced_cols(w, table_aliases, out);
                collect_referenced_cols(t, table_aliases, out);
            }
            if let Some(el) = else_expr {
                collect_referenced_cols(el, table_aliases, out);
            }
        }
        Expression::Function { args, .. } => {
            for a in args {
                collect_referenced_cols(a, table_aliases, out);
            }
        }
        Expression::TableRef { .. } | Expression::Wildcard | Expression::Literal { .. } => {}
    }
}
