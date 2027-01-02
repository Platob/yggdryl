# DuckDB 2.0 Extension, URI-Native SQL, `MERGE INTO` DML & Arrow Expressions

Yggdryl combines two complementary relational execution tiers:
1. **`expr::{BaseExpression, Expression}` (Pure Rust + Universal WebAssembly)**: Lightweight SQL predicate & projection parser, constant folder, vectorized Arrow 60 batch evaluator, and zone-map min/max `PruningVerdict` engine compiled for both native targets and `wasm32-wasip1`.
2. **`duckdb_ext::YggdrylDuckDb` (Native C++ DuckDB 2.0 + Yggdryl Extension)**: Full analytical & transactional SQL engine supporting **inline URI-native `FROM './file.arrow'` scans without `--bind`**, **URI-native `MERGE INTO` / `WRITE INTO` DML**, multi-cloud `s3://` / `s3tables://` / Excel `.xlsx#Sheet` / Apache Iceberg v3 joins, `CTE`s, `WINDOW` functions, `PIVOT`, `QUALIFY`, and adaptive out-of-core spill.

---

## 1. Installing & Loading the Yggdryl DuckDB Extension

Yggdryl's DuckDB extension can be used **zero-install** directly inside the Yggdryl CLI / MCP server, or loaded into **standalone DuckDB** (CLI, Python, Node.js, R, JDBC):

### Mode A: Embedded Zero-Install (`yggdryl sql` & MCP `yggdryl_sql`)

No manual extension installation is required when running `yggdryl sql` or calling the `yggdryl_sql` MCP tool—`yggdryl-daemon` statically links and auto-loads every `yggdryl_*` table and scalar function on startup:

```bash
# Inspect active Yggdryl DuckDB extension status & registered functions
yggdryl sql --install-duckdb-ext

# Or open the built-in CLI extension reference anytime
yggdryl docs show duckdb-ext
```

### Mode B: Standalone DuckDB CLI, Python & Node.js (`INSTALL` / `LOAD`)

To load Yggdryl's 10-format URI scanner, Iceberg v3 reader, XXH3 hashers, and RFC 9562 UUIDv7 generators inside standalone DuckDB:

```sql
-- 1. Install and load from the DuckDB Community Extension repository:
INSTALL yggdryl FROM community;
LOAD yggdryl;

-- 2. Or load a locally built extension binary (start DuckDB with -unsigned):
-- $ duckdb -unsigned
LOAD './rust/target/release/yggdryl.duckdb_extension';

-- Immediately query any Yggdryl URI, S3 ARN, Excel sheet, or Iceberg v3 table:
SELECT yggdryl_uuid_v7() AS row_uuid, *
FROM yggdryl_scan('s3://my-profile@lake/events.jsonl.zst?region=eu-central-2')
LIMIT 10;
```

```python
# Python standalone DuckDB usage
import duckdb

con = duckdb.connect(config={"allow_unsigned_extensions": "true"})
con.execute("INSTALL yggdryl FROM community; LOAD yggdryl;")
df = con.execute("""
    SELECT region, COUNT(*) AS n, yggdryl_xxh3_64(region) AS region_hash
    FROM yggdryl_iceberg('s3://yggdryl-lake/orders_v3')
    GROUP BY region
""").fetch_arrow_table()
```

---

## 2. Registered Yggdryl DuckDB Table & Scalar Functions

| Function | Kind | Signature | Description |
| :--- | :--- | :--- | :--- |
| **`yggdryl_scan`** | Table | `yggdryl_scan('<uri>')` | Streams any of Yggdryl's 10 `Table` formats (`.parquet`, `.arrow`, `.avro`, `.xlsx#Sheet`, `.jsonl.zst`, `.zip#entry`, `s3://`, `mem://`) into DuckDB via zero-copy Arrow C Data Interface |
| **`yggdryl_iceberg`** | Table | `yggdryl_iceberg('<uri>')` | Reads an Apache Iceberg v3 table honoring roaring `DeletionVector`s, branches, and snapshot isolation |
| **`yggdryl_ls`** | Table | `yggdryl_ls('<uri>', recursive)` | Queries directory or S3 prefix listings as relational rows (`uri`, `scheme`, `size_bytes`, `media_type`) |
| **`yggdryl_glob`** | Table | `yggdryl_glob('<pattern>')` | Streams wildcard-matched local or S3 URIs directly into SQL pipelines |
| **`yggdryl_media_type`** | Scalar | `yggdryl_media_type('<uri>')` | Extracts canonical semantic MIME type + chained compression codecs |
| **`yggdryl_xxh3_64`** | Scalar | `yggdryl_xxh3_64(val [, seed])` | Computes deterministic 64-bit `UBIGINT` / hex XXH3 hash over `VARCHAR` or `BLOB` columns |
| **`yggdryl_xxh3_128`** | Scalar | `yggdryl_xxh3_128(val [, seed])` | Computes deterministic 128-bit hex XXH3 digest over `VARCHAR` or `BLOB` columns |
| **`yggdryl_uuid_v7`** | Scalar | `yggdryl_uuid_v7()` | Generates monotonic time-ordered RFC 9562 UUIDv7 identifiers per row |
| **`yggdryl_uuid_event`** | Scalar | `yggdryl_uuid_event(ts_ns, key)` | Generates a deterministic 64-bit-nanosecond-timestamped event UUIDv7 derived from `(ts_ns, key)` |

