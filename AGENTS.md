# Yggdryl Workspace & Crate Organization Rules

Follow these mandatory architectural and workspace organization rules across all tasks in this repository:

## 1. Per-Crate `src/` and `tests/` Folder Organization
- The Cargo workspace root (`rust/Cargo.toml`) is a **pure workspace manifest** (`members = ["core", "cli", ...]`) and MUST NOT contain top-level `rust/src/` or `rust/tests/` directories.
- Every Rust crate in the workspace MUST reside in its own dedicated subdirectory (`rust/<crate>/`) with:
  - `rust/<crate>/Cargo.toml` — crate manifest inheriting `[workspace.package]` metadata.
  - `rust/<crate>/src/` — all library/binary implementation modules for that crate (e.g. `rust/core/src/`, `rust/cli/src/`).
  - `rust/<crate>/tests/` — isolated domain integration test suites for that crate (`<domain>_tests.rs`, e.g. `rust/core/tests/`, `rust/cli/tests/`).
- Whenever a new domain module is added to a crate's `src/` folder (such as `aws`, `uri`, `expr`, `table`, `iceberg`, `memory`, `engine`, `agent`), add or update its corresponding isolated integration test file inside that same crate's `tests/` folder (`rust/<crate>/tests/<domain>_tests.rs`).

## 2. Shared Abstractions, Optimistic I/O & 64-bit Nanosecond Timestamps
- **Domain-Owned `Base*` Traits & Enums**: Every domain owns its `Base*` trait and unified enum cohesively (`BaseURI`/`URI`, `BaseURL`/`URL`, `BaseURN`/`URN`, `BaseExpression`/`Expression`, `BaseTable`/`Table`, `BaseIcebergCatalog`, `BaseEngine`/`Engine`, `BaseAgent`/`Agent`).
- **Centralized URI & AWS Reuse**: Route all paths, locators, `ls(recursive)`, `glob`, `parents`, and byte streams through `uri::{Scheme, BaseURI, URI, BaseURL, URL, BaseURN, URN}` and centralized TTL-cached `aws::{AwsConfig, AwsContext, AwsCredentialManager}`.
- **Optimistic Error-Driven I/O**: Prefer attempting reads/writes directly and handling `NotFound` errors to auto-create parent directories or tables rather than issuing preflight `exists()` / metadata calls, minimizing local syscalls and remote round-trips.
- **64-bit Nanosecond Timestamps**: Use signed 64-bit nanosecond UTC timestamps (`i64`, `TimeUnit::Nanosecond`, `monotonic_now_ns()`) consistently across tables, Iceberg v3 (`timestamptz_ns`), expressions, memory records, and TTL caches.
