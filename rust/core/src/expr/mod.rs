//! Centralized Expression Engine (`BaseExpression` trait & `Expression` enum).
//!
//! Provides:
//! - Unified SQL-like & eval expression parsing (`SELECT`, `WHERE`, `GROUP BY`, `HAVING`, `ORDER BY`,
//!   `LIMIT`, `OFFSET`, `CREATE [MATERIALIZED] VIEW`, `FILTER`, C-style & SQL predicates, `CAST`,
//!   `CASE`, `LIKE`/`ILIKE`, `IN`, `BETWEEN`, and semi-structured `VariantValue` dot-paths).
//! - Algebraic constant folding & expression simplification ([`simplify_expr`]).
//! - Three-valued zone-map & hourly partition bitmap pruning ([`PruningVerdict`], [`prune_chunk_stats`]).
//! - Storage pushdown planner for Apache Iceberg v3 ([`IcebergPushdownPlan`], [`plan_iceberg_pushdown`]).
//! - Vectorized Apache Arrow `RecordBatch` evaluation, streaming Top-K & hash aggregation, and
//!   centralized Arrow `Schema` / `Field` metadata serialization & statistics collection.

pub mod ast;
pub mod eval;
pub mod optimizer;
pub mod parser;

pub use ast::{
    ARROW_EXPR_JSON_META_KEY, ARROW_EXPR_SQL_META_KEY, ARROW_FIELD_MAX_META_KEY,
    ARROW_FIELD_MIN_META_KEY, ARROW_FIELD_NON_NULL_COUNT_META_KEY, ARROW_FIELD_NULL_COUNT_META_KEY,
    ARROW_FIELD_SOURCE_EXPR_META_KEY, ARROW_STATS_BATCH_COUNT_META_KEY,
    ARROW_STATS_PRUNED_FILES_META_KEY, ARROW_STATS_PRUNED_ROWS_META_KEY,
    ARROW_STATS_ROW_COUNT_META_KEY, ARROW_STATS_SCANNED_FILES_META_KEY, BaseExpression, BinaryOp,
    Expression, FilterExpr, GroupExpr, JoinExpr, JoinKind, LimitExpr, LiteralValue, MergeIntoExpr,
    MergeMatchedAction, MergeNotMatchedAction, MergeSource, MergeWhenMatched, MergeWhenNotMatched,
    ProjectExpr, PruningVerdict, SelectExpr, SortExpr, SortOrder, SqlDmlOutcome, UnaryOp, ViewExpr,
    WriteIntoExpr, extract_merge_equi_join_keys,
};
pub use eval::{
    StreamStatsCollector, apply_merge_into_batches, apply_write_into_batches, cast_array_flexible,
    cast_array_flexible_with_field, evaluate_boolean_mask, evaluate_scalar,
    execute_expression_stream, execute_expression_stream_with_meta, execute_uri_sql,
    extract_literal_at, filter_record_batch, parse_sql_target_datatype, slice_stream_limit_offset,
    sort_record_batch, sort_record_batch_with_limit, wrap_stream_with_stats,
};
pub use optimizer::{
    IcebergPushdownPlan, column_names_match_or_ts_alias, compare_literals,
    contains_aggregate_function, is_aggregate_function_name, parse_literal_timestamp_ns,
    parse_str_timestamp_ns, plan_iceberg_pushdown, prune_chunk_stats, query_requires_all_columns,
    resolve_domain_enum_code, simplify_expr,
};
pub use parser::{parse_expression, parse_filter_only};
