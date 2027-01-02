# `@yggdryl/wasm`

Optimized Rust WebAssembly library compiled directly from [`yggdryl`](../../rust/core) (`rust/core` + `rust/wasm`) for zero-spawn in-process Node.js interoperability:

- **Universal Arrow 60 & Parquet / CSV / TSV / JSON / JSONL / Avro / Iceberg v3 Table Engine** with all 6 `WriteMode`s (`append`, `overwrite`, `overwrite-range`, `append-by`, `merge-by`, `error-if-exists`) and `BySelector` (`by`, `order_by`, `keep`, `deduplicate`).
- **SQL & Vectorized `Expression` Engine** (`parseExpression`, `evaluateSql`).
- **3-Tier Hardware Topology, `TieredPlacementPlanner`, `MemoryLedger` & `ModelRegistry`** synced live with Node `os` host metrics, plus zero-load **GGUF / Safetensors binary header inspection**.
- **Centralized `URI` / `URL` / `URN` / `ARN` / `MediaType` & Compression (`gzip`, `deflate`, `lz4`, `.zip`)**, plus **RFC 9562 UUIDv7** & **64-bit nanosecond UTC timestamps**.
