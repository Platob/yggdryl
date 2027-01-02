# Apache Iceberg v3 (`format-version: 3`)

Yggdryl implements native **Apache Iceberg Format Version 3** (`rust/core/src/iceberg/`), compiling cleanly on both native servers (`file://`, `s3://`, REST Catalog) and `wasm32-wasip1` (`mem://` in-memory lakehouse tables).

---

## 1. Iceberg v3 Capabilities in Yggdryl

| Iceberg v3 Feature | Implementation Details |
| :--- | :--- |
| **`format-version: 3` Metadata** | Atomic `v<N>.metadata.json` commits with optimistic concurrency & configurable snapshot retry policies |
| **Nanosecond Timestamps (`timestamptz_ns`)** | First-class 64-bit UTC nanosecond timestamps (`i64`) aligned with Arrow `Timestamp(Nanosecond, Some("UTC"))` |
| **Semi-Structured `Variant`** | Native binary `Variant` columns for schema-flexible JSON/event payloads alongside strongly typed columns |
| **Roaring `DeletionVector` (`delete-where`)** | Row-level deletes emit compact Puffin/Roaring bitmap deletion vectors without rewriting underlying Parquet data files |
| **Partition Transforms** | `identity(col)`, `bucket[N](col)`, `truncate[W](col)`, `hour(ts)`, `day(ts)`, `month(ts)`, `year(ts)` |
| **Branches & Tags** | Git-like snapshot refs (`main`, `staging`, `v1.0-release`) for zero-copy isolated experimentation and audit time-travel |
| **Zone-Map Manifest Pruning** | Evaluates `Expression` predicates against manifest & data-file lower/upper bounds (`PruningVerdict`) |
| **Compaction & Snapshot Expiration** | `compact` merges small files & reconciles deletion vectors; `expire-snapshots` reclaims unreferenced historical snapshots |

---

## 2. Live Verified Apache Iceberg v3 Execution Trace

<!-- YGGDRYL_LIVE_ICEBERG_TRACE -->

---

## 3. CLI Lakehouse Workflows

```bash
# 1. Initialize a new Apache Iceberg v3 table with initial rows
yggdryl iceberg init ./lake/orders \
  --input '[{"id":1,"region":"eu","amount":120},{"id":2,"region":"us","amount":85},{"id":3,"region":"apac","amount":240}]'

# 2. Configure an Iceberg v3 partition spec (8-way hash bucket on id + identity on region)
yggdryl iceberg partition-spec ./lake/orders --set "bucket[8](id),identity(region)"

# 3. Upsert rows using MergeBy on key `id`
yggdryl iceberg write ./lake/orders --mode merge-by --by id \
  --input '[{"id":2,"amount":195},{"id":4,"region":"eu","amount":310}]'

# 4. Create zero-copy branches and immutable tags
yggdryl iceberg branch ./lake/orders staging
yggdryl iceberg tag ./lake/orders q1-close

# 5. Emit Iceberg v3 DeletionVectors without rewriting Parquet data files
yggdryl iceberg delete-where ./lake/orders "amount < 150"

# 6. Query, inspect snapshots, compact small files, and expire old snapshots
yggdryl iceberg query ./lake/orders --where "region = 'eu'"
yggdryl iceberg snapshots ./lake/orders
yggdryl iceberg compact ./lake/orders
yggdryl iceberg expire-snapshots ./lake/orders --retain-last 3
```

---

## 4. Running Apache Iceberg v3 in Browser / Node WebAssembly (`mem://`)

Because `yggdryl-wasm` includes the complete pure-Rust Iceberg v3 catalog over `mem://` URIs, you can create, branch, delete-where, and query Iceberg v3 tables completely in memory inside Node.js or a static browser page:

```typescript
import { loadYggdrylBrowserWasm } from "@yggdryl/wasm/browser";

const wasm = await loadYggdrylBrowserWasm("./assets/yggdryl_wasm.wasm");

wasm.rpc("data.write", {
  uri: "mem://playground/events",
  format: "iceberg",
  mode: "overwrite",
  rows: [
    { id: 1, status: "active", latency_ms: 12 },
    { id: 2, status: "stale", latency_ms: 94 },
    { id: 3, status: "active", latency_ms: 19 },
  ],
});

wasm.rpc("iceberg.create_branch", { uri: "mem://playground/events", branch: "experiment" });
wasm.rpc("iceberg.delete_where", { uri: "mem://playground/events", where: "status = 'stale'" });

const rows = wasm.rpc("iceberg.query", { uri: "mem://playground/events" });
console.log(rows);
```
