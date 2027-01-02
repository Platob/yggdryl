# Universal 10-Format Data I/O, `yggdryl fs` / `table` Split & 6 Generic Write Modes

Yggdryl separates raw storage/byte-stream operations (**`yggdryl fs`**, backed by `BaseURI`) from structured Apache Arrow 60 columnar & worksheet operations (**`yggdryl table`**, backed by `BaseTable` & `Table` in `rust/core/src/table/`), while preserving **`yggdryl data`** as a 100% backwards-compatible umbrella CLI alias.

Together they span **10 universal tabular & lakehouse formats**, transparent chained compression, virtual `.zip#entry` archives, worksheet-addressed Excel `.xlsx` / `.xlsm` workbooks, **`< 65 KB` compacted Arrow metadata**, **automatic UTF-8 / Windows-1252 (CP-1252) sanitization**, and **6 generic `WriteMode`s** powered by **`BySelector`**.

---

## 1. All 10 Supported Table Formats & Transparent Compression

| # | Format (`TableFormat`) | Extensions / Schemes | Single-File WASM | Multi-Part Folder & Cloud | Highlights |
| :---: | :--- | :--- | :--- | :--- | :--- |
| 1 | **Apache Parquet** | `.parquet`, `.pq` | Yes | Yes | Columnar Zstd/Snappy row-groups, zone-map min/max pruning, `<65 KB` footer metadata budget |
| 2 | **Apache Arrow IPC** | `.arrow`, `.ipc`, `.feather` | Yes | Yes (incl. HTTP streams) | Zero-copy `mmap` RecordBatch & HTTP `application/vnd.apache.arrow.stream` streaming |
| 3 | **Apache Iceberg v3** | `iceberg://`, folder w/ `metadata/` | `mem://` & Local | Local, S3, S3 Tables & REST | `format-version: 3`, `timestamptz_ns`, `Variant`, roaring `DeletionVector` |
| 4 | **Auto-Spill DRAM** | `dram://`, `mem://` | Yes | Yes (3-tier spill) | Ultra-fast RAM tables spilling cleanly across DRAM -> local `mmap` -> remote `s3://` |
| 5 | **Apache Avro** | `.avro` | Yes | Yes | Row-oriented schema-embedded binary interchange |
| 6 | **Excel Workbook** | `.xlsx`, `.xlsm` (`#Sheet` / `?sheet=`) | Yes | Local, S3 & HTTP | Multi-sheet read/write/convert via `--sheet <name>`, `./book.xlsx#Revenue`, or `?sheet=Revenue` |
| 7 | **JSON Lines** | `.jsonl`, `.ndjson` | Yes | Yes | Streaming newline-delimited JSON records with UTF-8/CP-1252 sanitization |
| 8 | **JSON Array** | `.json` | Yes | Yes | Structured JSON array / object documents |
| 9 | **CSV** | `.csv` | Yes | Yes | RFC 4180 comma-separated values with type inference & CP-1252 recovery |
| 10 | **TSV** | `.tsv` | Yes | Yes | Tab-separated values with escaped string & CP-1252 handling |

> [!TIP]
> **Worksheet Fragment Addressing, Chained Codecs & Virtual `.zip#entry` Locators**: Address Excel sheets inline (`./finance.xlsx#Q1_Revenue` or `s3://lake/finance.xlsx?sheet=Q1_Revenue`), append `.gz`, `.zst`, or `.lz4` to any file format (`./events.jsonl.zst`), or query entries inside zip archives (`./bundle.zip#data/2027.parquet`) without manual extraction!

---

## 2. `yggdryl fs` vs `yggdryl table` CLI Architecture

| CLI Command Group | Primary Domain | Subcommands |
| :--- | :--- | :--- |
| **`yggdryl fs`** | Raw `BaseURI` filesystem, `< 65 KB` headers, text streams, XXH3 hashing & codecs | `ls`, `glob`, `cat` (`read`), `put` (`write`), `cp`, `mv`, `rm`, `stat` (`headers`), `hash` (`xxh3_64` & `xxh3_128`), `compress`, `decompress`, `zip list\|pack\|unpack` |
| **`yggdryl table`** | Structured 10-format Apache Arrow 60 `BaseTable` I/O & compaction | `read` (`head`), `write`, `convert`, `schema`, `stats`, `compact` (`--chunk-rows`) |
| **`yggdryl data`** | Backwards-compatible umbrella alias | Preserves all existing `yggdryl data read\|write\|convert\|schema\|stats\|ls\|glob\|compress\|decompress\|zip` pipelines |

```bash
# Filesystem, <65 KB Headers, CP-1252 sanitized cat & 128-bit XXH3 hashing
yggdryl fs ls s3://yggdryl-lake/events/ --recursive
yggdryl fs stat s3://yggdryl-lake/events/part-0001.parquet
yggdryl fs hash ./weights/model.safetensors --seed 0
yggdryl fs cat ./legacy-cp1252-notes.txt --max-bytes 65536
yggdryl fs cp ./staging/ s3://yggdryl-lake/staging/ --recursive

# 10-Format Table I/O including Excel .xlsx worksheets & multi-file compaction
yggdryl table read ./finance.xlsx --sheet Revenue --where "amount >= 1000" --limit 20
yggdryl table convert ./finance.xlsx#Revenue s3://yggdryl-lake/revenue.parquet --mode overwrite
yggdryl table compact ./lake/events --chunk-rows 262144
```

