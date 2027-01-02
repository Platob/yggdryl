# Universal 9-Format Data I/O & 6 Generic Write Modes

Yggdryl's **`BaseTable`** trait and unified **`Table`** enum (`rust/core/src/table/`) provide a single streaming Apache Arrow 60 data plane across **9 tabular & lakehouse formats**, transparent chained compression, virtual `.zip#entry` archives, automatic schema evolution, and **6 generic `WriteMode`s** powered by **`BySelector`**.

---

## 1. Supported Formats & Transparent Compression

| Format (`TableFormat`) | Extensions / Schemes | Single-File WASM | Multi-Part Folder & Cloud | Highlights |
| :--- | :--- | :--- | :--- | :--- |
| **Apache Parquet** | `.parquet`, `.pq` | Yes | Yes | Columnar Zstd/Snappy row-groups, zone-map min/max pruning |
| **Apache Arrow IPC** | `.arrow`, `.ipc`, `.feather` | Yes | Yes | Zero-copy `mmap` RecordBatch streaming (Windows lock-safe) |
| **Apache Iceberg v3** | `iceberg://`, folder w/ `metadata/` | `mem://` & Local | Local, S3 & REST Catalog | `format-version: 3`, `timestamptz_ns`, `Variant`, `DeletionVector` |
| **Auto-Spill DRAM** | `dram://`, `mem://` | Yes | Yes | Ultra-fast RAM tables with automatic spill to `mmap` disk |
| **Apache Avro** | `.avro` | Yes | Yes | Row-oriented schema-embedded binary interchange |
| **JSON Lines** | `.jsonl`, `.ndjson` | Yes | Yes | Streaming newline-delimited JSON records |
| **JSON Array** | `.json` | Yes | Yes | Structured JSON array / object documents |
| **CSV** | `.csv` | Yes | Yes | RFC 4180 comma-separated values with type inference |
| **TSV** | `.tsv` | Yes | Yes | Tab-separated values with escaped string handling |

> [!TIP]
> **Chained Compression & Virtual `.zip#entry` Locators**: Append `.gz`, `.zst`, or `.lz4` to any file format (e.g. `./events.jsonl.zst` or `s3://lake/raw.csv.gz`) or address entries inside zip archives directly (`./bundle.zip#data/2027.parquet`) without manual extraction!

---

## 2. The 6 Generic `WriteMode`s & `BySelector`

Every format—not just Iceberg!—supports all 6 transactional write semantics uniformly across `yggdryl data write`, `yggdryl data convert`, `yggdryl sql --out`, MCP `yggdryl_data_write`, and `@yggdryl/wasm`:

| `WriteMode` | CLI Flag | Required Selector | Behavior |
| :--- | :--- | :--- | :--- |
| **`Append`** | `--mode append` | None | Appends incoming batches (auto-creates target if missing; auto-evolves new columns) |
| **`Overwrite`** | `--mode overwrite` | None | Atomically replaces the entire target dataset with the incoming batches |
| **`OverwriteRange`** | `--mode overwrite-range` | `--where "<sql_predicate>"` (or `--by`) | Replaces only existing rows matching the predicate while preserving all non-matching rows |
| **`AppendBy`** | `--mode append-by` | `--by col1[,col2]` | **Insert-if-absent**: skips incoming rows whose composite key already exists in target; appends only new keys |
| **`MergeBy`** | `--mode merge-by` | `--by col1[,col2]` `[--order-by col]` `[--keep first\|last]` | **Upsert + Partial-Column Retention**: updates matching keys, preserves existing non-null columns omitted from incoming payload, deduplicates incoming collisions via `--order-by` & `--keep`, and inserts new keys |
| **`ErrorIfExists`** | `--mode error-if-exists` | None | Succeeds only if target does not exist or is empty; fails safely with `AlreadyExists` otherwise |

---

## 3. Auto-Cast, 3-Pass Column Resolution & Schema Evolution

- **3-Pass Column Resolution**: Projection (`--select`) and key selectors (`--by`) resolve columns via `exact match` -> `case-insensitive match` -> `snake_case normalized match`.
- **Optimistic Missing-Source Reads**: Reading a non-existent table URI returns `0` rows gracefully rather than crashing pipelines.
- **Partial-Column `MergeBy` & Schema Evolution**: If an existing table has `(id, region, tier, v)` and an incoming `merge-by` batch supplies only `[{"id": 1, "v": 99, "note": "upgraded"}]`, Yggdryl retains `region` and `tier` for `id=1`, updates `v=99`, and evolves the table schema to include nullable `note`!

<!-- YGGDRYL_LIVE_DATA_IO_TRACE -->

---

## CLI & Node.js WebAssembly Examples

```bash
# 1. Create dataset
yggdryl data write ./metrics.parquet --mode overwrite \
  --input '[{"tenant":"acme","id":1,"region":"eu","score":80},{"tenant":"acme","id":2,"region":"us","score":75}]'

# 2. Composite-key MergeBy upsert (--by tenant,id) with partial columns & new column evolution
yggdryl data write ./metrics.parquet --mode merge-by --by tenant,id --order-by score --keep last \
  --input '[{"tenant":"acme","id":1,"score":98,"verified":true},{"tenant":"globex","id":1,"region":"apac","score":91}]'

# 3. OverwriteRange with SQL IN predicate
yggdryl data write ./metrics.parquet --mode overwrite-range --where "region IN ('us')" \
  --input '[{"tenant":"acme","id":2,"region":"us","score":88,"verified":true}]'

# 4. Convert Parquet -> Zstd-compressed JSONL or Avro
yggdryl data convert ./metrics.parquet ./metrics.jsonl.zst --mode overwrite
yggdryl data convert ./metrics.parquet ./metrics.avro --mode overwrite
```

### Zero-Copy Binary Table I/O in Node.js & Browser (`@yggdryl/wasm/browser`)

```typescript
import { loadYggdrylBrowserWasm } from "@yggdryl/wasm/browser";

const wasm = await loadYggdrylBrowserWasm("./assets/yggdryl_wasm.wasm");

// Virtual file store supports all formats & all 6 write modes directly in memory:
wasm.vfsWriteTable("users.parquet", [
  { id: 1, name: "Ada", tier: "pro", points: 10 },
  { id: 2, name: "Grace", tier: "team", points: 25 },
], { mode: "overwrite" });

wasm.vfsWriteTable("users.parquet", [
  { id: 1, points: 95 }, // retains name="Ada" and tier="pro"!
  { id: 3, name: "Linus", tier: "enterprise", points: 50 },
], { mode: "merge_by", by: ["id"], order_by: ["points"], keep: "last" });

const result = wasm.vfsReadTable("users.parquet");
console.log(result.rows);
```
