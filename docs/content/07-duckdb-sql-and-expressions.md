# DuckDB 2.0 SQL & Vectorized Arrow Expressions

Yggdryl combines two complementary relational execution tiers:
1. **`expr::{BaseExpression, Expression}` (Pure Rust + WebAssembly)**: Lightweight SQL predicate & projection parser, constant folder, vectorized Arrow 60 batch evaluator, and zone-map min/max `PruningVerdict` engine compiled for both native targets and `wasm32-wasip1`.
2. **`duckdb_ext::YggdrylDuckDb` (Native C++ DuckDB 2.0 + Yggdryl Table Functions)**: Full analytical SQL engine supporting multi-URI `JOIN`s, `CTE`s, `WINDOW` functions, `PIVOT`, `QUALIFY`, adaptive out-of-core spill, and bounded-memory streaming export to any of Yggdryl's 9 table formats using all 6 `WriteMode`s.

---

## 1. Vectorized `Expression` Engine & Zone-Map Pruning

Every `WHERE` clause passed to `yggdryl data read`, `yggdryl data write --mode overwrite-range`, or `yggdryl iceberg query` is parsed into an `Expression` AST (`rust/core/src/expr/`):
- **Constant Folding**: Simplifies static subtrees (e.g. `20 * 50 > 500 AND region = 'eu'` -> `region = 'eu'`) prior to batch evaluation.
- **Zone-Map `PruningVerdict`**: Evaluates `Expression` against Parquet row-group or Iceberg manifest `(min, max, null_count)` column statistics to emit `PruningVerdict::MustSkip`, `PruningVerdict::MayMatch`, or `PruningVerdict::AlwaysMatch`—skipping entire files and row groups without decompressing bytes.
- **SQL Surface**: Supports `AND`, `OR`, `NOT`, `=`, `!=`, `<`, `<=`, `>`, `>=`, `IN (...)`, `BETWEEN ... AND ...`, `IS NULL`, `IS NOT NULL`, `LIKE` / `ILIKE`, `CASE WHEN`, arithmetic (`+`, `-`, `*`, `/`, `%`), and scalar functions (`LOWER`, `UPPER`, `COALESCE`, `LENGTH`, `ABS`, `ROUND`, `CAST`).

```typescript
import { loadYggdrylBrowserWasm } from "@yggdryl/wasm/browser";

const wasm = await loadYggdrylBrowserWasm("./assets/yggdryl_wasm.wasm");

const ast = wasm.parseExpression("region IN ('eu', 'us') AND latency_ms <= 50");
const evalRes = wasm.evaluateSql(
  "SELECT id, UPPER(region) AS region_code, v * 2 AS doubled FROM input WHERE v >= 20 ORDER BY doubled DESC",
  [
    { id: 1, region: "eu", v: 10 },
    { id: 2, region: "us", v: 25 },
    { id: 3, region: "apac", v: 40 },
  ],
);
console.log(ast, evalRes.rows);
```

---

## 2. DuckDB 2.0 + Yggdryl Custom Table & Scalar Functions

When running through `yggdryl sql` (or MCP `yggdryl_sql`), Yggdryl registers custom functions inside DuckDB 2.0:

| Function | Signature | Description |
| :--- | :--- | :--- |
| **`yggdryl_scan`** | `yggdryl_scan('<uri>')` | Streams any Yggdryl `Table` URI (`.parquet`, `.arrow`, `.avro`, `.jsonl.zst`, `.zip#entry`, `s3://`, `mem://`) into DuckDB via zero-copy Arrow C Data Interface |
| **`yggdryl_iceberg`** | `yggdryl_iceberg('<uri>')` | Reads an Apache Iceberg v3 table (honoring roaring `DeletionVector`s, branches, and snapshot isolation) |
| **`yggdryl_ls`** | `yggdryl_ls('<uri>', recursive)` | Queries storage directory listings as a relational table (`uri`, `scheme`, `size_bytes`, `media_type`) |
| **`yggdryl_glob`** | `yggdryl_glob('<uri>', '<pattern>')` | Streams glob-matched local or S3 URIs directly into SQL pipelines |
| **`yggdryl_media_type`** | `yggdryl_media_type('<uri>')` | Extracts canonical MIME type + chained compression codecs |
| **`yggdryl_uuid_v7`** | `yggdryl_uuid_v7()` | Generates monotonic RFC 9562 UUIDv7 identifiers per row |

---

## 3. Multi-Source `--bind` & Streaming `--out` Materialization

Bind multiple heterogeneous storage schemes into named SQL views and stream the query result directly into an output dataset using any of the 6 `WriteMode`s:

```bash
# Join local Arrow IPC with compressed JSONL and upsert results into Parquet via merge-by
yggdryl sql "
  SELECT
    u.id,
    u.region,
    COUNT(e.event_id) AS event_count,
    SUM(e.amount) AS total_amount
  FROM users u
  LEFT JOIN events e ON u.id = e.user_id
  GROUP BY u.id, u.region
  ORDER BY total_amount DESC
" \
  --bind users=./dim_users.arrow \
  --bind events=./fact_events.jsonl.zst \
  --out ./mart_revenue.parquet \
  --mode merge-by \
  --by id
```
