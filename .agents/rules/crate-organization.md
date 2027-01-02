# Crate Source, Tests & Dedicated Node Workspace Organization Rule

1. Keep `rust/Cargo.toml` strictly as a workspace root (`members = ["core", "daemon", "wasm", ...]`) with **no** `rust/src/` or `rust/tests/` folders at the workspace root.
2. Organize every Rust crate in its own folder `rust/<crate>/` containing:
   - `rust/<crate>/Cargo.toml`
   - `rust/<crate>/src/` (all source modules for that crate)
   - `rust/<crate>/tests/` (all integration test files `<domain>_tests.rs` for that crate)
3. Isolate all Node.js packages inside the dedicated top-level `node/` workspace (`node/package.json` with `workspaces = ["wasm", "site", "cli"]`):
   - Core library (`yggdryl`): `rust/core/src/` and `rust/core/tests/`
   - Rust WebAssembly library (`yggdryl-wasm`): `rust/wasm/src/` and `rust/wasm/tests/`
   - Daemon service crate (`yggdryl-daemon`): `rust/daemon/src/` and `rust/daemon/tests/`
   - Node WebAssembly library (`@yggdryl/wasm`): `node/wasm/src/`, `node/wasm/wasm/`, and `node/wasm/tests/`
   - Node Interactive Web Workbench (`@yggdryl/site`): `node/site/src/` and `node/site/tests/`
   - Node CLI & TUI package (`yggdryl`): `node/cli/src/` and `node/cli/tests/`
   - Any future Rust crate (`yggdryl-<name>`): `rust/<name>/src/` and `rust/<name>/tests/`