---

## 3. The 6 Generic `WriteMode`s & `BySelector`

Every format—including Parquet, Arrow IPC, Excel `.xlsx`, Avro, JSONL, CSV, and Iceberg v3—supports all 6 transactional write semantics uniformly across `yggdryl table write`, `yggdryl table convert`, `yggdryl sql` DML / `--out`, MCP `yggdryl_data_write`, and `@yggdryl/wasm`:

| `WriteMode` | CLI Flag | Required Selector | Behavior |
| :--- | :--- | :--- | :--- |
| **`Append`** | `--mode append` | None | Appends incoming batches (auto-creates target if missing; auto-evolves new columns) |
| **`Overwrite`** | `--mode overwrite` | None | Atomically replaces the entire target table (or target Excel worksheet) |
| **`OverwriteRange`** | `--mode overwrite-range` | `--where "<sql_predicate>"` (or `--by`) | Replaces only existing rows matching the predicate while preserving all non-matching rows |
| **`AppendBy`** | `--mode append-by` | `--by col1[,col2]` | **Insert-if-absent**: skips incoming rows whose composite key already exists in target; appends only new keys |
| **`MergeBy`** | `--mode merge-by` | `--by col1[,col2]` `[--order-by col]` `[--keep first\|last]` | **Upsert + Partial-Column Retention**: updates matching keys, preserves existing non-null columns omitted from incoming payload, deduplicates incoming collisions via `--order-by` & `--keep`, and inserts new keys |
| **`ErrorIfExists`** | `--mode error-if-exists` | None | Succeeds only if target does not exist or is empty; fails safely with `AlreadyExists` otherwise |

---

## 4. `< 65 KB` Compacted Arrow Metadata, UTF-8/CP-1252 Sanitization & Schema Evolution

- **`< 65 KB` Arrow Metadata Compaction**: Large third-party Parquet/Pandas/HF custom schema metadata blobs are automatically pruned and compacted below **`65,535` bytes (`< 65 KB`)**, guaranteeing fast single-round-trip header reads and strict compatibility with Amazon S3 Tables (`s3tables`) and Arrow IPC stream framing.
- **Automatic UTF-8 & Windows-1252 (CP-1252) Sanitization**: Legacy byte streams containing unescaped Windows-1252 bytes (`0x80..0x9F` such as smart quotes `“”`, em-dashes `—`, or `€`) are seamlessly transcoded into valid UTF-8 `StringView` / `Utf8` arrays without failing ingestion.
- **3-Pass Column Resolution**: Projection (`--select`) and key selectors (`--by`) resolve columns via `exact match` -> `case-insensitive match` -> `snake_case normalized match`.
- **Optimistic Missing-Source Reads**: Reading a non-existent table URI returns `0` rows gracefully rather than crashing pipelines.
- **Partial-Column `MergeBy` & Schema Evolution**: If an existing table has `(id, region, tier, v)` and an incoming `merge-by` batch supplies only `[{"id": 1, "v": 99, "note": "upgraded"}]`, Yggdryl retains `region` and `tier` for `id=1`, updates `v=99`, and evolves the table schema to include nullable `note`!

<!-- YGGDRYL_LIVE_DATA_IO_TRACE -->

---

## 5. CLI & Universal JavaScript WebAssembly Examples

```bash
# 1. Create Parquet table
yggdryl table write ./metrics.parquet --mode overwrite \
  --input '[{"tenant":"acme","id":1,"region":"eu","score":80},{"tenant":"acme","id":2,"region":"us","score":75}]'

# 2. Composite-key MergeBy upsert (--by tenant,id) with partial columns & new column evolution
yggdryl table write ./metrics.parquet --mode merge-by --by tenant,id --order-by score --keep last \
  --input '[{"tenant":"acme","id":1,"score":98,"verified":true},{"tenant":"globex","id":1,"region":"apac","score":91}]'

# 3. Export directly into an Excel .xlsx worksheet or Zstd-compressed JSONL
yggdryl table convert ./metrics.parquet ./metrics.xlsx --target-sheet Metrics2027 --mode overwrite
yggdryl table convert ./metrics.parquet ./metrics.jsonl.zst --mode overwrite
```

### Zero-Copy Binary Table I/O in Browser & Node.js (`@yggdryl/wasm/universal`)

```typescript
import { loadYggdrylUniversalWasm } from "@yggdryl/wasm/universal";

const wasm = await loadYggdrylUniversalWasm("./assets/yggdryl_wasm.wasm.gz");

// Virtual file store supports multi-format writes & all 6 WriteModes in WebAssembly memory:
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