---

## 3. URI-Native SQL & Transactional `MERGE INTO` / `WRITE INTO` DML

With Yggdryl's URI-SQL rewriter, you do **not** need `--bind` or `--out` flags to join heterogeneous formats or materialize upserts—reference any local path, chained compressed file, Excel `#Sheet`, S3 URI, AWS ARN, or Iceberg v3 locator directly inside `FROM`, `JOIN`, `MERGE INTO`, or `WRITE INTO`!

### Direct Multi-Format URI `SELECT` (Zero `--bind` Boilerplate)

```bash
# Join local Arrow IPC with Zstd-compressed JSONL and an Excel worksheet inline:
yggdryl sql "
  SELECT
    u.id,
    u.region,
    t.quota,
    COUNT(e.event_id) AS event_count,
    COALESCE(SUM(e.amount), 0) AS total_amount
  FROM './dim_users.arrow' u
  LEFT JOIN './fact_events.jsonl.zst' e ON u.id = e.user_id
  LEFT JOIN './targets.xlsx#RegionalQuotas' t ON u.region = t.region
  GROUP BY u.id, u.region, t.quota
  ORDER BY total_amount DESC
"
```

### URI-Native `MERGE INTO` & `WRITE INTO` DML

`yggdryl sql` natively executes `MERGE INTO '<target_uri>'` (mapped onto Yggdryl's transactional `WriteMode::MergeBy` with partial-column retention and schema evolution) as well as `WRITE INTO '<target_uri>'` / `INSERT INTO '<target_uri>'` / `COPY (...) TO '<target_uri>'`, returning a structured DML write report (`{ dml: true, target_uri, mode, rows_affected, write_report }`):

```bash
# Upsert aggregated revenue directly into Parquet (or s3:// / iceberg://) via SQL MERGE INTO:
yggdryl sql "
  MERGE INTO './mart_revenue.parquet' AS m
  USING (
    SELECT
      u.id,
      u.region,
      COUNT(e.event_id) AS event_count,
      SUM(e.amount) AS total_amount,
      yggdryl_uuid_event(MAX(e.ts_ns), CAST(u.id AS VARCHAR)) AS last_event_uuid
    FROM './dim_users.arrow' u
    LEFT JOIN './fact_events.jsonl.zst' e ON u.id = e.user_id
    GROUP BY u.id, u.region
  ) AS s
  ON m.id = s.id
  WHEN MATCHED THEN UPDATE SET *
  WHEN NOT MATCHED THEN INSERT *
"

# Or overwrite / append directly with WRITE INTO:
yggdryl sql "
  WRITE INTO 's3://my-profile@yggdryl-lake/marts/top_regions.parquet?region=eu-central-2'
  SELECT region, SUM(total_amount) AS revenue
  FROM './mart_revenue.parquet'
  GROUP BY region
  ORDER BY revenue DESC
"
```

> [!NOTE]
> Explicit `--bind name=uri` and `--out <uri> --mode <write_mode> --by <cols>` flags remain 100% supported when parameterizing dynamic URIs from shell scripts or CI pipelines.

---

## 4. Vectorized `Expression` Engine & Zone-Map Pruning (`@yggdryl/wasm/universal`)

Every `WHERE` clause passed to `yggdryl table read`, `yggdryl table write --mode overwrite-range`, or `yggdryl iceberg query` is also compiled into a pure-Rust `Expression` AST (`rust/core/src/expr/`):
- **Constant Folding**: Simplifies static subtrees (e.g. `20 * 50 > 500 AND region = 'eu'` -> `region = 'eu'`) prior to batch evaluation.
- **Zone-Map `PruningVerdict`**: Evaluates `Expression` against Parquet row-group or Iceberg manifest `(min, max, null_count)` column statistics to emit `PruningVerdict::MustSkip`, `PruningVerdict::MayMatch`, or `PruningVerdict::AlwaysMatch`—skipping entire files and row groups without decompressing bytes.

```typescript
import { loadYggdrylUniversalWasm } from "@yggdryl/wasm/universal";

const wasm = await loadYggdrylUniversalWasm("./assets/yggdryl_wasm.wasm.gz");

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
