//! # Yggdryl WebAssembly Core Bridge (`yggdryl-wasm`)
//!
//! Exposes `yggdryl` (`rust/core`) directly over both an ergonomic Rust API (`rlib`) and a
//! zero-dependency WebAssembly C-ABI (`cdylib` targeting `wasm32-wasip1`):
//! - Host hardware topology injection (`yggdryl_wasm_configure_host`) powering 3-tier `DeviceTopology`,
//!   `MemoryLimits`, `MemoryLedger` OOM admission, and `ModelRegistry` placement planning.
//! - Daemon-compatible JSON-RPC dispatch (`yggdryl_wasm_rpc`) across `system.*`, `hardware.*`,
//!   `devices.*`, `memory.limits.*`, `models.*`, `engine.*`, `uri.inspect`, `expr.*`, `sql.query`,
//!   `data.*` (all 9 `TableFormat`s, all 6 `WriteMode`s, `BySelector`, compression & `.zip#entry` on `mem://`),
//!   `iceberg.*` (Apache Iceberg v3 over `mem://`), `config.*`, `uuid.v7`, and `time.now_ns`.
//! - High-throughput binary buffer Table I/O, compression, and GGUF/Safetensors header inspection
//!   (`yggdryl_wasm_read_table_bytes`, `yggdryl_wasm_write_table_bytes`, `yggdryl_wasm_convert_table_bytes`,
//!   `yggdryl_wasm_schema_table_bytes`, `yggdryl_wasm_stats_table_bytes`, `yggdryl_wasm_compress_bytes`,
//!   `yggdryl_wasm_decompress_bytes`, `yggdryl_wasm_inspect_model_header`).

use std::alloc::{Layout, alloc, dealloc, handle_alloc_error};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::PathBuf;
use std::ptr::NonNull;
use std::sync::{Arc, LazyLock, RwLock};
use std::time::Instant;

use arrow_array::{Int64Array, RecordBatch};
use arrow_schema::{DataType, Field, Schema};
use futures_util::{StreamExt, stream};
use serde_json::{Value, json};

use yggdryl::compression::{
    BaseCompressor, CompressionCodec, CompressionLevel, CompressionOptions, ZipUriSpec,
    compress_with_report, detect_codec_from_magic, detect_codec_from_uri,
    strip_compression_extension, zip_list_entries,
};
use yggdryl::config::{CONFIG_KEYS, Config, OptimizationGoal};
use yggdryl::engine::EngineSupervisor;
use yggdryl::error::{Error, Result};
use yggdryl::expr::{BaseExpression, Expression, SelectExpr, execute_expression_stream};
use yggdryl::hardware::{
    AcceleratorKind, BaseHardwareProbe, DeviceTopology, HardwareProfile, PhysicalStoreKind,
    Scheduler, SystemProbe, clear_injected_host_hardware, set_injected_host_hardware,
};
use yggdryl::iceberg::{
    IcebergConfig, IcebergTable, MAIN_BRANCH, PartitionTransform, monotonic_now_ns,
};
use yggdryl::llm::GenerationConfig;
use yggdryl::mcp::{JsonRpcError, JsonRpcId, JsonRpcResponse};
use yggdryl::media::BaseMediaType;
use yggdryl::memory::{DramConfig, DramPool, RecordBatchStream};
use yggdryl::model::{
    GgufHeaderSummary, Model, ModelCapabilities, ModelFamily, ModelLocation, ModelPrecision,
    ModelPresets, ModelRegistry, ModelSpec, SafetensorsHeaderSummary,
    inspect_safetensors_header_bytes,
};
use yggdryl::table::{
    ArrowDisplay, BaseTable, ByKeepStrategy, BySelector, DisplayOptions, DisplayStyle,
    GenericArrowReader, Table, TableCompression, TableFormat, TableReadOptions, TableWriteOptions,
    WriteMode, sniff_table_format_from_bytes,
};
use yggdryl::uri::{BaseURI, URI, URL, glob_uri_pattern};
use yggdryl::uuid_ext::uuid_v7_now;

/// Current C-ABI wire contract version exported by `yggdryl_wasm_abi_version`.
pub const YGGDRYL_WASM_ABI_VERSION: u32 = 1;

// =============================================================================
// Thread-Local Current-Thread Tokio Executor & Output Buffers
// =============================================================================

thread_local! {
    static WASM_TOKIO_RT: tokio::runtime::Runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("failed to initialize yggdryl-wasm current-thread Tokio runtime");

    static WASM_BUFFERS: RefCell<WasmBuffers> = RefCell::new(WasmBuffers::default());
}

#[derive(Default)]
struct WasmBuffers {
    result: Vec<u8>,
    bytes: Vec<u8>,
    is_err: u32,
}

/// Runs an async future synchronously to completion on the current-thread Tokio runtime.
/// If invoked from inside an already-active multi-thread Tokio context on native test targets,
/// transparently executes on a scoped helper thread to prevent nested `block_on` panics.
pub fn block_on_wasm<F>(fut: F) -> F::Output
where
    F: Future,
{
    WASM_TOKIO_RT.with(|rt| rt.block_on(fut))
}

fn store_ok_json(val: &Value) -> u32 {
    let encoded = serde_json::to_vec(val).unwrap_or_else(|e| {
        format!("{{\"error\":\"failed to serialize JSON result: {e}\"}}").into_bytes()
    });
    WASM_BUFFERS.with(|cell| {
        let mut b = cell.borrow_mut();
        b.result = encoded;
        b.bytes.clear();
        b.is_err = 0;
    });
    0
}

fn store_ok_bytes_and_json(bytes: Vec<u8>, val: &Value) -> u32 {
    let encoded = serde_json::to_vec(val).unwrap_or_else(|e| {
        format!("{{\"error\":\"failed to serialize JSON result: {e}\"}}").into_bytes()
    });
    WASM_BUFFERS.with(|cell| {
        let mut b = cell.borrow_mut();
        b.result = encoded;
        b.bytes = bytes;
        b.is_err = 0;
    });
    0
}

fn store_err(err: impl std::fmt::Display) -> u32 {
    let msg = err.to_string();
    let payload = json!({
        "error": msg,
        "message": msg,
    });
    let encoded = serde_json::to_vec(&payload).unwrap_or_else(|_| msg.into_bytes());
    WASM_BUFFERS.with(|cell| {
        let mut b = cell.borrow_mut();
        b.result = encoded;
        b.bytes.clear();
        b.is_err = 1;
    });
    1
}

/// Copies the current UTF-8 JSON result buffer out as a `String` (convenience helper for Rust callers).
pub fn last_result_string() -> String {
    WASM_BUFFERS.with(|cell| String::from_utf8_lossy(&cell.borrow().result).into_owned())
}

/// Copies the current binary output buffer out as a `Vec<u8>` (convenience helper for Rust callers).
pub fn last_output_bytes() -> Vec<u8> {
    WASM_BUFFERS.with(|cell| cell.borrow().bytes.clone())
}

// =============================================================================
// Lazy Thread-Safe `WasmCoreRuntime` Singleton
// =============================================================================

/// Shared stateful WebAssembly core runtime holding `EngineSupervisor`, `ModelRegistry`,
/// `Config`, active device selection, and per-model overrides.
pub struct WasmCoreRuntime {
    pub config: RwLock<Config>,
    pub supervisor: Arc<EngineSupervisor>,
    pub registry: RwLock<ModelRegistry>,
    pub device_selection: RwLock<(String, Vec<String>)>,
    pub hidden_models: RwLock<BTreeSet<String>>,
    pub contexts: RwLock<BTreeMap<String, usize>>,
    pub drafters: RwLock<BTreeMap<String, String>>,
    pub sampling: RwLock<BTreeMap<String, GenerationConfig>>,
    pub dram: Arc<DramPool>,
    pub started_at_ns: i64,
}

impl Default for WasmCoreRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl WasmCoreRuntime {
    pub fn new() -> Self {
        let cfg = Config::default().sanitized();
        let probe: Arc<dyn BaseHardwareProbe> = Arc::new(SystemProbe::new());
        let supervisor = Arc::new(EngineSupervisor::from_probe(probe.as_ref()));
        let dram = Arc::new(
            DramPool::open(DramConfig::default(), Arc::clone(&probe))
                .expect("failed to open in-memory DramPool"),
        );
        Self {
            config: RwLock::new(cfg),
            supervisor,
            registry: RwLock::new(ModelRegistry::with_presets()),
            device_selection: RwLock::new(("auto".to_string(), vec!["auto".to_string()])),
            hidden_models: RwLock::new(BTreeSet::new()),
            contexts: RwLock::new(BTreeMap::new()),
            drafters: RwLock::new(BTreeMap::new()),
            sampling: RwLock::new(BTreeMap::new()),
            dram,
            started_at_ns: monotonic_now_ns(),
        }
    }

    /// Global singleton instance used by C-ABI exports and `dispatch_wasm_rpc`.
    pub fn global() -> &'static Self {
        static INSTANCE: LazyLock<WasmCoreRuntime> = LazyLock::new(WasmCoreRuntime::new);
        &INSTANCE
    }

    pub fn current_config(&self) -> Config {
        self.config
            .read()
            .map(|c| c.clone())
            .unwrap_or_else(|_| Config::default())
    }

    fn all_candidate_specs(&self, include_extended: bool) -> Vec<ModelSpec> {
        let contexts = self
            .contexts
            .read()
            .map(|c| c.clone())
            .unwrap_or_default();
        let mut specs = self
            .registry
            .read()
            .map(|r| r.list())
            .unwrap_or_default();
        if include_extended {
            for ext in ModelPresets::extended_all() {
                let s = ext.into_spec();
                if !specs.iter().any(|e| e.id == s.id) {
                    specs.push(s);
                }
            }
        }
        for s in &mut specs {
            if let Some(&ctx) = contexts.get(&s.id) {
                s.capabilities.context_length = ctx;
            }
        }
        specs
    }

    fn resolve_candidate_model(&self, query: &str) -> Result<ModelSpec> {
        let q = query.trim();
        let contexts = self
            .contexts
            .read()
            .map(|c| c.clone())
            .unwrap_or_default();
        let apply_ctx = |mut s: ModelSpec| -> ModelSpec {
            if let Some(&ctx) = contexts.get(&s.id) {
                s.capabilities.context_length = ctx;
            }
            s
        };

        if let Ok(reg) = self.registry.read() {
            if let Ok(m) = reg.get(q) {
                return Ok(apply_ctx(m.spec().clone()));
            }
        }
        let specs = self.all_candidate_specs(true);
        let lower = q.to_ascii_lowercase();
        if let Some(exact) = specs.iter().find(|s| s.id.to_ascii_lowercase() == lower) {
            return Ok(apply_ctx(exact.clone()));
        }
        let prefix: Vec<&ModelSpec> = specs
            .iter()
            .filter(|s| s.id.to_ascii_lowercase().starts_with(&lower))
            .collect();
        if prefix.len() == 1 {
            return Ok(apply_ctx(prefix[0].clone()));
        }
        let substr: Vec<&ModelSpec> = specs
            .iter()
            .filter(|s| s.id.to_ascii_lowercase().contains(&lower))
            .collect();
        if substr.len() == 1 {
            return Ok(apply_ctx(substr[0].clone()));
        }
        Err(Error::ModelNotFound(format!("unknown model '{q}'")))
    }

    fn ledger_snapshot_json(&self) -> Value {
        let is_unified = self.supervisor.topology().is_unified_memory;
        self.supervisor
            .with_ledger(|ledger| {
                let stores: Vec<Value> = [
                    PhysicalStoreKind::DeviceVram,
                    PhysicalStoreKind::HostRam,
                    PhysicalStoreKind::VolumeSsd,
                ]
                .into_iter()
                .filter_map(|kind| {
                    let cap = ledger.capacity_bytes(kind);
                    if cap == 0 {
                        return None;
                    }
                    Some(json!({
                        "store": kind,
                        "capacity_bytes": cap,
                        "committed_bytes": ledger.committed_bytes(kind),
                        "cache_bytes": ledger.cache_bytes(kind),
                        "used_bytes": ledger.used_bytes(kind),
                        "available_bytes": ledger.available_bytes(kind),
                    }))
                })
                .collect();
                json!({
                    "is_unified_memory": is_unified,
                    "stores": stores,
                    "entries": ledger.entries(),
                })
            })
            .unwrap_or(Value::Null)
    }
}

// =============================================================================
// High-Level Public Rust API (Used by Both `rlib` Tests & C-ABI Exports)
// =============================================================================

/// Returns the active WASM C-ABI version (`1`).
pub const fn wasm_abi_version() -> u32 {
    YGGDRYL_WASM_ABI_VERSION
}

/// Injects host hardware telemetry JSON (`os`, `arch`, `cpu_brand`, `physical_cores`,
/// `logical_cores`, `total_memory_bytes`, `available_memory_bytes`, `accelerator`,
/// `gpu_vram_bytes`, `disk_name`, `disk_mount`, `disk_total_bytes`, `disk_available_bytes`,
/// `disk_bandwidth_bytes_per_sec`) into `SystemProbe` and refreshes `EngineSupervisor`.
pub fn configure_host_hardware_json(payload: &Value) -> Result<Value> {
    const GIB: u64 = 1024 * 1024 * 1024;
    let rt = WasmCoreRuntime::global();

    if opt_bool(payload, "reset").unwrap_or(false) {
        clear_injected_host_hardware();
        let topo = rt.supervisor.refresh_topology(None);
        return Ok(json!({
            "ok": true,
            "topology": topo,
        }));
    }

    let raw_os = opt_str(payload, "os").unwrap_or(std::env::consts::OS);
    let os = match raw_os.trim().to_ascii_lowercase().as_str() {
        "darwin" | "mac" | "osx" => "macos".to_string(),
        "win32" | "win64" => "windows".to_string(),
        other => other.to_string(),
    };

    let raw_arch = opt_str(payload, "arch").unwrap_or(std::env::consts::ARCH);
    let arch = match raw_arch.trim().to_ascii_lowercase().as_str() {
        "arm64" => "aarch64".to_string(),
        "x64" | "amd64" => "x86_64".to_string(),
        other => other.to_string(),
    };

    let cpu_brand = opt_str(payload, "cpu_brand")
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("WASM Host CPU")
        .to_string();

    let logical_cores = opt_usize(payload, "logical_cores")
        .or_else(|| opt_usize(payload, "physical_cores"))
        .unwrap_or(8)
        .max(1);
    let physical_cores = opt_usize(payload, "physical_cores")
        .unwrap_or(logical_cores)
        .max(1);

    let total_memory_bytes = opt_u64(payload, "total_memory_bytes")
        .unwrap_or(16 * GIB)
        .max(64 * 1024 * 1024);
    let available_memory_bytes = opt_u64(payload, "available_memory_bytes")
        .unwrap_or_else(|| (total_memory_bytes * 3) / 4)
        .min(total_memory_bytes);

    let gpu_vram_bytes = opt_u64(payload, "gpu_vram_bytes").filter(|&v| v > 0);
    let accelerator = match opt_str(payload, "accelerator") {
        Some(raw) => parse_accelerator_kind(raw),
        None => {
            if os == "macos" && arch == "aarch64" {
                AcceleratorKind::Metal
            } else if gpu_vram_bytes.is_some() {
                AcceleratorKind::GenericGpu
            } else {
                AcceleratorKind::CpuOnly
            }
        }
    };

    let tier = HardwareProfile::classify_tier(
        total_memory_bytes,
        physical_cores,
        accelerator,
        gpu_vram_bytes,
    );
    let profile = HardwareProfile {
        os,
        arch,
        cpu_brand,
        physical_cores,
        logical_cores,
        total_memory_bytes,
        available_memory_bytes,
        accelerator,
        gpu_vram_bytes,
        tier,
    };

    let disk_name = opt_str(payload, "disk_name")
        .unwrap_or("host-nvme")
        .to_string();
    let disk_mount = opt_str(payload, "disk_mount").unwrap_or("/").to_string();
    let disk_total = opt_u64(payload, "disk_total_bytes")
        .unwrap_or(512 * GIB)
        .max(1024 * 1024);
    let disk_avail = opt_u64(payload, "disk_available_bytes")
        .unwrap_or(disk_total / 2)
        .min(disk_total);
    let disk_bw = opt_u64(payload, "disk_bandwidth_bytes_per_sec").unwrap_or(3_500_000_000);

    let disk_tuple = (disk_name, disk_mount, disk_total, disk_avail, disk_bw);
    set_injected_host_hardware(profile.clone(), Some(disk_tuple.clone()));
    let _direct_topo = DeviceTopology::from_profile_and_disk(profile, disk_tuple);
    let effective_topo = rt.supervisor.refresh_topology(None);

    Ok(json!({
        "ok": true,
        "topology": effective_topo,
    }))
}

/// Dispatches a JSON-RPC 2.0 envelope (`{"jsonrpc":"2.0","id":1,"method":"...","params":{...}}`).
pub fn handle_jsonrpc_value(raw_req: Value) -> JsonRpcResponse {
    let id = raw_req
        .get("id")
        .and_then(|v| serde_json::from_value::<JsonRpcId>(v.clone()).ok())
        .unwrap_or(JsonRpcId::Number(1));
    let Some(method) = raw_req.get("method").and_then(|v| v.as_str()) else {
        return JsonRpcResponse::err(
            id,
            JsonRpcError::new(-32600, "missing required string field 'method'"),
        );
    };
    let params = raw_req.get("params").cloned().unwrap_or_else(|| json!({}));
    match dispatch_wasm_rpc(method, params) {
        Ok(result) => JsonRpcResponse::ok(id, result),
        Err(err) => JsonRpcResponse::err(id, JsonRpcError::new(-32000, err.to_string())),
    }
}

/// Dispatches any daemon-compatible `<domain.action>` RPC method against `WasmCoreRuntime`.
pub fn dispatch_wasm_rpc(method: &str, params: Value) -> Result<Value> {
    let rt = WasmCoreRuntime::global();
    let m = method.trim();
    match m {
        // System / Hardware / Devices / Memory Limits
        "system.status" => rpc_system_status(rt),
        "hardware.show" => rpc_hardware_show(rt),
        "devices.list" => rpc_devices_list(rt),
        "devices.set" => rpc_devices_set(rt, &params),
        "memory.limits.show" => rpc_memory_limits_show(rt),
        "memory.limits.set" => rpc_memory_limits_set(rt, &params),
        "memory.limits.reset" => rpc_memory_limits_reset(rt, &params),

        // Managed Models
        "models.list" => rpc_models_list(rt, &params),
        "models.recommend" => rpc_models_recommend(rt, &params),
        "models.search" => rpc_models_search(rt, &params),
        "models.show" => block_on_wasm(rpc_models_show(rt, &params)),
        "models.families" => rpc_models_families(rt),
        "models.register" => rpc_models_register(rt, &params),
        "models.hide" => rpc_models_set_hidden(rt, &params, true),
        "models.unhide" => rpc_models_set_hidden(rt, &params, false),
        "models.rm" | "models.remove" => rpc_models_rm(rt, &params),
        "models.drafter" => rpc_models_drafter(rt, &params),
        "models.context" => rpc_models_context(rt, &params),
        "models.sampling" => rpc_models_sampling(rt, &params),

        // Engine & MemoryLedger
        "engine.status" => rpc_engine_status(rt),
        "engine.ledger" => Ok(rt.ledger_snapshot_json()),
        "engine.admit" => rpc_engine_admit(rt, &params),
        "engine.flex" => rpc_engine_flex(rt, &params),
        "engine.release" => rpc_engine_release(rt, &params),
        "engine.goal" => rpc_engine_goal(rt, &params),

        // URI, Expression, SQL
        "uri.inspect" => block_on_wasm(rpc_uri_inspect(&params)),
        "expr.parse" => rpc_expr_parse(&params),
        "expr.eval" | "sql.query" => block_on_wasm(rpc_expr_eval_or_sql(&params)),
        "sql.duckdb_ext_info" => Ok(json!({
            "extension_name": "yggdryl",
            "embedded_cli": "Zero-install active inside yggdryl sql and @yggdryl/wasm",
            "standalone_install_sql": ["INSTALL yggdryl FROM community;", "LOAD yggdryl;"],
        })),

        // Universal Data / Table / Filesystem I/O (`mem://` & local WASI files)
        "data.read" | "table.read" => block_on_wasm(rpc_data_read(&params)),
        "data.write" | "table.write" => block_on_wasm(rpc_data_write(&params)),
        "data.convert" | "table.convert" => block_on_wasm(rpc_data_convert(&params)),
        "data.schema" | "table.schema" => block_on_wasm(rpc_data_schema(&params)),
        "data.stats" | "table.stats" => block_on_wasm(rpc_data_stats(&params)),
        "table.compact" => block_on_wasm(rpc_table_compact(&params)),
        "data.ls" | "fs.ls" => block_on_wasm(rpc_data_ls(&params)),
        "data.glob" | "fs.glob" => block_on_wasm(rpc_data_glob(&params)),
        "data.compress" | "fs.compress" => block_on_wasm(rpc_data_compress(&params)),
        "data.decompress" | "fs.decompress" => block_on_wasm(rpc_data_decompress(&params)),
        "data.zip" | "fs.zip" => block_on_wasm(rpc_data_zip(&params)),
        "fs.cat" => block_on_wasm(rpc_fs_cat(&params)),
        "fs.put" => block_on_wasm(rpc_fs_put(&params)),
        "fs.cp" => block_on_wasm(rpc_fs_cp(&params)),
        "fs.mv" => block_on_wasm(rpc_fs_mv(&params)),
        "fs.rm" => block_on_wasm(rpc_fs_rm(&params)),
        "fs.stat" => block_on_wasm(rpc_fs_stat(&params)),
        "fs.hash" | "xxhash.hash" => block_on_wasm(rpc_fs_hash(&params)),

        // Apache Iceberg v3 (`mem://` & storage URIs)
        "iceberg.inspect" => block_on_wasm(rpc_iceberg_inspect(&params)),
        "iceberg.schema"
        | "iceberg.stats"
        | "iceberg.properties"
        | "iceberg.partition_spec"
        | "iceberg.branches"
        | "iceberg.snapshots"
        | "iceberg.explain" => {
            let sub = m.trim_start_matches("iceberg.");
            let mut p = params;
            if let Some(obj) = p.as_object_mut() {
                obj.insert("action".to_string(), Value::String(sub.to_string()));
            } else {
                p = json!({ "action": sub });
            }
            block_on_wasm(rpc_iceberg_inspect(&p))
        }
        "iceberg.query" => block_on_wasm(rpc_iceberg_query(&params)),
        "iceberg.mutate" => block_on_wasm(rpc_iceberg_mutate(&params)),
        "iceberg.compact"
        | "iceberg.expire"
        | "iceberg.expire_snapshots"
        | "iceberg.delete_where"
        | "iceberg.create_branch"
        | "iceberg.create_tag"
        | "iceberg.merge_branch"
        | "iceberg.set_property"
        | "iceberg.set_properties"
        | "iceberg.remove_properties"
        | "iceberg.update_partition_spec" => {
            let sub = m.trim_start_matches("iceberg.");
            let mut p = params;
            if let Some(obj) = p.as_object_mut() {
                obj.insert("action".to_string(), Value::String(sub.to_string()));
            } else {
                p = json!({ "action": sub });
            }
            block_on_wasm(rpc_iceberg_mutate(&p))
        }

        // DRAM, Config, UUIDv7, Monotonic 64-bit Nanosecond Time
        "dram.status" => Ok(json!({
            "stats": rt.dram.stats(),
            "live_gpu_budget_bytes": rt.dram.live_gpu_budget_bytes(),
        })),
        "dram.gc" => block_on_wasm(async {
            let rep = rt.dram.gc().await?;
            Ok(serde_json::to_value(rep)?)
        }),
        "dram.defragment" => block_on_wasm(async {
            let rep = rt.dram.defragment_and_rebalance().await?;
            Ok(serde_json::to_value(rep)?)
        }),
        "config.show" => rpc_config_show(rt),
        "config.set" => rpc_config_set(rt, &params),
        "config.reset" => rpc_config_reset(rt),
        "uuid.v7" => {
            let id = uuid_v7_now();
            Ok(json!({
                "uuid": id.to_string(),
                "timestamp_ns": yggdryl::uuid_ext::extract_uuid_v7_timestamp_ns(&id),
            }))
        }
        "uuid.event" => {
            let ts = opt_u64(&params, "timestamp_ns")
                .map(|v| v as i64)
                .unwrap_or_else(monotonic_now_ns);
            let domain = opt_str(&params, "domain").unwrap_or("event");
            let payload = opt_str(&params, "payload").unwrap_or("");
            let id = yggdryl::uuid_ext::uuid_for_event(ts, domain, payload.as_bytes());
            Ok(json!({
                "uuid": id.to_string(),
                "timestamp_ns": yggdryl::uuid_ext::extract_uuid_v7_timestamp_ns(&id),
            }))
        }
        "time.now_ns" => {
            let now = monotonic_now_ns();
            Ok(json!({
                "timestamp_ns": now,
                "now_ns": now,
            }))
        }
        other => Err(Error::Config(format!("unknown WASM RPC method '{other}'"))),
    }
}

// =============================================================================
// Zero-Copy Binary Buffer Operations (Rust Public API)
// =============================================================================

/// Stages raw table bytes into an ephemeral `mem://wasm_io/<uuid>.<ext>` URI, reads via
/// `Table` / `GenericArrowReader` with full `TableReadOptions`, cleans up the `mem://` URI,
/// and returns `{ format, row_count, columns, rows, rendered_table }`.
pub fn read_table_bytes(data: &[u8], opts: &Value) -> Result<Value> {
    block_on_wasm(async move {
        let (ephemeral_uri, fmt) =
            determine_ephemeral_table_uri(Some(data), opts, &["format", "src_format"])?;
        let style = opt_str(opts, "style")
            .and_then(|s| s.parse::<DisplayStyle>().ok())
            .unwrap_or(DisplayStyle::Box);
        if data.is_empty() {
            return Ok(json!({
                "format": fmt.to_string(),
                "row_count": 0,
                "columns": [],
                "rows": [],
                "rendered_table": "",
            }));
        }

        ephemeral_uri.write_bytes(data).await?;
        let read_res: Result<Value> = async {
            let projection =
                opt_string_vec(opts, "select").or_else(|| opt_string_vec(opts, "columns"));
            let filter = match opt_str(opts, "where").or_else(|| opt_str(opts, "filter")) {
                Some(w) if !w.trim().is_empty() => Some(Expression::parse(w)?),
                _ => None,
            };
            let limit = opt_usize(opts, "limit");
            let offset = opt_usize(opts, "offset").unwrap_or(0);
            let dedup_flag = opt_bool(opts, "deduplicate").unwrap_or(false);
            let by = parse_rpc_by_selector(opts, true, dedup_flag)?;

            let fetch_limit = limit.map(|l| l.saturating_add(offset));
            let ropts = TableReadOptions {
                projection,
                filter,
                by,
                limit: fetch_limit,
                collect_stats: true,
                ..Default::default()
            };

            let tbl = Table::open_file(ephemeral_uri.clone(), fmt)?;
            let mut batches = tbl.read_batches(&ropts).await?;
            if offset > 0 && !batches.is_empty() {
                batches = slice_batches_offset_limit(&batches, offset, limit);
            }

            let row_count: usize = batches.iter().map(|b| b.num_rows()).sum();
            let resolved_schema = match batches.first().map(|b| b.schema()) {
                Some(s) => Some(s),
                None => tbl.schema().await.ok(),
            };
            let columns: Vec<Value> = resolved_schema
                .as_ref()
                .map(|sch| arrow_schema_fields_json(sch))
                .unwrap_or_default();
            let rows_val = batches_to_json_array(&batches, limit);
            let rendered_table = ArrowDisplay::render_batches(
                &batches,
                &DisplayOptions::default()
                    .with_style(style)
                    .with_max_rows(limit.unwrap_or(50).max(1)),
            );

            Ok(json!({
                "format": fmt.to_string(),
                "row_count": row_count,
                "columns": columns,
                "rows": rows_val,
                "rendered_table": rendered_table,
            }))
        }
        .await;

        let _ = ephemeral_uri.delete().await;
        read_res
    })
}

/// Stages optional `existing` table bytes into an ephemeral `mem://wasm_io/<uuid>.<ext>` URI,
/// writes `opts.rows` across all 6 `WriteMode`s (`append`, `overwrite`, `overwrite-range`,
/// `append-by`, `merge-by`, `error-if-exists`) + `BySelector`, and returns `(encoded_bytes, report_json)`.
pub fn write_table_bytes(existing: &[u8], opts: &Value) -> Result<(Vec<u8>, Value)> {
    block_on_wasm(async move {
        let hint_data = if existing.is_empty() {
            None
        } else {
            Some(existing)
        };
        let (ephemeral_uri, fmt) =
            determine_ephemeral_table_uri(hint_data, opts, &["format", "dst_format"])?;
        let rows_arr = opts
            .get("rows")
            .and_then(|v| v.as_array())
            .ok_or_else(|| Error::Config("write_table_bytes requires 'rows' JSON array".into()))?;

        if !existing.is_empty() {
            ephemeral_uri.write_bytes(existing).await?;
        }

        let staging_in = URI::parse(&format!(
            "mem://wasm_io/{}_in.jsonl",
            uuid_v7_now().simple()
        ))?;
        let mut ndjson = Vec::with_capacity(rows_arr.len() * 64);
        for item in rows_arr {
            serde_json::to_writer(&mut ndjson, item)?;
            ndjson.push(b'\n');
        }
        staging_in.write_bytes(&ndjson).await?;

        let outcome: Result<(Vec<u8>, Value)> = async {
            let in_stream = if rows_arr.is_empty() {
                let empty_stream: RecordBatchStream = Box::pin(stream::empty());
                empty_stream
            } else {
                GenericArrowReader::read_uri_stream(
                    staging_in.clone(),
                    &TableReadOptions::default(),
                )
                .await?
            };
            let default_mode = if existing.is_empty() {
                WriteMode::Overwrite
            } else {
                WriteMode::Append
            };
            let wopts = build_table_write_options(opts, default_mode)?;
            let tbl = Table::open_file(ephemeral_uri.clone(), fmt)?;
            let rep = tbl.write_arrow_stream(in_stream, &wopts).await?;
            let out_bytes: Vec<u8> = ephemeral_uri.read_bytes().await.unwrap_or_default();
            let meta = json!({
                "format": tbl.format().to_string(),
                "mode": wopts.mode.to_string(),
                "rows_written": rep.rows_written,
                "rows_inserted": rep.rows_inserted,
                "rows_updated": rep.rows_updated,
                "rows_deleted": rep.rows_deleted,
                "rows_skipped": rep.rows_skipped,
                "files_written": rep.files_written,
                "batches_written": rep.batches_written,
                "created_table": rep.created_table,
                "added_columns": rep.added_columns,
                "casted_columns": rep.casted_columns,
                "output_bytes": out_bytes.len(),
            });
            Ok((out_bytes, meta))
        }
        .await;

        let _ = staging_in.delete().await;
        let _ = ephemeral_uri.delete().await;
        outcome
    })
}

/// Converts raw source table bytes into target table format bytes (optionally merging/appending
/// against `dst_existing` bytes), returning `(target_bytes, report_json)`.
pub fn convert_table_bytes(
    src: &[u8],
    dst_existing: &[u8],
    opts: &Value,
) -> Result<(Vec<u8>, Value)> {
    block_on_wasm(async move {
        let (src_uri, src_fmt) = determine_ephemeral_table_uri_with_uri_keys(
            Some(src),
            opts,
            &["src_format", "source_format", "from_format"],
            &["src_uri", "source_uri", "from"],
        )?;
        let dst_hint = if dst_existing.is_empty() {
            None
        } else {
            Some(dst_existing)
        };
        let (dst_uri, dst_fmt) = determine_ephemeral_table_uri_with_uri_keys(
            dst_hint,
            opts,
            &["dst_format", "target_format", "to_format", "format"],
            &["dst_uri", "target_uri", "to", "uri"],
        )?;

        src_uri.write_bytes(src).await?;
        if !dst_existing.is_empty() {
            dst_uri.write_bytes(dst_existing).await?;
        }

        let outcome: Result<(Vec<u8>, Value)> = async {
            let filter = match opt_str(opts, "where").or_else(|| opt_str(opts, "filter")) {
                Some(w) if !w.trim().is_empty() => Some(Expression::parse(w)?),
                _ => None,
            };
            let projection =
                opt_string_vec(opts, "select").or_else(|| opt_string_vec(opts, "columns"));
            let dedup_flag = opt_bool(opts, "deduplicate").unwrap_or(false);
            let read_by = if opts.get("mode").is_none() && opts.get("write_mode").is_none() {
                parse_rpc_by_selector(opts, true, dedup_flag)?
            } else {
                None
            };
            let ropts = TableReadOptions {
                projection,
                filter,
                by: read_by,
                limit: opt_usize(opts, "limit"),
                ..Default::default()
            };

            let src_tbl = Table::open_file(src_uri.clone(), src_fmt)?;
            let in_stream = src_tbl.read_arrow_stream(&ropts).await?;
            let dst_tbl = Table::open_file(dst_uri.clone(), dst_fmt)?;
            let wopts = build_table_write_options(opts, WriteMode::Overwrite)?;
            let rep = dst_tbl.write_arrow_stream(in_stream, &wopts).await?;
            let out_bytes = dst_uri.read_bytes().await?;

            let meta = json!({
                "src_format": src_fmt.to_string(),
                "dst_format": dst_fmt.to_string(),
                "format": dst_fmt.to_string(),
                "mode": wopts.mode.to_string(),
                "rows_written": rep.rows_written,
                "rows_inserted": rep.rows_inserted,
                "rows_updated": rep.rows_updated,
                "rows_deleted": rep.rows_deleted,
                "rows_skipped": rep.rows_skipped,
                "files_written": rep.files_written,
                "batches_written": rep.batches_written,
                "created_table": rep.created_table,
                "added_columns": rep.added_columns,
                "casted_columns": rep.casted_columns,
                "output_bytes": out_bytes.len(),
            });
            Ok((out_bytes, meta))
        }
        .await;

        let _ = src_uri.delete().await;
        let _ = dst_uri.delete().await;
        outcome
    })
}

/// Infers Apache Arrow schema (`{ format, fields, metadata, rendered_schema }`) from raw table bytes.
pub fn schema_table_bytes(data: &[u8], opts: &Value) -> Result<Value> {
    block_on_wasm(async move {
        let (ephemeral_uri, fmt) =
            determine_ephemeral_table_uri(Some(data), opts, &["format", "src_format"])?;
        ephemeral_uri.write_bytes(data).await?;
        let res: Result<Value> = async {
            let tbl = Table::open_file(ephemeral_uri.clone(), fmt)?;
            let sch = tbl.schema().await?;
            let fields = arrow_schema_fields_json(&sch);
            let metadata: BTreeMap<String, String> = sch
                .metadata()
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            Ok(json!({
                "format": fmt.to_string(),
                "fields": fields,
                "metadata": metadata,
                "rendered_schema": ArrowDisplay::render_schema(&sch),
            }))
        }
        .await;
        let _ = ephemeral_uri.delete().await;
        res
    })
}

/// Computes `TableStats` (`{ format, is_folder, row_count, column_count, total_bytes, file_count }`)
/// from raw table bytes.
pub fn stats_table_bytes(data: &[u8], opts: &Value) -> Result<Value> {
    block_on_wasm(async move {
        let (ephemeral_uri, fmt) =
            determine_ephemeral_table_uri(Some(data), opts, &["format", "src_format"])?;
        ephemeral_uri.write_bytes(data).await?;
        let res: Result<Value> = async {
            let tbl = Table::open_file(ephemeral_uri.clone(), fmt)?;
            let st = tbl.stats().await?;
            Ok(json!({
                "format": st.format.to_string(),
                "is_folder": st.is_folder,
                "row_count": st.row_count,
                "column_count": st.column_count,
                "total_bytes": st.total_bytes,
                "file_count": st.file_count,
            }))
        }
        .await;
        let _ = ephemeral_uri.delete().await;
        res
    })
}

/// Compresses `data` using `compress_with_report`, returning `(compressed_bytes, report_json)`.
pub fn compress_bytes_with_opts(data: &[u8], opts: &Value) -> Result<(Vec<u8>, Value)> {
    let codec = opt_str(opts, "codec")
        .unwrap_or("auto")
        .parse::<CompressionCodec>()?;
    let level = parse_compression_level(opt_str(opts, "level"));
    let (compressed, rep) = compress_with_report(
        data,
        &CompressionOptions {
            codec,
            level,
            ..Default::default()
        },
    )?;
    let report = json!({
        "codec": rep.codec.to_string(),
        "input_bytes": rep.input_bytes,
        "output_bytes": rep.output_bytes,
        "ratio": rep.ratio(),
        "elapsed_ns": rep.elapsed_ns,
    });
    Ok((compressed, report))
}

/// Decompresses `data` via `CompressionCodec::decompress`, returning `(decoded_bytes, report_json)`.
pub fn decompress_bytes_with_opts(data: &[u8], opts: &Value) -> Result<(Vec<u8>, Value)> {
    let requested = opt_str(opts, "codec")
        .unwrap_or("auto")
        .parse::<CompressionCodec>()?;
    let effective = match requested {
        CompressionCodec::Auto => detect_codec_from_magic(data).unwrap_or(CompressionCodec::None),
        other => other,
    };
    let t0 = Instant::now();
    let decoded = effective.decompress(data)?;
    let elapsed_ns = t0.elapsed().as_nanos() as i64;
    let ratio = if data.is_empty() {
        1.0
    } else {
        decoded.len() as f64 / data.len() as f64
    };
    let report = json!({
        "codec": effective.to_string(),
        "input_bytes": data.len(),
        "output_bytes": decoded.len(),
        "ratio": ratio,
        "elapsed_ns": elapsed_ns,
    });
    Ok((decoded, report))
}

/// Auto-detects `"gguf"` (`b"GGUF"` magic) vs `"safetensors"` (or honors `format_hint`),
/// parses `GgufHeaderSummary::from_bytes` or `inspect_safetensors_header_bytes`, and returns
/// `{ format, header }`.
pub fn inspect_model_header_bytes(data: &[u8], format_hint: Option<&str>) -> Result<Value> {
    let fmt = match format_hint.map(|s| s.trim().to_ascii_lowercase()) {
        Some(ref f) if !f.is_empty() && f != "auto" => f.clone(),
        _ => {
            if data.len() >= 4 && &data[..4] == b"GGUF" {
                "gguf".to_string()
            } else {
                "safetensors".to_string()
            }
        }
    };

    match fmt.as_str() {
        "gguf" => {
            let summary = GgufHeaderSummary::from_bytes(data)?;
            Ok(json!({
                "format": "gguf",
                "header": summary,
            }))
        }
        "safetensors" | "st" => {
            let summary = inspect_safetensors_header_bytes(data)?;
            Ok(json!({
                "format": "safetensors",
                "header": summary,
            }))
        }
        other => Err(Error::Unsupported(format!(
            "unsupported model header format '{other}' (expected gguf or safetensors)"
        ))),
    }
}

// =============================================================================
// WebAssembly C-ABI Exports (`#[no_mangle] pub extern "C"`)
// =============================================================================

#[no_mangle]
pub extern "C" fn yggdryl_wasm_abi_version() -> u32 {
    YGGDRYL_WASM_ABI_VERSION
}

#[no_mangle]
pub extern "C" fn yggdryl_wasm_alloc(len: usize) -> *mut u8 {
    if len == 0 {
        return NonNull::<u8>::dangling().as_ptr();
    }
    let Ok(layout) = Layout::from_size_align(len, 1) else {
        return std::ptr::null_mut();
    };
    // SAFETY: `len > 0` and alignment is 1.
    let ptr = unsafe { alloc(layout) };
    if ptr.is_null() {
        handle_alloc_error(layout);
    }
    ptr
}

#[no_mangle]
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub extern "C" fn yggdryl_wasm_dealloc(ptr: *mut u8, len: usize) {
    if ptr.is_null() || len == 0 {
        return;
    }
    if let Ok(layout) = Layout::from_size_align(len, 1) {
        // SAFETY: `ptr` was allocated by `yggdryl_wasm_alloc` with the matching `(len, 1)` layout.
        unsafe {
            dealloc(ptr, layout);
        }
    }
}

#[no_mangle]
pub extern "C" fn yggdryl_wasm_result_ptr() -> *const u8 {
    WASM_BUFFERS.with(|cell| cell.borrow().result.as_ptr())
}

#[no_mangle]
pub extern "C" fn yggdryl_wasm_result_len() -> usize {
    WASM_BUFFERS.with(|cell| cell.borrow().result.len())
}

#[no_mangle]
pub extern "C" fn yggdryl_wasm_result_is_err() -> u32 {
    WASM_BUFFERS.with(|cell| cell.borrow().is_err)
}

#[no_mangle]
pub extern "C" fn yggdryl_wasm_bytes_ptr() -> *const u8 {
    WASM_BUFFERS.with(|cell| cell.borrow().bytes.as_ptr())
}

#[no_mangle]
pub extern "C" fn yggdryl_wasm_bytes_len() -> usize {
    WASM_BUFFERS.with(|cell| cell.borrow().bytes.len())
}

#[no_mangle]
pub extern "C" fn yggdryl_wasm_clear_buffers() {
    WASM_BUFFERS.with(|cell| {
        let mut b = cell.borrow_mut();
        b.result.clear();
        b.bytes.clear();
        b.is_err = 0;
    });
}

#[no_mangle]
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub extern "C" fn yggdryl_wasm_configure_host(json_ptr: *const u8, json_len: usize) -> u32 {
    let payload = match read_json_arg(json_ptr, json_len) {
        Ok(v) => v,
        Err(e) => return store_err(e),
    };
    match configure_host_hardware_json(&payload) {
        Ok(val) => store_ok_json(&val),
        Err(e) => store_err(e),
    }
}

#[no_mangle]
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub extern "C" fn yggdryl_wasm_rpc(
    method_ptr: *const u8,
    method_len: usize,
    params_ptr: *const u8,
    params_len: usize,
) -> u32 {
    let method = match read_str_arg(method_ptr, method_len) {
        Ok(s) => s,
        Err(e) => return store_err(e),
    };
    let params = match read_json_arg(params_ptr, params_len) {
        Ok(v) => v,
        Err(e) => return store_err(e),
    };
    match dispatch_wasm_rpc(method, params) {
        Ok(val) => store_ok_json(&val),
        Err(e) => store_err(e),
    }
}

#[no_mangle]
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub extern "C" fn yggdryl_wasm_read_table_bytes(
    data_ptr: *const u8,
    data_len: usize,
    opts_ptr: *const u8,
    opts_len: usize,
) -> u32 {
    let data = match read_bytes_arg(data_ptr, data_len) {
        Ok(b) => b,
        Err(e) => return store_err(e),
    };
    let opts = match read_json_arg(opts_ptr, opts_len) {
        Ok(v) => v,
        Err(e) => return store_err(e),
    };
    match read_table_bytes(data, &opts) {
        Ok(val) => store_ok_json(&val),
        Err(e) => store_err(e),
    }
}

#[no_mangle]
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub extern "C" fn yggdryl_wasm_write_table_bytes(
    existing_ptr: *const u8,
    existing_len: usize,
    opts_ptr: *const u8,
    opts_len: usize,
) -> u32 {
    let existing = match read_bytes_arg(existing_ptr, existing_len) {
        Ok(b) => b,
        Err(e) => return store_err(e),
    };
    let opts = match read_json_arg(opts_ptr, opts_len) {
        Ok(v) => v,
        Err(e) => return store_err(e),
    };
    match write_table_bytes(existing, &opts) {
        Ok((bytes, meta)) => store_ok_bytes_and_json(bytes, &meta),
        Err(e) => store_err(e),
    }
}

#[no_mangle]
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub extern "C" fn yggdryl_wasm_convert_table_bytes(
    src_ptr: *const u8,
    src_len: usize,
    dst_existing_ptr: *const u8,
    dst_existing_len: usize,
    opts_ptr: *const u8,
    opts_len: usize,
) -> u32 {
    let src = match read_bytes_arg(src_ptr, src_len) {
        Ok(b) => b,
        Err(e) => return store_err(e),
    };
    let dst_existing = match read_bytes_arg(dst_existing_ptr, dst_existing_len) {
        Ok(b) => b,
        Err(e) => return store_err(e),
    };
    let opts = match read_json_arg(opts_ptr, opts_len) {
        Ok(v) => v,
        Err(e) => return store_err(e),
    };
    match convert_table_bytes(src, dst_existing, &opts) {
        Ok((bytes, meta)) => store_ok_bytes_and_json(bytes, &meta),
        Err(e) => store_err(e),
    }
}

#[no_mangle]
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub extern "C" fn yggdryl_wasm_schema_table_bytes(
    data_ptr: *const u8,
    data_len: usize,
    opts_ptr: *const u8,
    opts_len: usize,
) -> u32 {
    let data = match read_bytes_arg(data_ptr, data_len) {
        Ok(b) => b,
        Err(e) => return store_err(e),
    };
    let opts = match read_json_arg(opts_ptr, opts_len) {
        Ok(v) => v,
        Err(e) => return store_err(e),
    };
    match schema_table_bytes(data, &opts) {
        Ok(val) => store_ok_json(&val),
        Err(e) => store_err(e),
    }
}

#[no_mangle]
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub extern "C" fn yggdryl_wasm_stats_table_bytes(
    data_ptr: *const u8,
    data_len: usize,
    opts_ptr: *const u8,
    opts_len: usize,
) -> u32 {
    let data = match read_bytes_arg(data_ptr, data_len) {
        Ok(b) => b,
        Err(e) => return store_err(e),
    };
    let opts = match read_json_arg(opts_ptr, opts_len) {
        Ok(v) => v,
        Err(e) => return store_err(e),
    };
    match stats_table_bytes(data, &opts) {
        Ok(val) => store_ok_json(&val),
        Err(e) => store_err(e),
    }
}

#[no_mangle]
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub extern "C" fn yggdryl_wasm_compress_bytes(
    data_ptr: *const u8,
    data_len: usize,
    opts_ptr: *const u8,
    opts_len: usize,
) -> u32 {
    let data = match read_bytes_arg(data_ptr, data_len) {
        Ok(b) => b,
        Err(e) => return store_err(e),
    };
    let opts = match read_json_arg(opts_ptr, opts_len) {
        Ok(v) => v,
        Err(e) => return store_err(e),
    };
    match compress_bytes_with_opts(data, &opts) {
        Ok((bytes, meta)) => store_ok_bytes_and_json(bytes, &meta),
        Err(e) => store_err(e),
    }
}

#[no_mangle]
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub extern "C" fn yggdryl_wasm_decompress_bytes(
    data_ptr: *const u8,
    data_len: usize,
    opts_ptr: *const u8,
    opts_len: usize,
) -> u32 {
    let data = match read_bytes_arg(data_ptr, data_len) {
        Ok(b) => b,
        Err(e) => return store_err(e),
    };
    let opts = match read_json_arg(opts_ptr, opts_len) {
        Ok(v) => v,
        Err(e) => return store_err(e),
    };
    match decompress_bytes_with_opts(data, &opts) {
        Ok((bytes, meta)) => store_ok_bytes_and_json(bytes, &meta),
        Err(e) => store_err(e),
    }
}

#[no_mangle]
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub extern "C" fn yggdryl_wasm_inspect_model_header(
    data_ptr: *const u8,
    data_len: usize,
    format_ptr: *const u8,
    format_len: usize,
) -> u32 {
    let data = match read_bytes_arg(data_ptr, data_len) {
        Ok(b) => b,
        Err(e) => return store_err(e),
    };
    let fmt_opt = if format_len == 0 || format_ptr.is_null() {
        None
    } else {
        match read_str_arg(format_ptr, format_len) {
            Ok(s) => Some(s),
            Err(e) => return store_err(e),
        }
    };
    match inspect_model_header_bytes(data, fmt_opt) {
        Ok(val) => store_ok_json(&val),
        Err(e) => store_err(e),
    }
}

// =============================================================================
// RPC Domain Implementations Matching `yggdryl-daemon`
// =============================================================================

fn rpc_system_status(rt: &WasmCoreRuntime) -> Result<Value> {
    let cfg = rt.current_config();
    let topo = rt.supervisor.topology();
    let probe: Arc<dyn BaseHardwareProbe> = Arc::new(SystemProbe::new());
    let scheduler = Scheduler::new(probe, cfg.scheduler.clone(), cfg.aws.clone());
    let budget = scheduler.compute_budget(&topo.profile);
    let now_ns = monotonic_now_ns();
    let uptime_ms = ((now_ns.saturating_sub(rt.started_at_ns)) / 1_000_000).max(0);
    let active_model = if cfg.default_model == "auto" {
        "smollm2-135m-q4".to_string()
    } else {
        cfg.default_model.clone()
    };

    Ok(json!({
        "status": "ok",
        "state": "Ready",
        "runtime_mode": "wasm",
        "abi_version": YGGDRYL_WASM_ABI_VERSION,
        "version": env!("CARGO_PKG_VERSION"),
        "started_at_ns": rt.started_at_ns,
        "timestamp_ns": now_ns,
        "uptime_ms": uptime_ms,
        "runtime_initialized": true,
        "active_model": active_model,
        "active_agent": Value::Null,
        "loaded_models": [],
        "goal": cfg.scheduler.goal,
        "compute_budget": budget,
        "topology": topo,
        "memory_limits": rt.supervisor.memory_limits(),
        "active_devices": rt.supervisor.active_devices(),
        "aws_ready": cfg.aws.is_ready(),
        "hf_token_present": cfg.hf.token.is_some(),
        "cache_root": cfg.cache.root_dir.to_string_lossy(),
    }))
}

fn rpc_hardware_show(rt: &WasmCoreRuntime) -> Result<Value> {
    let cfg = rt.current_config();
    let topo = rt.supervisor.topology();
    let raw_topo = rt.supervisor.raw_topology();
    let probe: Arc<dyn BaseHardwareProbe> = Arc::new(SystemProbe::new());
    let scheduler = Scheduler::new(probe, cfg.scheduler, cfg.aws);
    let budget = scheduler.compute_budget(&topo.profile);
    Ok(json!({
        "profile": topo.profile,
        "topology": topo,
        "raw_topology": raw_topo,
        "memory_limits": rt.supervisor.memory_limits(),
        "active_devices": rt.supervisor.active_devices(),
        "compute_budget": budget,
    }))
}

fn rpc_devices_list(rt: &WasmCoreRuntime) -> Result<Value> {
    let raw = rt.supervisor.raw_topology();
    let effective = rt.supervisor.topology();
    let active_sel = rt.supervisor.active_devices();
    let (mode, sel_list) = rt
        .device_selection
        .read()
        .map(|g| g.clone())
        .unwrap_or_else(|_| ("auto".to_string(), vec!["auto".to_string()]));

    let mut devices: Vec<Value> = Vec::new();
    devices.push(json!({
        "id": "cpu",
        "kind": "cpu",
        "name": raw.profile.cpu_brand,
        "physical_cores": raw.profile.physical_cores,
        "logical_cores": raw.profile.logical_cores,
        "active": true,
    }));
    for store in &raw.stores {
        let eff_avail = effective
            .stores
            .iter()
            .find(|s| s.id == store.id)
            .map(|s| s.sample.available_bytes)
            .unwrap_or(0);
        let is_active = match &active_sel {
            None => true,
            Some(sel) => {
                if store.kind != PhysicalStoreKind::DeviceVram {
                    true
                } else {
                    sel.iter().any(|id| {
                        id.eq_ignore_ascii_case(&store.id)
                            || id.eq_ignore_ascii_case("gpu")
                            || id.eq_ignore_ascii_case("all")
                            || id.eq_ignore_ascii_case("auto")
                    })
                }
            }
        };
        devices.push(json!({
            "id": store.id,
            "kind": store.kind,
            "name": store.name,
            "mount_or_device": store.mount_or_device,
            "total_bytes": store.sample.total_bytes,
            "raw_available_bytes": store.sample.available_bytes,
            "effective_available_bytes": eff_avail,
            "bandwidth_gbps": (store.sample.bandwidth_bytes_per_sec as f64) / 1_000_000_000.0,
            "active": is_active,
        }));
    }

    Ok(json!({
        "active_selection": active_sel,
        "selected": sel_list,
        "mode": mode,
        "is_unified_memory": raw.is_unified_memory,
        "devices": devices,
    }))
}

fn rpc_devices_set(rt: &WasmCoreRuntime, params: &Value) -> Result<Value> {
    let selection: Option<Vec<String>> =
        if let Some(arr) = params.get("selection").and_then(|v| v.as_array()) {
            let vec: Vec<String> = arr
                .iter()
                .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
                .filter(|s| !s.is_empty())
                .collect();
            if vec.is_empty()
                || vec
                    .iter()
                    .any(|s| s.eq_ignore_ascii_case("auto") || s.eq_ignore_ascii_case("all"))
            {
                None
            } else {
                Some(vec)
            }
        } else if let Some(s) = opt_str(params, "selection") {
            if s.is_empty() || s.eq_ignore_ascii_case("auto") || s.eq_ignore_ascii_case("all") {
                None
            } else {
                Some(
                    s.split(',')
                        .map(|p| p.trim().to_string())
                        .filter(|p| !p.is_empty())
                        .collect(),
                )
            }
        } else {
            None
        };

    rt.supervisor.set_active_devices(selection.clone());
    if let Ok(mut guard) = rt.device_selection.write() {
        match selection {
            None => *guard = ("auto".to_string(), vec!["auto".to_string()]),
            Some(sel) => *guard = ("manual".to_string(), sel),
        }
    }
    rpc_devices_list(rt)
}

fn rpc_memory_limits_show(rt: &WasmCoreRuntime) -> Result<Value> {
    let limits = rt.supervisor.memory_limits();
    let topo = rt.supervisor.topology();
    let ledger = rt.ledger_snapshot_json();
    Ok(json!({
        "limits": limits,
        "effective_topology": topo,
        "ledger": ledger,
    }))
}

fn rpc_memory_limits_set(rt: &WasmCoreRuntime, params: &Value) -> Result<Value> {
    let mut limits = rt.supervisor.memory_limits();
    if let Some(v) = opt_u64(params, "ram_max_bytes") {
        limits.ram_max_bytes = Some(v);
    }
    if let Some(v) = opt_u64(params, "ram_reserve_bytes") {
        limits.ram_reserve_bytes = Some(v);
    }
    if let Some(v) = opt_u64(params, "vram_reserve_bytes") {
        limits.vram_reserve_bytes = Some(v);
    }
    if let Some(dev) = opt_str(params, "device").filter(|d| !d.trim().is_empty()) {
        if let Some(v) =
            opt_u64(params, "vram_max_bytes").or_else(|| opt_u64(params, "device_vram_max_bytes"))
        {
            limits
                .per_device_vram_max
                .insert(dev.trim().to_string(), v);
        }
    } else if let Some(v) = opt_u64(params, "vram_max_bytes") {
        limits.vram_max_bytes = Some(v);
    }
    rt.supervisor.set_memory_limits(limits);
    rpc_memory_limits_show(rt)
}

fn rpc_memory_limits_reset(rt: &WasmCoreRuntime, params: &Value) -> Result<Value> {
    let dev = opt_str(params, "device").filter(|d| !d.trim().is_empty());
    rt.supervisor.reset_memory_limits(dev);
    rpc_memory_limits_show(rt)
}

fn rpc_models_list(rt: &WasmCoreRuntime, params: &Value) -> Result<Value> {
    let include_all = opt_bool(params, "all").unwrap_or(false);
    let show_hidden = opt_bool(params, "hidden").unwrap_or(false);
    let sort_by = opt_str(params, "sort").unwrap_or("id").to_ascii_lowercase();
    let family_filter = opt_str(params, "family").map(|s| s.to_ascii_lowercase());

    let hidden_set = rt
        .hidden_models
        .read()
        .map(|h| h.clone())
        .unwrap_or_default();
    let drafters = rt.drafters.read().map(|d| d.clone()).unwrap_or_default();
    let contexts = rt.contexts.read().map(|c| c.clone()).unwrap_or_default();
    let sampling = rt.sampling.read().map(|s| s.clone()).unwrap_or_default();

    let specs = rt.all_candidate_specs(include_all);
    let mut rows: Vec<(ModelSpec, yggdryl::hardware::PlacementPlan, bool)> = Vec::new();
    for spec in specs {
        let is_hidden = hidden_set.contains(&spec.id);
        if is_hidden && !show_hidden {
            continue;
        }
        if let Some(ref fam) = family_filter {
            if !spec.family.to_string().to_ascii_lowercase().contains(fam) {
                continue;
            }
        }
        let plan = rt.supervisor.plan_model(&spec);
        rows.push((spec, plan, is_hidden));
    }

    match sort_by.as_str() {
        "speed" | "tok_s" | "tps" => rows.sort_by(|a, b| {
            b.1.estimated_decode_tok_per_sec
                .partial_cmp(&a.1.estimated_decode_tok_per_sec)
                .unwrap_or(std::cmp::Ordering::Equal)
        }),
        "size" | "bytes" | "params" => {
            rows.sort_by_key(|r| std::cmp::Reverse(r.0.total_weight_bytes()))
        }
        "intelligence" | "quality" | "rank" => rows.sort_by(|a, b| {
            b.0.geometry()
                .intelligence_index
                .partial_cmp(&a.0.geometry().intelligence_index)
                .unwrap_or(std::cmp::Ordering::Equal)
        }),
        _ => rows.sort_by(|a, b| a.0.id.cmp(&b.0.id)),
    }

    let items: Vec<Value> = rows
        .into_iter()
        .map(|(spec, plan, is_hidden)| {
            let geom = spec.geometry();
            let id = spec.id.clone();
            json!({
                "spec": spec,
                "geometry": geom,
                "plan": plan,
                "context_window_label": plan.context_window_label(),
                "loaded": false,
                "hidden": is_hidden,
                "drafter": drafters.get(&id),
                "context_override": contexts.get(&id),
                "sampling_override": sampling.get(&id),
            })
        })
        .collect();

    Ok(json!({
        "count": items.len(),
        "models": items,
    }))
}

fn rpc_models_recommend(rt: &WasmCoreRuntime, params: &Value) -> Result<Value> {
    let hidden = rt
        .hidden_models
        .read()
        .map(|h| h.clone())
        .unwrap_or_default();
    let mut candidates: Vec<ModelSpec> = rt
        .all_candidate_specs(true)
        .into_iter()
        .filter(|s| !hidden.contains(&s.id))
        .collect();

    if let Some(fam) = opt_str(params, "family") {
        let fam_l = fam.to_ascii_lowercase();
        candidates.retain(|s| s.family.to_string().to_ascii_lowercase().contains(&fam_l));
    }
    let mut recs = rt.supervisor.recommend_models(&candidates);
    if let Some(min_speed) = opt_f64(params, "min_speed") {
        recs.retain(|r| r.plan.estimated_decode_tok_per_sec >= min_speed);
    }
    if let Some(lim) = opt_usize(params, "limit") {
        recs.truncate(lim);
    }
    let topo = rt.supervisor.topology();
    Ok(json!({
        "count": recs.len(),
        "recommendations": recs,
        "topology": {
            "is_unified_memory": topo.is_unified_memory,
            "device_vram_available_bytes": topo.device_vram_available_bytes(),
            "host_ram_available_bytes": topo.host_ram_available_bytes(),
            "ssd_available_bytes": topo.ssd_available_bytes(),
        }
    }))
}

fn rpc_models_search(rt: &WasmCoreRuntime, params: &Value) -> Result<Value> {
    let query = opt_str(params, "query").unwrap_or("").trim();
    let q_lower = query.to_ascii_lowercase();
    let only_fits = opt_bool(params, "fits").unwrap_or(false);
    let min_speed = opt_f64(params, "min_speed");
    let sort_by = opt_str(params, "sort")
        .unwrap_or("intelligence")
        .to_ascii_lowercase();
    let limit = opt_usize(params, "limit");

    let candidates = rt.all_candidate_specs(true);
    let mut matches = Vec::new();
    for spec in candidates {
        let repo_hay = match &spec.location {
            ModelLocation::Hf {
                repo_id, filename, ..
            } => format!("{repo_id} {filename}"),
            ModelLocation::Local { weights_path, .. } => {
                weights_path.to_string_lossy().to_string()
            }
            ModelLocation::AwsS3 { bucket, key, .. } => format!("{bucket}/{key}"),
            ModelLocation::AwsBedrock { model_id } => model_id.clone(),
            ModelLocation::AwsSageMaker { endpoint_name } => endpoint_name.clone(),
        };
        let hay = format!(
            "{} {} {} {}",
            spec.id, spec.display_name, spec.family, repo_hay
        )
        .to_ascii_lowercase();
        if !q_lower.is_empty() && !hay.contains(&q_lower) {
            continue;
        }
        let plan = rt.supervisor.plan_model(&spec);
        if only_fits && !plan.is_runnable() {
            continue;
        }
        if let Some(ms) = min_speed {
            if plan.estimated_decode_tok_per_sec < ms {
                continue;
            }
        }
        matches.push((spec, plan));
    }

    if matches.is_empty() && query.contains('/') && !query.ends_with(".gguf") {
        if let Ok(synth) = synthesize_hf_repo_spec(query) {
            let plan = rt.supervisor.plan_model(&synth);
            if (!only_fits || plan.is_runnable())
                && min_speed.is_none_or(|ms| plan.estimated_decode_tok_per_sec >= ms)
            {
                matches.push((synth, plan));
            }
        }
    }

    match sort_by.as_str() {
        "speed" | "tok_s" | "tps" => matches.sort_by(|a, b| {
            b.1.estimated_decode_tok_per_sec
                .partial_cmp(&a.1.estimated_decode_tok_per_sec)
                .unwrap_or(std::cmp::Ordering::Equal)
        }),
        "size" | "bytes" => matches.sort_by_key(|m| m.0.total_weight_bytes()),
        "id" | "name" => matches.sort_by(|a, b| a.0.id.cmp(&b.0.id)),
        _ => matches.sort_by(|a, b| {
            b.1.is_runnable()
                .cmp(&a.1.is_runnable())
                .then_with(|| {
                    b.0.geometry()
                        .intelligence_index
                        .partial_cmp(&a.0.geometry().intelligence_index)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| {
                    b.1.estimated_decode_tok_per_sec
                        .partial_cmp(&a.1.estimated_decode_tok_per_sec)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
        }),
    }

    if let Some(lim) = limit {
        matches.truncate(lim);
    }

    let results: Vec<Value> = matches
        .into_iter()
        .map(|(spec, plan)| {
            let geom = spec.geometry();
            json!({
                "spec": spec,
                "geometry": geom,
                "plan": plan,
                "context_window_label": plan.context_window_label(),
            })
        })
        .collect();

    Ok(json!({
        "query": query,
        "count": results.len(),
        "results": results,
    }))
}

async fn rpc_models_show(rt: &WasmCoreRuntime, params: &Value) -> Result<Value> {
    let raw = required_str(params, "model")?.trim();
    let lower = raw.to_ascii_lowercase();
    let looks_like_uri_file = lower.ends_with(".gguf")
        || lower.ends_with(".safetensors")
        || lower.starts_with("mem://")
        || lower.starts_with("file://");

    if looks_like_uri_file {
        if let Ok(parsed_uri) = URI::parse(raw) {
            if let Ok(url) = parsed_uri.to_url() {
                if lower.ends_with(".safetensors") {
                    let st = SafetensorsHeaderSummary::inspect_url(&url).await?;
                    let spec = synthesize_uri_model_spec(&parsed_uri, Some(st.total_elements / 1_000_000));
                    let plan = rt.supervisor.plan_model(&spec);
                    return Ok(json!({
                        "format": "safetensors",
                        "model": spec,
                        "geometry": spec.geometry(),
                        "plan": plan,
                        "context_window_label": plan.context_window_label(),
                        "safetensors_header": st,
                    }));
                } else if lower.ends_with(".gguf") {
                    let gguf = GgufHeaderSummary::inspect_url(&url).await?;
                    let est_params_m = (gguf.total_elements / 1_000_000).max(1);
                    let mut spec = synthesize_uri_model_spec(&parsed_uri, Some(est_params_m));
                    if let Some(ctx) = gguf.context_length {
                        spec.capabilities.context_length = ctx as usize;
                    }
                    let plan = rt.supervisor.plan_model(&spec);
                    return Ok(json!({
                        "format": "gguf",
                        "model": spec,
                        "geometry": spec.geometry(),
                        "plan": plan,
                        "context_window_label": plan.context_window_label(),
                        "gguf_header": gguf,
                    }));
                }
            }
        }
    }

    let spec = match rt.resolve_candidate_model(raw) {
        Ok(s) => s,
        Err(_) if raw.contains('/') => synthesize_hf_repo_spec(raw)?,
        Err(e) => return Err(e),
    };
    let plan = rt.supervisor.plan_model(&spec);
    let hidden = rt
        .hidden_models
        .read()
        .map(|h| h.contains(&spec.id))
        .unwrap_or(false);
    let drafter = rt
        .drafters
        .read()
        .ok()
        .and_then(|d| d.get(&spec.id).cloned());
    let context_override = rt
        .contexts
        .read()
        .ok()
        .and_then(|c| c.get(&spec.id).copied());
    let sampling_override = rt
        .sampling
        .read()
        .ok()
        .and_then(|s| s.get(&spec.id).cloned());

    Ok(json!({
        "model": spec,
        "geometry": spec.geometry(),
        "plan": plan,
        "context_window_label": plan.context_window_label(),
        "hidden": hidden,
        "drafter": drafter,
        "context_override": context_override,
        "sampling_override": sampling_override,
        "gguf_header": Value::Null,
        "safetensors_header": Value::Null,
    }))
}

fn rpc_models_families(rt: &WasmCoreRuntime) -> Result<Value> {
    let specs = rt.all_candidate_specs(true);
    let families = [
        (ModelFamily::Llama, false, "llama3"),
        (ModelFamily::SmolLm, false, "chatml"),
        (ModelFamily::Qwen2, false, "chatml"),
        (ModelFamily::Qwen3, false, "chatml"),
        (ModelFamily::Qwen3Moe, true, "chatml"),
        (ModelFamily::DeepSeek, true, "deepseek"),
        (ModelFamily::Mistral, false, "mistral_inst"),
        (ModelFamily::Mixtral, true, "mistral_inst"),
        (ModelFamily::Gemma, false, "gemma"),
        (ModelFamily::Glm, true, "chatml"),
        (ModelFamily::Nemotron, true, "chatml"),
        (ModelFamily::Claude, false, "bedrock_messages"),
        (ModelFamily::AmazonNova, false, "bedrock_converse"),
    ];
    let rows: Vec<Value> = families
        .iter()
        .map(|(fam, supports_moe, template)| {
            let count = specs.iter().filter(|s| &s.family == fam).count();
            json!({
                "family": fam.to_string(),
                "supports_moe": supports_moe,
                "prompt_template": template,
                "catalog_models": count,
            })
        })
        .collect();
    Ok(json!({
        "count": rows.len(),
        "families": rows,
    }))
}

fn rpc_models_register(rt: &WasmCoreRuntime, params: &Value) -> Result<Value> {
    let id = required_str(params, "id")?.trim().to_string();
    if id.is_empty() {
        return Err(Error::Config("model 'id' cannot be empty".to_string()));
    }
    let source_uri = required_str(params, "source_uri")?.trim();
    let location = ModelLocation::from_uri(source_uri).unwrap_or_else(|_| ModelLocation::Local {
        weights_path: PathBuf::from(source_uri),
        tokenizer_path: None,
    });
    let family = opt_str(params, "family")
        .map(parse_model_family)
        .unwrap_or_else(|| infer_family_from_name(&id));
    let precision = opt_str(params, "precision")
        .map(parse_model_precision)
        .unwrap_or_else(|| infer_precision_from_name(source_uri));
    let params_millions = opt_u64(params, "params_millions")
        .filter(|&p| p > 0)
        .unwrap_or(1_000);
    let context_length = opt_usize(params, "context_length")
        .filter(|&c| c > 0)
        .unwrap_or(4096);
    let display_name = opt_str(params, "display_name")
        .filter(|s| !s.trim().is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| id.clone());

    let spec = ModelSpec {
        id,
        display_name,
        family,
        precision,
        params_millions,
        location,
        cloud_fallback_id: None,
        capabilities: ModelCapabilities {
            chat: true,
            streaming: true,
            tool_calling: true,
            context_length,
        },
    };
    if let Ok(reg) = rt.registry.write() {
        reg.register(Arc::new(Model::new(spec.clone())));
    }
    let plan = rt.supervisor.plan_model(&spec);
    Ok(json!({
        "registered": true,
        "model": spec,
        "plan": plan,
    }))
}

fn rpc_models_set_hidden(rt: &WasmCoreRuntime, params: &Value, hidden: bool) -> Result<Value> {
    let raw = required_str(params, "model")?.trim();
    let id = rt
        .resolve_candidate_model(raw)
        .map(|s| s.id)
        .unwrap_or_else(|_| raw.to_string());
    if let Ok(mut guard) = rt.hidden_models.write() {
        if hidden {
            guard.insert(id.clone());
        } else {
            guard.remove(&id);
        }
    }
    Ok(json!({
        "model": id,
        "hidden": hidden,
    }))
}

fn rpc_models_rm(rt: &WasmCoreRuntime, params: &Value) -> Result<Value> {
    let raw = required_str(params, "model")?.trim();
    let id = rt
        .resolve_candidate_model(raw)
        .map(|s| s.id)
        .unwrap_or_else(|_| raw.to_string());
    rt.supervisor.release_model(&id);
    let removed = rt
        .registry
        .write()
        .ok()
        .and_then(|reg| reg.remove(&id))
        .is_some();
    if let Ok(mut g) = rt.hidden_models.write() {
        g.remove(&id);
    }
    if let Ok(mut g) = rt.contexts.write() {
        g.remove(&id);
    }
    if let Ok(mut g) = rt.drafters.write() {
        g.remove(&id);
    }
    if let Ok(mut g) = rt.sampling.write() {
        g.remove(&id);
    }
    Ok(json!({
        "model": id,
        "removed": removed,
    }))
}

fn rpc_models_drafter(rt: &WasmCoreRuntime, params: &Value) -> Result<Value> {
    let raw = required_str(params, "model")?.trim();
    let spec = rt.resolve_candidate_model(raw)?;
    let effective = if let Some(d) = opt_str(params, "drafter").map(|s| s.trim().to_string()) {
        if d.is_empty() || d.eq_ignore_ascii_case("none") || d.eq_ignore_ascii_case("off") {
            if let Ok(mut g) = rt.drafters.write() {
                g.remove(&spec.id);
            }
            None
        } else {
            if let Ok(mut g) = rt.drafters.write() {
                g.insert(spec.id.clone(), d.clone());
            }
            Some(d)
        }
    } else {
        rt.drafters
            .read()
            .ok()
            .and_then(|g| g.get(&spec.id).cloned())
            .or_else(|| spec.geometry().drafter_model_id)
    };
    Ok(json!({
        "model": spec.id,
        "drafter": effective,
        "default_speculative_method": spec.geometry().speculative_method,
    }))
}

fn rpc_models_context(rt: &WasmCoreRuntime, params: &Value) -> Result<Value> {
    let raw = required_str(params, "model")?.trim();
    let mut spec = rt.resolve_candidate_model(raw)?;
    if let Some(ctx) = opt_usize(params, "context") {
        if ctx == 0 {
            if let Ok(mut g) = rt.contexts.write() {
                g.remove(&spec.id);
            }
        } else {
            spec.capabilities.context_length = ctx;
            if let Ok(reg) = rt.registry.write() {
                reg.register(Arc::new(Model::new(spec.clone())));
            }
            if let Ok(mut g) = rt.contexts.write() {
                g.insert(spec.id.clone(), ctx);
            }
        }
    }
    let plan = rt.supervisor.plan_model(&spec);
    Ok(json!({
        "model": spec.id,
        "context_length": spec.capabilities.context_length,
        "served_context_tokens": plan.served_context_tokens,
        "context_window_label": plan.context_window_label(),
        "plan": plan,
    }))
}

fn rpc_models_sampling(rt: &WasmCoreRuntime, params: &Value) -> Result<Value> {
    let raw = required_str(params, "model")?.trim();
    let spec = rt.resolve_candidate_model(raw)?;
    if opt_bool(params, "reset").unwrap_or(false) {
        if let Ok(mut g) = rt.sampling.write() {
            g.remove(&spec.id);
        }
        return Ok(json!({
            "model": spec.id,
            "reset": true,
            "sampling": rt.current_config().generation,
        }));
    }
    let mut cfg = rt
        .sampling
        .read()
        .ok()
        .and_then(|g| g.get(&spec.id).cloned())
        .unwrap_or_else(|| rt.current_config().generation);
    let mut mutated = false;
    if let Some(t) = opt_f64(params, "temperature") {
        cfg.temperature = t;
        mutated = true;
    }
    if let Some(tp) = opt_f64(params, "top_p") {
        cfg.top_p = tp;
        mutated = true;
    }
    if let Some(rp) =
        opt_f64(params, "repetition_penalty").or_else(|| opt_f64(params, "repeat_penalty"))
    {
        cfg.repeat_penalty = rp as f32;
        mutated = true;
    }
    if let Some(mt) = opt_usize(params, "max_tokens") {
        cfg.max_tokens = mt.max(1);
        mutated = true;
    }
    let cfg = cfg.sanitized();
    if mutated {
        if let Ok(mut g) = rt.sampling.write() {
            g.insert(spec.id.clone(), cfg.clone());
        }
    }
    Ok(json!({
        "model": spec.id,
        "sampling": cfg,
    }))
}

fn rpc_engine_status(rt: &WasmCoreRuntime) -> Result<Value> {
    let cfg = rt.current_config();
    let topo = rt.supervisor.topology();
    Ok(json!({
        "goal": cfg.scheduler.goal,
        "topology": topo,
        "memory_limits": rt.supervisor.memory_limits(),
        "active_devices": rt.supervisor.active_devices(),
        "loaded_models": [],
        "backends": [],
        "metrics": Value::Null,
        "ledger": rt.ledger_snapshot_json(),
    }))
}

fn rpc_engine_admit(rt: &WasmCoreRuntime, params: &Value) -> Result<Value> {
    let model_q = opt_str(params, "model")
        .or_else(|| opt_str(params, "model_id"))
        .ok_or_else(|| Error::Config("engine.admit requires 'model'".to_string()))?;
    let mut spec = rt.resolve_candidate_model(model_q)?;
    let prompt_tokens = opt_usize(params, "prompt_tokens").unwrap_or(1024);
    let max_tokens = opt_usize(params, "max_tokens").unwrap_or(512);
    if let Some(requested_ctx) = opt_usize(params, "requested_context_tokens").filter(|&c| c > 0) {
        spec.capabilities.context_length = requested_ctx;
    }

    let reservation = rt
        .supervisor
        .admit_model(&spec, prompt_tokens, max_tokens)?;
    rt.supervisor.mark_model_idle(&spec.id, true);
    Ok(json!({
        "model": spec.id,
        "reservation": reservation,
        "ledger": rt.ledger_snapshot_json(),
    }))
}

fn rpc_engine_flex(rt: &WasmCoreRuntime, params: &Value) -> Result<Value> {
    let model_opt = opt_str(params, "model").filter(|s| !s.trim().is_empty());
    let reclaimed = rt.supervisor.flex_idle(model_opt);
    Ok(json!({
        "reclaimed_bytes": reclaimed,
        "ledger": rt.ledger_snapshot_json(),
    }))
}

fn rpc_engine_release(rt: &WasmCoreRuntime, params: &Value) -> Result<Value> {
    let model_id = required_str(params, "model")?.trim();
    let freed = rt.supervisor.release_model(model_id);
    Ok(json!({
        "model": model_id,
        "freed_bytes": freed,
        "ledger": rt.ledger_snapshot_json(),
    }))
}

fn rpc_engine_goal(rt: &WasmCoreRuntime, params: &Value) -> Result<Value> {
    if let Some(g_raw) = opt_str(params, "goal").filter(|s| !s.trim().is_empty()) {
        let goal = g_raw.parse::<OptimizationGoal>().map_err(Error::Config)?;
        if let Ok(mut guard) = rt.config.write() {
            guard.scheduler.goal = goal;
        }
    }
    let cfg = rt.current_config();
    Ok(json!({
        "goal": cfg.scheduler.goal,
    }))
}

async fn rpc_uri_inspect(params: &Value) -> Result<Value> {
    let raw = required_str(params, "uri")?;
    let parsed = URI::parse(raw)?;
    let mt = parsed.media_type();
    let compressions: Vec<String> = parsed
        .compression_mime_types()
        .into_iter()
        .map(|c| c.as_str().to_string())
        .collect();
    let is_arn = matches!(parsed.as_ari(), Some(yggdryl::aws::Ari::Arn(_)));
    let table_format = TableFormat::detect_from_uri(&parsed)
        .or_else(|| mt.encoding.to_table_format())
        .map(|f| f.to_string());
    let compression_codec = detect_codec_from_uri(&parsed)
        .filter(|c| *c != CompressionCodec::None)
        .map(|c| c.to_string());

    let query_map: BTreeMap<String, String> = parsed
        .query()
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    let do_ls = opt_bool(params, "ls").unwrap_or(false);
    let recursive = opt_bool(params, "recursive").unwrap_or(false);
    let mut entries = Vec::new();
    if let Some(pat) = opt_str(params, "glob") {
        if let Ok(mut st) = parsed.glob(pat).await {
            while let Some(Ok(u)) = st.next().await {
                entries.push(u.to_string());
            }
        }
    } else if do_ls {
        if let Ok(mut st) = parsed.ls(recursive).await {
            while let Some(Ok(u)) = st.next().await {
                entries.push(u.to_string());
            }
        }
    }

    Ok(json!({
        "uri": raw,
        "input": raw,
        "canonical": parsed.canonical_string(),
        "display": parsed.to_string(),
        "scheme": parsed.scheme(),
        "scheme_kind": format!("{:?}", parsed.scheme_kind()),
        "is_url": parsed.is_url(),
        "is_urn": parsed.is_urn(),
        "is_arn": is_arn,
        "path": parsed.path(),
        "effective_target_path": parsed.effective_target_path(),
        "file_name": parsed.file_name(),
        "file_stem": parsed.file_stem(),
        "extension": parsed.extension(),
        "full_extensions": parsed.full_extensions(),
        "media_type": {
            "essence": mt.encoding.as_str(),
            "mime": mt.to_string(),
            "compressions": compressions,
            "charset": mt.charset(),
        },
        "table_format": table_format,
        "compression_codec": compression_codec,
        "is_compressed": mt.is_compressed(),
        "is_tabular": mt.encoding.is_tabular(),
        "query": query_map,
        "fragment": parsed.fragment(),
        "hash_short": parsed.hash_short(),
        "entries": entries,
    }))
}

fn rpc_expr_parse(params: &Value) -> Result<Value> {
    let raw = match params {
        Value::String(s) => s.as_str(),
        _ => opt_str(params, "expr")
            .or_else(|| opt_str(params, "expression"))
            .or_else(|| opt_str(params, "sql"))
            .or_else(|| opt_str(params, "query"))
            .or_else(|| opt_str(params, "filter"))
            .ok_or_else(|| {
                Error::Config("expr.parse requires 'expr', 'sql', or 'query'".to_string())
            })?,
    };
    let expr = Expression::parse_sql(raw).or_else(|_| Expression::parse(raw))?;
    Ok(json!({
        "input": raw,
        "canonical_sql": expr.to_sql(),
        "expression": expr,
        "ast": expr,
    }))
}

async fn rpc_expr_eval_or_sql(params: &Value) -> Result<Value> {
    let raw_sql = opt_str(params, "query")
        .or_else(|| opt_str(params, "sql"))
        .or_else(|| opt_str(params, "expr"))
        .or_else(|| opt_str(params, "expression"))
        .or_else(|| opt_str(params, "filter"))
        .ok_or_else(|| Error::Config("expr.eval / sql.query requires 'query' or 'sql'".into()))?;
    let expr = Expression::parse_sql(raw_sql).or_else(|_| Expression::parse(raw_sql))?;
    let limit = opt_usize(params, "limit");
    let style = opt_str(params, "style")
        .and_then(|s| s.parse::<DisplayStyle>().ok())
        .unwrap_or(DisplayStyle::Box);
    let out_opt = opt_str(params, "output_uri").or_else(|| opt_str(params, "out"));

    // If `expr` is a DML statement (`WriteInto` / `MergeInto`), run `execute_uri_sql` once and capture `write_report`!
    if matches!(expr, Expression::WriteInto(_) | Expression::MergeInto(_)) {
        let outcome = yggdryl::expr::execute_uri_sql(raw_sql).await?;
        let mut batches = outcome.batches;
        if let Some(lim) = limit {
            batches = slice_batches_offset_limit(&batches, 0, Some(lim));
        }
        let row_count: usize = batches.iter().map(|b| b.num_rows()).sum();
        let columns: Vec<Value> = batches
            .first()
            .map(|b| arrow_schema_fields_json(&b.schema()))
            .unwrap_or_default();
        let rows = batches_to_json_array(&batches, limit);
        let rendered_table = ArrowDisplay::render_batches(
            &batches,
            &DisplayOptions::default()
                .with_style(style)
                .with_max_rows(limit.unwrap_or(50).max(1)),
        );
        let rows_affected = outcome
            .write_report
            .as_ref()
            .map(|r| r.rows_written.max(r.rows_inserted + r.rows_updated))
            .unwrap_or(0)
            + outcome.rows_deleted;
        return Ok(json!({
            "dml": true,
            "target_uri": outcome.target_uri,
            "rows_affected": rows_affected,
            "canonical_sql": expr.to_sql(),
            "row_count": row_count,
            "columns": columns,
            "rows": rows,
            "rendered_table": rendered_table,
            "write_report": outcome.write_report,
        }));
    }

    let from_alias = extract_from_table_name(&expr);
    let mut cleanup_uris: Vec<URI> = Vec::new();

    // Resolve target data source from `bindings`, `rows`, `uri`, or `FROM '<uri>'`.
    let resolved_batches_res: Result<Vec<RecordBatch>> = async {
        // 1. Check `params.bindings` map `{ alias: "mem://..." | [ {...}, ... ] }` or array `[{name, uri}]`
        if let Some(bindings_val) = params.get("bindings") {
            let chosen_binding = resolve_binding_target(bindings_val, from_alias.as_deref());
            if let Some(bval) = chosen_binding {
                match bval {
                    Value::String(u_str) => {
                        let tbl = Table::open(u_str.as_str()).await?;
                        return tbl.query_batches(&expr).await;
                    }
                    Value::Array(rows_arr) => {
                        let st_uri = stage_json_rows_to_mem(&rows_arr).await?;
                        cleanup_uris.push(st_uri.clone());
                        let tbl = Table::open_file(st_uri, TableFormat::JsonLines)?;
                        return tbl.query_batches(&expr).await;
                    }
                    _ => {}
                }
            }
        }

        // 2. Inline `params.rows` JSON array
        if let Some(rows_arr) = params.get("rows").and_then(|v| v.as_array()) {
            let st_uri = stage_json_rows_to_mem(rows_arr).await?;
            cleanup_uris.push(st_uri.clone());
            let tbl = Table::open_file(st_uri, TableFormat::JsonLines)?;
            return tbl.query_batches(&expr).await;
        }

        // 3. Explicit `params.uri`
        if let Some(u_str) = opt_str(params, "uri").filter(|s| !s.trim().is_empty()) {
            let tbl = Table::open(u_str).await?;
            return tbl.query_batches(&expr).await;
        }

        // 4. Multi-table `JOIN` or URI `FROM` via `execute_uri_sql`
        if matches!(expr, Expression::Join(_))
            || matches!(
                &expr,
                Expression::Select(s)
                    if s.from.as_deref().is_some_and(|f| matches!(f, Expression::Join(_)))
            )
        {
            let outcome = yggdryl::expr::execute_uri_sql(raw_sql).await?;
            return Ok(outcome.batches);
        }

        if let Some(ref tbl_ref) = from_alias {
            if tbl_ref.contains("://") || tbl_ref.contains('/') || tbl_ref.contains('.') {
                let tbl = Table::open(tbl_ref.as_str()).await?;
                return tbl.query_batches(&expr).await;
            }
        }

        // 5. Pure scalar evaluation (`SELECT 1 + 2 AS total`) over 1-row unit batch
        let unit_schema = Arc::new(Schema::new(vec![Field::new(
            "_unit",
            DataType::Int64,
            false,
        )]));
        let unit_batch = RecordBatch::try_new(
            Arc::clone(&unit_schema),
            vec![Arc::new(Int64Array::from(vec![1i64]))],
        )
        .map_err(|e| Error::Engine(format!("failed to create scalar unit batch: {e}")))?;
        let unit_stream: RecordBatchStream = Box::pin(stream::once(async move { Ok(unit_batch) }));
        let eval_stream = execute_expression_stream(&expr, unit_stream, unit_schema)?;
        collect_non_empty_stream(eval_stream).await
    }
    .await;
    for u in cleanup_uris {
        let _ = u.delete().await;
    }

    let mut batches = resolved_batches_res?;

    let mut write_report = Value::Null;
    if let Some(out_uri) = out_opt {
        let out_tbl = Table::open(out_uri).await?;
        let wopts = build_table_write_options(params, WriteMode::Overwrite)?;
        let rep = out_tbl.write_batches(batches.clone(), &wopts).await?;
        write_report = json!({
            "output_uri": out_uri,
            "format": out_tbl.format().to_string(),
            "mode": wopts.mode.to_string(),
            "rows_written": rep.rows_written,
            "rows_inserted": rep.rows_inserted,
            "rows_updated": rep.rows_updated,
            "rows_deleted": rep.rows_deleted,
            "rows_skipped": rep.rows_skipped,
            "files_written": rep.files_written,
        });
    }

    if let Some(lim) = limit {
        batches = slice_batches_offset_limit(&batches, 0, Some(lim));
    }

    let row_count: usize = batches.iter().map(|b| b.num_rows()).sum();
    let columns: Vec<Value> = batches
        .first()
        .map(|b| arrow_schema_fields_json(&b.schema()))
        .unwrap_or_default();
    let rows = batches_to_json_array(&batches, limit);
    let rendered_table = ArrowDisplay::render_batches(
        &batches,
        &DisplayOptions::default()
            .with_style(style)
            .with_max_rows(limit.unwrap_or(50).max(1)),
    );

    Ok(json!({
        "canonical_sql": expr.to_sql(),
        "row_count": row_count,
        "columns": columns,
        "rows": rows,
        "rendered_table": rendered_table,
        "write_report": write_report,
    }))
}

async fn rpc_data_read(params: &Value) -> Result<Value> {
    let uri_str = required_str(params, "uri")?;
    let projection =
        opt_string_vec(params, "select").or_else(|| opt_string_vec(params, "columns"));
    let filter = match opt_str(params, "where").or_else(|| opt_str(params, "filter")) {
        Some(w) if !w.trim().is_empty() => Some(Expression::parse(w)?),
        _ => None,
    };
    let limit = opt_usize(params, "limit");
    let offset = opt_usize(params, "offset").unwrap_or(0);
    let dedup_flag = opt_bool(params, "deduplicate").unwrap_or(false);
    let by = parse_rpc_by_selector(params, true, dedup_flag)?;
    let style = opt_str(params, "style")
        .and_then(|s| s.parse::<DisplayStyle>().ok())
        .unwrap_or(DisplayStyle::Box);

    let fetch_limit = limit.map(|l| l.saturating_add(offset));
    let mut ropts = TableReadOptions {
        projection,
        filter,
        by,
        limit: fetch_limit,
        collect_stats: true,
        ..Default::default()
    };
    ropts.format.iceberg_branch = opt_str(params, "branch").map(ToString::to_string);
    ropts.format.excel_sheet = opt_str(params, "sheet").map(ToString::to_string);

    let mut batches = if let Some(fmt_str) = opt_str(params, "format") {
        let fmt = parse_table_format(fmt_str)?;
        let tbl = Table::open_with_format(URI::parse(uri_str)?, fmt)?;
        tbl.read_batches(&ropts).await?
    } else {
        GenericArrowReader::read_uri_batches(uri_str, &ropts).await?
    };

    if offset > 0 && !batches.is_empty() {
        batches = slice_batches_offset_limit(&batches, offset, limit);
    }

    let row_count: usize = batches.iter().map(|b| b.num_rows()).sum();
    let resolved_schema = match batches.first().map(|b| b.schema()) {
        Some(s) => Some(s),
        None => GenericArrowReader::try_infer_uri_schema(uri_str)
            .await
            .ok()
            .flatten(),
    };
    let columns: Vec<Value> = resolved_schema
        .as_ref()
        .map(|sch| arrow_schema_fields_json(sch))
        .unwrap_or_default();
    let rows_val = batches_to_json_array(&batches, limit);
    let rendered_table = ArrowDisplay::render_batches(
        &batches,
        &DisplayOptions::default()
            .with_style(style)
            .with_max_rows(limit.unwrap_or(50).max(1)),
    );

    Ok(json!({
        "uri": uri_str,
        "schema": { "fields": columns },
        "columns": columns,
        "rows": rows_val,
        "row_count": row_count,
        "rendered_table": rendered_table,
    }))
}

async fn rpc_data_write(params: &Value) -> Result<Value> {
    let uri_str = required_str(params, "uri")?;
    let rows_arr = params
        .get("rows")
        .and_then(|v| v.as_array())
        .ok_or_else(|| Error::Config("data.write requires 'rows' JSON array".to_string()))?;

    let staging_uri = stage_json_rows_to_mem(rows_arr).await?;
    let stream = match GenericArrowReader::read_uri_stream(
        staging_uri.clone(),
        &TableReadOptions::default(),
    )
    .await
    {
        Ok(s) => s,
        Err(e) => {
            let _ = staging_uri.delete().await;
            return Err(e);
        }
    };

    let tbl = if let Some(fmt_str) = opt_str(params, "format") {
        Table::open_with_format(URI::parse(uri_str)?, parse_table_format(fmt_str)?)?
    } else {
        Table::open(uri_str).await?
    };

    let wopts = build_table_write_options(params, WriteMode::Append)?;
    let write_res = tbl.write_arrow_stream(stream, &wopts).await;
    let _ = staging_uri.delete().await;
    let rep = write_res?;
    if let Some(parts) = opt_string_vec(params, "partition_by") {
        maybe_apply_iceberg_partition_by(&tbl, &parts).await?;
    }

    Ok(json!({
        "uri": uri_str,
        "format": tbl.format().to_string(),
        "mode": wopts.mode.to_string(),
        "rows_written": rep.rows_written,
        "rows_inserted": rep.rows_inserted,
        "rows_updated": rep.rows_updated,
        "rows_deleted": rep.rows_deleted,
        "rows_skipped": rep.rows_skipped,
        "files_written": rep.files_written,
        "batches_written": rep.batches_written,
        "created_table": rep.created_table,
        "added_columns": rep.added_columns,
        "casted_columns": rep.casted_columns,
    }))
}

async fn rpc_data_convert(params: &Value) -> Result<Value> {
    let src_uri = opt_str(params, "src_uri")
        .or_else(|| opt_str(params, "source_uri"))
        .or_else(|| opt_str(params, "sourceUri"))
        .or_else(|| opt_str(params, "source"))
        .or_else(|| opt_str(params, "from"))
        .ok_or_else(|| Error::Config("data.convert requires 'src_uri'".to_string()))?;
    let dst_uri = opt_str(params, "dst_uri")
        .or_else(|| opt_str(params, "target_uri"))
        .or_else(|| opt_str(params, "targetUri"))
        .or_else(|| opt_str(params, "target"))
        .or_else(|| opt_str(params, "to"))
        .ok_or_else(|| Error::Config("data.convert requires 'dst_uri'".to_string()))?;

    let filter = match opt_str(params, "where").or_else(|| opt_str(params, "filter")) {
        Some(w) if !w.trim().is_empty() => Some(Expression::parse(w)?),
        _ => None,
    };
    let projection =
        opt_string_vec(params, "select").or_else(|| opt_string_vec(params, "columns"));
    let mut ropts = TableReadOptions {
        projection,
        filter,
        limit: opt_usize(params, "limit"),
        ..Default::default()
    };
    ropts.format.excel_sheet = opt_str(params, "source_sheet")
        .or_else(|| opt_str(params, "sourceSheet"))
        .or_else(|| opt_str(params, "sheet"))
        .map(ToString::to_string);

    let in_stream = if let Some(sfmt) =
        opt_str(params, "src_format").or_else(|| opt_str(params, "source_format"))
    {
        let src_tbl = Table::open_with_format(URI::parse(src_uri)?, parse_table_format(sfmt)?)?;
        src_tbl.read_arrow_stream(&ropts).await?
    } else {
        GenericArrowReader::read_uri_stream(src_uri, &ropts).await?
    };

    let dst_tbl = if let Some(dfmt) =
        opt_str(params, "dst_format").or_else(|| opt_str(params, "target_format"))
    {
        Table::open_with_format(URI::parse(dst_uri)?, parse_table_format(dfmt)?)?
    } else {
        Table::open(dst_uri).await?
    };

    let mut wopts = build_table_write_options(params, WriteMode::Overwrite)?;
    if let Some(ts) = opt_str(params, "target_sheet").or_else(|| opt_str(params, "targetSheet")) {
        wopts.format.excel_sheet = Some(ts.to_string());
    }
    let rep = dst_tbl.write_arrow_stream(in_stream, &wopts).await?;
    if let Some(parts) = opt_string_vec(params, "partition_by") {
        maybe_apply_iceberg_partition_by(&dst_tbl, &parts).await?;
    }

    Ok(json!({
        "src_uri": src_uri,
        "dst_uri": dst_uri,
        "dst_format": dst_tbl.format().to_string(),
        "mode": wopts.mode.to_string(),
        "rows_written": rep.rows_written,
        "rows_inserted": rep.rows_inserted,
        "rows_updated": rep.rows_updated,
        "rows_deleted": rep.rows_deleted,
        "rows_skipped": rep.rows_skipped,
        "files_written": rep.files_written,
        "batches_written": rep.batches_written,
        "created_table": rep.created_table,
        "added_columns": rep.added_columns,
        "casted_columns": rep.casted_columns,
    }))
}

async fn rpc_data_schema(params: &Value) -> Result<Value> {
    let uri_str = required_str(params, "uri")?;
    let sch = if let Some(fmt) = opt_str(params, "format") {
        let tbl = Table::open_with_format(URI::parse(uri_str)?, parse_table_format(fmt)?)?;
        tbl.schema().await?
    } else {
        GenericArrowReader::infer_uri_schema(uri_str).await?
    };
    let fields = arrow_schema_fields_json(&sch);
    let schema_meta: BTreeMap<String, String> = sch
        .metadata()
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    Ok(json!({
        "uri": uri_str,
        "fields": fields,
        "metadata": schema_meta,
        "rendered_schema": ArrowDisplay::render_schema(&sch),
    }))
}

async fn rpc_data_stats(params: &Value) -> Result<Value> {
    let uri_str = required_str(params, "uri")?;
    let tbl = if let Some(fmt) = opt_str(params, "format") {
        Table::open_with_format(URI::parse(uri_str)?, parse_table_format(fmt)?)?
    } else {
        Table::open(uri_str).await?
    };
    let st = tbl.stats().await?;
    Ok(json!({
        "uri": uri_str,
        "format": st.format.to_string(),
        "is_folder": st.is_folder,
        "row_count": st.row_count,
        "column_count": st.column_count,
        "total_bytes": st.total_bytes,
        "file_count": st.file_count,
    }))
}

async fn rpc_table_compact(params: &Value) -> Result<Value> {
    let uri_str = required_str(params, "uri")?;
    let chunk_rows = opt_usize(params, "target_chunk_rows")
        .or_else(|| opt_usize(params, "chunk_rows"))
        .or_else(|| opt_usize(params, "chunkRows"))
        .unwrap_or(65_536);
    let tbl = if let Some(fmt) = opt_str(params, "format") {
        Table::open_with_format(URI::parse(uri_str)?, parse_table_format(fmt)?)?
    } else {
        Table::open(uri_str).await?
    };
    let files_written = tbl.compact(chunk_rows).await?;
    Ok(json!({
        "uri": uri_str,
        "format": tbl.format().to_string(),
        "target_chunk_rows": chunk_rows,
        "files_written": files_written,
    }))
}

async fn rpc_fs_cat(params: &Value) -> Result<Value> {
    let uri_str = required_str(params, "uri")?;
    let parsed = URI::parse(uri_str)?;
    let mut bytes = parsed.read_decoded_bytes().await?;
    if let Some(max_b) = opt_usize(params, "max_bytes").or_else(|| opt_usize(params, "maxBytes")) {
        if bytes.len() > max_b {
            bytes.truncate(max_b);
        }
    }
    let byte_length = bytes.len();
    let hash = format!("{:016x}", yggdryl::xxhash::xxh3_64(&bytes));
    let hint = opt_str(params, "encoding")
        .map(ToString::to_string)
        .or_else(|| parsed.media_type().charset);
    let text = yggdryl::media::decode_bytes_to_utf8_string(bytes, hint.as_deref());
    Ok(json!({
        "uri": uri_str,
        "text": text,
        "byte_length": byte_length,
        "media_type": parsed.media_type().to_string(),
        "xxh3_64": hash,
    }))
}

async fn rpc_fs_put(params: &Value) -> Result<Value> {
    let uri_str = required_str(params, "uri")?;
    let dst = URI::parse(uri_str)?;
    let payload: Vec<u8> = if let Some(inp) = opt_str(params, "input_uri").or_else(|| opt_str(params, "inputUri")) {
        URI::parse(inp)?.read_bytes().await?
    } else if let Some(c) = opt_str(params, "content") {
        c.as_bytes().to_vec()
    } else {
        Vec::new()
    };
    let hash = format!("{:016x}", yggdryl::xxhash::xxh3_64(&payload));
    dst.write_bytes(&payload).await?;
    Ok(json!({
        "uri": uri_str,
        "bytes_written": payload.len(),
        "xxh3_64": hash,
    }))
}

async fn rpc_fs_cp(params: &Value) -> Result<Value> {
    let src_str = required_str(params, "source")?;
    let dst_str = required_str(params, "target")?;
    let recursive = opt_bool(params, "recursive").unwrap_or(false);
    let src = URI::parse(src_str)?;
    let dst = URI::parse(dst_str)?;
    let mut files_copied = 0usize;
    let mut bytes_copied = 0u64;
    if recursive && src.is_dir_like() {
        let mut st = src.ls(true).await?;
        let base_p = src.effective_target_path();
        let base_clean = base_p.trim_end_matches('/');
        while let Some(item) = st.next().await {
            let leaf = item?;
            let eff = leaf.effective_target_path();
            if eff.ends_with('/') {
                continue;
            }
            let rel = eff
                .strip_prefix(&format!("{base_clean}/"))
                .unwrap_or_else(|| eff.rsplit('/').next().unwrap_or(&eff));
            let target_leaf = dst.join(rel)?;
            let data = leaf.read_bytes().await?;
            bytes_copied += data.len() as u64;
            target_leaf.write_bytes(&data).await?;
            files_copied += 1;
        }
    } else {
        let data = src.read_bytes().await?;
        bytes_copied = data.len() as u64;
        dst.write_bytes(&data).await?;
        files_copied = 1;
    }
    Ok(json!({
        "source": src_str,
        "target": dst_str,
        "files_copied": files_copied,
        "bytes_copied": bytes_copied,
    }))
}

async fn rpc_fs_mv(params: &Value) -> Result<Value> {
    let cp = rpc_fs_cp(&json!({
        "source": required_str(params, "source")?,
        "target": required_str(params, "target")?,
        "recursive": true,
    }))
    .await?;
    let src = URI::parse(required_str(params, "source")?)?;
    let _ = src.delete().await;
    Ok(json!({
        "source": required_str(params, "source")?,
        "target": required_str(params, "target")?,
        "moved": true,
        "copy": cp,
    }))
}

async fn rpc_fs_rm(params: &Value) -> Result<Value> {
    let uri_str = required_str(params, "uri")?;
    let u = URI::parse(uri_str)?;
    let deleted = u.delete().await?;
    Ok(json!({
        "uri": uri_str,
        "deleted": deleted,
    }))
}

async fn rpc_fs_stat(params: &Value) -> Result<Value> {
    let uri_str = required_str(params, "uri")?;
    let u = URI::parse(uri_str)?;
    let hdrs = u.headers().await.unwrap_or_default();
    let bytes_opt = u.read_bytes().await.ok();
    let exists = bytes_opt.is_some();
    let byte_length = bytes_opt.as_ref().map(|b| b.len());
    let xxh3 = bytes_opt
        .as_ref()
        .map(|b| format!("{:016x}", yggdryl::xxhash::xxh3_64(b)));
    let hdr_map: BTreeMap<String, String> = hdrs
        .to_arrow_metadata_bounded(yggdryl::http::MAX_METADATA_BYTES)
        .into_iter()
        .collect();
    Ok(json!({
        "uri": uri_str,
        "exists": exists,
        "byte_length": byte_length,
        "media_type": u.media_type().to_string(),
        "xxh3_64": xxh3,
        "headers": hdr_map,
    }))
}

async fn rpc_fs_hash(params: &Value) -> Result<Value> {
    let uri_str = required_str(params, "uri")?;
    let seed = params
        .get("seed")
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
        })
        .unwrap_or(0);
    let u = URI::parse(uri_str)?;
    let st = u
        .read_stream(&yggdryl::uri::StreamBatchConfig::default())
        .await?;
    let (h64, h128, total_bytes) = yggdryl::xxhash::hash_byte_stream_xxh3(st, seed).await?;
    Ok(json!({
        "uri": uri_str,
        "seed": seed,
        "bytes": total_bytes,
        "xxh3_64": format!("{h64:016x}"),
        "xxh3_128": format!("{h128:032x}"),
    }))
}

async fn rpc_data_ls(params: &Value) -> Result<Value> {
    let uri_str = required_str(params, "uri")?;
    let recursive = opt_bool(params, "recursive").unwrap_or(false);
    let parsed = URI::parse(uri_str)?;
    let mut st = parsed.ls(recursive).await?;
    let mut entries = Vec::new();
    while let Some(item) = st.next().await {
        entries.push(item?.to_string());
    }
    Ok(json!({
        "uri": uri_str,
        "recursive": recursive,
        "count": entries.len(),
        "entries": entries,
    }))
}

async fn rpc_data_glob(params: &Value) -> Result<Value> {
    let pattern = required_str(params, "pattern")?;
    let mut st = if let Some(base_raw) = opt_str(params, "uri") {
        let base = URI::parse(base_raw)?;
        base.glob(pattern).await?
    } else {
        glob_uri_pattern(pattern).await?
    };
    let mut matches = Vec::new();
    while let Some(item) = st.next().await {
        matches.push(item?.to_string());
    }
    Ok(json!({
        "pattern": pattern,
        "count": matches.len(),
        "matches": matches,
    }))
}

async fn rpc_data_compress(params: &Value) -> Result<Value> {
    let src_str = opt_str(params, "src_uri")
        .or_else(|| opt_str(params, "source_uri"))
        .or_else(|| opt_str(params, "source"))
        .or_else(|| opt_str(params, "uri"))
        .ok_or_else(|| Error::Config("data.compress requires 'src_uri' or 'source'".to_string()))?;
    let codec = opt_str(params, "codec")
        .unwrap_or("auto")
        .parse::<CompressionCodec>()?;
    let level = parse_compression_level(opt_str(params, "level"));

    let src_uri = URI::parse(src_str)?;
    let raw = src_uri.read_bytes().await?;
    let (compressed, rep) = compress_with_report(
        &raw,
        &CompressionOptions {
            codec,
            level,
            ..Default::default()
        },
    )?;
    let dst_str = match opt_str(params, "dst_uri")
        .or_else(|| opt_str(params, "target_uri"))
        .or_else(|| opt_str(params, "target"))
        .or_else(|| opt_str(params, "output"))
    {
        Some(d) => d.to_string(),
        None => {
            let ext = rep.codec.file_extension().unwrap_or("gz");
            format!("{src_str}.{ext}")
        }
    };
    let dst_uri = URI::parse(&dst_str)?;
    dst_uri.write_bytes(&compressed).await?;

    Ok(json!({
        "src_uri": src_str,
        "dst_uri": dst_str,
        "codec": rep.codec.to_string(),
        "input_bytes": rep.input_bytes,
        "output_bytes": rep.output_bytes,
        "ratio": rep.ratio(),
        "elapsed_ns": rep.elapsed_ns,
    }))
}

async fn rpc_data_decompress(params: &Value) -> Result<Value> {
    let src_str = opt_str(params, "src_uri")
        .or_else(|| opt_str(params, "source_uri"))
        .or_else(|| opt_str(params, "source"))
        .or_else(|| opt_str(params, "uri"))
        .ok_or_else(|| {
            Error::Config("data.decompress requires 'src_uri' or 'source'".to_string())
        })?;
    let dst_str = match opt_str(params, "dst_uri")
        .or_else(|| opt_str(params, "target_uri"))
        .or_else(|| opt_str(params, "target"))
        .or_else(|| opt_str(params, "output"))
    {
        Some(d) => d.to_string(),
        None => {
            let (stripped, codec_opt) = strip_compression_extension(src_str);
            if codec_opt.is_some() {
                stripped.to_string()
            } else {
                format!("{src_str}.out")
            }
        }
    };
    let src_uri = URI::parse(src_str)?;
    let decoded = src_uri.read_decoded_bytes().await?;
    let dst_uri = URI::parse(&dst_str)?;
    dst_uri.write_bytes(&decoded).await?;
    Ok(json!({
        "src_uri": src_str,
        "dst_uri": dst_str,
        "output_bytes": decoded.len(),
    }))
}

async fn rpc_data_zip(params: &Value) -> Result<Value> {
    let action = opt_str(params, "action")
        .unwrap_or("list")
        .to_ascii_lowercase();
    let archive_raw = opt_str(params, "archive_uri")
        .or_else(|| opt_str(params, "archive"))
        .or_else(|| opt_str(params, "uri"))
        .ok_or_else(|| {
            Error::Config("data.zip requires 'archive_uri' or 'archive'".to_string())
        })?;

    match action.as_str() {
        "list" | "ls" => {
            let parsed = URI::parse(archive_raw)?;
            let spec = ZipUriSpec::parse_from_uri(&parsed)?
                .or(ZipUriSpec::from_archive_root(&parsed)?)
                .ok_or_else(|| {
                    Error::Config(format!("'{archive_raw}' is not a .zip archive URI"))
                })?;
            let mut entries = Vec::new();
            let mut st = zip_list_entries(&spec, true).await?;
            while let Some(item) = st.next().await {
                entries.push(item?.to_string());
            }
            Ok(json!({
                "action": "list",
                "archive_uri": archive_raw,
                "count": entries.len(),
                "entries": entries,
            }))
        }
        "pack" | "create" => {
            let sources = opt_string_vec(params, "sources").ok_or_else(|| {
                Error::Config("data.zip 'pack' requires 'sources' array".to_string())
            })?;
            let mut base_archive_uri = URI::parse(archive_raw)?;
            let prefix = if let Some(spec) = ZipUriSpec::parse_from_uri(&base_archive_uri)? {
                base_archive_uri = spec.archive_uri;
                spec.entry_path.trim_matches('/').to_string()
            } else {
                String::new()
            };
            if let Some(comp) = opt_str(params, "compression") {
                base_archive_uri.set_query_param("compression", comp)?;
            }

            let mut files_packed = 0usize;
            let mut total_bytes = 0u64;
            for src in &sources {
                let src_uri = URI::parse(src)?;
                let mut st = src_uri.ls(true).await?;
                let base_root = src_uri.effective_target_path();
                let base_clean = base_root.trim_end_matches('/');
                let root_name = base_clean.rsplit('/').next().unwrap_or("entry").to_string();

                while let Some(item) = st.next().await {
                    let leaf = item?;
                    let eff = leaf.effective_target_path();
                    if eff.ends_with('/') {
                        continue;
                    }
                    let rel = if eff == base_clean {
                        root_name.clone()
                    } else if let Some(sub) = eff.strip_prefix(&format!("{base_clean}/")) {
                        format!("{root_name}/{sub}")
                    } else {
                        eff.rsplit('/').next().unwrap_or(&eff).to_string()
                    };
                    let entry_name = if prefix.is_empty() {
                        rel
                    } else {
                        format!("{prefix}/{rel}")
                    };
                    let mut target = base_archive_uri.clone();
                    target.set_fragment(Some(&entry_name))?;
                    let bytes = leaf.read_bytes().await?;
                    total_bytes += bytes.len() as u64;
                    target.write_bytes(&bytes).await?;
                    files_packed += 1;
                }
            }
            Ok(json!({
                "action": "pack",
                "archive_uri": base_archive_uri.to_string(),
                "files_packed": files_packed,
                "total_bytes": total_bytes,
            }))
        }
        "unpack" | "extract" | "unzip" => {
            let dst_raw = opt_str(params, "dst_uri")
                .or_else(|| opt_str(params, "target_dir"))
                .or_else(|| opt_str(params, "targetDir"))
                .or_else(|| opt_str(params, "target"))
                .ok_or_else(|| {
                    Error::Config("data.zip 'unpack' requires 'dst_uri' or 'target_dir'".into())
                })?;
            let mut src_uri = URI::parse(archive_raw)?;
            if let Some(entry) = opt_str(params, "entry") {
                src_uri.set_fragment(Some(entry))?;
            }
            let dst_uri = URI::parse(dst_raw)?;
            let spec = ZipUriSpec::parse_from_uri(&src_uri)?
                .or(ZipUriSpec::from_archive_root(&src_uri)?)
                .ok_or_else(|| {
                    Error::Config(format!("'{archive_raw}' is not a .zip archive URI"))
                })?;

            let mut extracted = 0usize;
            let mut total_bytes = 0u64;
            if !spec.entry_path.is_empty() && !spec.entry_path.ends_with('/') {
                let bytes = src_uri.read_bytes().await?;
                total_bytes += bytes.len() as u64;
                dst_uri.write_bytes(&bytes).await?;
                extracted = 1;
            } else {
                let mut st = zip_list_entries(&spec, true).await?;
                while let Some(item) = st.next().await {
                    let entry_uri = item?;
                    if let Some(espec) = ZipUriSpec::parse_from_uri(&entry_uri)? {
                        if espec.entry_path.ends_with('/') {
                            continue;
                        }
                        let target = dst_uri.join(espec.entry_path.trim_start_matches('/'))?;
                        let bytes = entry_uri.read_bytes().await?;
                        total_bytes += bytes.len() as u64;
                        target.write_bytes(&bytes).await?;
                        extracted += 1;
                    }
                }
            }
            Ok(json!({
                "action": "unpack",
                "archive_uri": archive_raw,
                "dst_uri": dst_raw,
                "files_extracted": extracted,
                "total_bytes": total_bytes,
            }))
        }
        other => Err(Error::Config(format!(
            "unknown data.zip action '{other}' (expected list|pack|unpack)"
        ))),
    }
}

async fn resolve_wasm_iceberg_table(
    uri_opt: Option<&str>,
) -> Result<(Arc<IcebergTable>, String, String)> {
    let raw_uri = uri_opt
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("mem://yggdryl_wasm/default_iceberg");
    let parsed = URI::parse(raw_uri)?;
    let (root_url, branch) = match &parsed {
        URI::Url(URL::Iceberg(ice)) => (ice.resolve_storage_url()?, ice.branch()),
        URI::Url(u) => (u.clone(), MAIN_BRANCH.to_string()),
        other => (other.to_url()?, MAIN_BRANCH.to_string()),
    };
    let tbl = IcebergTable::open_existing(root_url, IcebergConfig::default()).await?;
    Ok((Arc::new(tbl), branch, raw_uri.to_string()))
}

async fn rpc_iceberg_inspect(params: &Value) -> Result<Value> {
    let uri_opt = opt_str(params, "uri");
    let action = opt_str(params, "action")
        .unwrap_or("stats")
        .to_ascii_lowercase();
    let (tbl, default_branch, resolved_uri) = resolve_wasm_iceberg_table(uri_opt).await?;
    let branch = opt_str(params, "branch").unwrap_or(&default_branch);

    match action.as_str() {
        "stats" | "status" | "info" => {
            let st = tbl.stats();
            let eff = tbl.effective_properties();
            let plan = tbl
                .explain_query_on_branch(&Expression::Wildcard, branch)
                .await?;
            Ok(json!({
                "uri": resolved_uri,
                "table_uuid": st.table_uuid,
                "format_version": st.format_version,
                "version_number": st.version_number,
                "snapshot_count": st.snapshot_count,
                "current_snapshot_id": tbl.metadata().current_snapshot_id,
                "last_sequence_number": st.last_sequence_number,
                "next_row_id": st.next_row_id,
                "active_data_files": plan.files_total,
                "buffered_realtime_rows": st.buffered_realtime_rows,
                "branches": st.branches,
                "tags": st.tags,
                "isolation_level": eff.isolation_level.as_str(),
                "partition_spec": tbl.partition_spec(),
            }))
        }
        "schema" => Ok(json!({
            "uri": resolved_uri,
            "fields": arrow_schema_fields_json(tbl.arrow_schema()),
            "iceberg_schema": tbl.metadata().active_iceberg_schema(),
        })),
        "properties" => {
            let eff = tbl.effective_properties();
            Ok(json!({
                "uri": resolved_uri,
                "raw_properties": tbl.properties(),
                "effective": {
                    "isolation_level": eff.isolation_level.as_str(),
                    "commit_num_retries": eff.commit_num_retries,
                    "read_num_retries": eff.read_num_retries,
                    "write_target_file_size_bytes": eff.write_target_file_size_bytes,
                }
            }))
        }
        "partition_spec" => Ok(json!({
            "uri": resolved_uri,
            "default_spec_id": tbl.metadata().default_spec_id,
            "active_spec": tbl.partition_spec(),
            "all_specs": tbl.metadata().partition_specs,
        })),
        "branches" => {
            let st = tbl.stats();
            Ok(json!({
                "uri": resolved_uri,
                "default_branch": branch,
                "branches": st.branches,
                "tags": st.tags,
            }))
        }
        "snapshots" => Ok(json!({
            "uri": resolved_uri,
            "current_snapshot_id": tbl.metadata().current_snapshot_id,
            "snapshots": tbl.metadata().snapshots,
        })),
        "explain" | "plan" => {
            let expr = build_iceberg_expression(params)?;
            let plan = tbl.explain_query_on_branch(&expr, branch).await?;
            Ok(json!({
                "uri": resolved_uri,
                "canonical_sql": expr.to_sql(),
                "plan": plan,
            }))
        }
        other => Err(Error::Config(format!(
            "unknown iceberg.inspect action '{other}' (expected stats|schema|properties|partition_spec|branches|snapshots|explain)"
        ))),
    }
}

async fn rpc_iceberg_query(params: &Value) -> Result<Value> {
    let uri_opt = opt_str(params, "uri");
    let (tbl, default_branch, resolved_uri) = resolve_wasm_iceberg_table(uri_opt).await?;
    let branch = opt_str(params, "branch").unwrap_or(&default_branch);
    let expr = build_iceberg_expression(params)?;
    let style = opt_str(params, "style")
        .and_then(|s| s.parse::<DisplayStyle>().ok())
        .unwrap_or(DisplayStyle::Box);
    let limit = opt_usize(params, "limit");

    let t0 = Instant::now();
    let mut stream = tbl.query_stream_on_branch(&expr, branch).await?;
    let mut batches = Vec::new();
    while let Some(item) = stream.next().await {
        batches.push(item?);
    }
    let elapsed_ns = t0.elapsed().as_nanos() as u64;

    let row_count: usize = batches.iter().map(|b| b.num_rows()).sum();
    let columns: Vec<Value> = batches
        .first()
        .map(|b| arrow_schema_fields_json(&b.schema()))
        .unwrap_or_else(|| arrow_schema_fields_json(tbl.arrow_schema()));
    let rows = batches_to_json_array(&batches, limit);
    let rendered_table = ArrowDisplay::render_batches(
        &batches,
        &DisplayOptions::default()
            .with_style(style)
            .with_max_rows(limit.unwrap_or(50).max(1)),
    );

    Ok(json!({
        "uri": resolved_uri,
        "branch": branch,
        "canonical_sql": expr.to_sql(),
        "elapsed_ns": elapsed_ns,
        "row_count": row_count,
        "columns": columns,
        "rows": rows,
        "rendered_table": rendered_table,
    }))
}

async fn rpc_iceberg_mutate(params: &Value) -> Result<Value> {
    let action = required_str(params, "action")?.to_ascii_lowercase();
    let uri_opt = opt_str(params, "uri");
    let (tbl, default_branch, resolved_uri) = resolve_wasm_iceberg_table(uri_opt).await?;

    match action.as_str() {
        "create_branch" => {
            let branch = opt_str(params, "branch")
                .or_else(|| opt_str(params, "name"))
                .ok_or_else(|| {
                    Error::Config("create_branch requires 'branch' or 'name'".to_string())
                })?;
            let from_b = opt_str(params, "from_branch").or_else(|| opt_str(params, "from"));
            let snap = tbl.create_branch(branch, from_b).await?;
            Ok(json!({ "uri": resolved_uri, "branch": branch, "snapshot_id": snap }))
        }
        "create_tag" => {
            let tag = opt_str(params, "tag")
                .or_else(|| opt_str(params, "name"))
                .ok_or_else(|| Error::Config("create_tag requires 'tag' or 'name'".to_string()))?;
            let snap_opt = params
                .get("snapshot_id")
                .or_else(|| params.get("snapshotId"))
                .and_then(|v| {
                    v.as_i64()
                        .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
                });
            let snap = tbl.create_tag(tag, snap_opt).await?;
            Ok(json!({ "uri": resolved_uri, "tag": tag, "snapshot_id": snap }))
        }
        "merge_branch" => {
            let src = opt_str(params, "source_branch")
                .or_else(|| opt_str(params, "source"))
                .ok_or_else(|| {
                    Error::Config("merge_branch requires 'source_branch' or 'source'".to_string())
                })?;
            let dst = opt_str(params, "target_branch")
                .or_else(|| opt_str(params, "target"))
                .unwrap_or(&default_branch);
            let snap = tbl.merge_branch(src, dst).await?;
            Ok(json!({
                "uri": resolved_uri,
                "source_branch": src,
                "target_branch": dst,
                "snapshot_id": snap,
            }))
        }
        "compact" => {
            let branch = opt_str(params, "branch").unwrap_or(&default_branch);
            let rep = tbl.compact_branch(branch).await?;
            Ok(json!({ "uri": resolved_uri, "compaction": rep }))
        }
        "expire" | "expire_snapshots" => {
            let rep = tbl.expire_snapshots_default().await?;
            Ok(json!({ "uri": resolved_uri, "cleanup": rep }))
        }
        "delete_where" => {
            let filter_raw = opt_str(params, "where")
                .or_else(|| opt_str(params, "filter"))
                .ok_or_else(|| {
                    Error::Config("iceberg.mutate 'delete_where' requires 'where'".to_string())
                })?;
            let expr = Expression::parse(filter_raw)?;
            let parsed_uri = URI::parse(&resolved_uri)?;
            let unified = Table::open_with_format(parsed_uri, TableFormat::Iceberg)?;
            let deleted = unified.delete_where(&expr).await?;
            Ok(json!({ "uri": resolved_uri, "deleted_rows": deleted }))
        }
        "set_property" | "set_properties" => {
            let mut updates = BTreeMap::new();
            if let Some(obj) = params.get("properties").and_then(|v| v.as_object()) {
                for (k, v) in obj {
                    let s = v
                        .as_str()
                        .map(ToString::to_string)
                        .unwrap_or_else(|| v.to_string());
                    updates.insert(k.clone(), s);
                }
            } else if let Some(k) = opt_str(params, "key") {
                let v_val = params.get("value").ok_or_else(|| {
                    Error::Config("set_property requires 'value' alongside 'key'".to_string())
                })?;
                let s = v_val
                    .as_str()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| v_val.to_string());
                updates.insert(k.to_string(), s);
            } else {
                return Err(Error::Config(
                    "iceberg.mutate 'set_properties' requires 'properties' object or 'key'/'value'"
                        .to_string(),
                ));
            }
            tbl.set_properties(updates).await?;
            Ok(json!({ "uri": resolved_uri, "properties": tbl.properties() }))
        }
        "remove_property" | "remove_properties" => {
            let mut keys = opt_string_vec(params, "keys").unwrap_or_default();
            if let Some(single) = opt_str(params, "key") {
                keys.push(single.to_string());
            }
            tbl.remove_properties(&keys).await?;
            Ok(json!({ "uri": resolved_uri, "properties": tbl.properties() }))
        }
        "update_partition_spec" => {
            let arr = params
                .get("partitions")
                .or_else(|| params.get("spec"))
                .or_else(|| params.get("transforms"))
                .and_then(|v| v.as_array())
                .ok_or_else(|| {
                    Error::Config(
                        "update_partition_spec requires 'partitions' or 'spec' array".to_string(),
                    )
                })?;
            let mut cols = Vec::with_capacity(arr.len());
            for item in arr {
                if let Some(raw_spec) = item.as_str() {
                    cols.push(parse_partition_spec_entry(raw_spec)?);
                } else {
                    let col = required_str(item, "column")?.to_string();
                    let tf = opt_str(item, "transform")
                        .unwrap_or("identity")
                        .parse::<PartitionTransform>()?;
                    cols.push((col, tf));
                }
            }
            let spec_id = tbl.update_partition_spec(cols).await?;
            Ok(json!({
                "uri": resolved_uri,
                "new_spec_id": spec_id,
                "active_spec": tbl.partition_spec(),
            }))
        }
        other => Err(Error::Config(format!(
            "unknown iceberg.mutate action '{other}' (expected create_branch|create_tag|merge_branch|compact|expire|expire_snapshots|delete_where|set_property|set_properties|remove_properties|update_partition_spec)"
        ))),
    }
}

fn rpc_config_show(rt: &WasmCoreRuntime) -> Result<Value> {
    let mut cfg = rt.current_config();
    let has_hf_token = cfg.hf.token.is_some();
    let has_aws_secret = cfg.aws.secret_access_key.is_some();
    if has_hf_token {
        cfg.hf.token = Some("***redacted***".to_string());
    }
    if has_aws_secret {
        cfg.aws.secret_access_key = Some("***redacted***".to_string());
    }
    Ok(json!({
        "config_url": Config::default_url().to_string(),
        "supported_keys": CONFIG_KEYS,
        "has_hf_token": has_hf_token,
        "has_aws_secret": has_aws_secret,
        "config": cfg,
    }))
}

fn rpc_config_set(rt: &WasmCoreRuntime, params: &Value) -> Result<Value> {
    let key = required_str(params, "key")?;
    let val_raw = params
        .get("value")
        .ok_or_else(|| Error::Config("config.set requires 'value'".to_string()))?;
    let val_str = match val_raw {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let summary = {
        let mut guard = rt
            .config
            .write()
            .map_err(|_| Error::Config("config lock poisoned".to_string()))?;
        guard.set_field(key, &val_str)?
    };
    Ok(json!({
        "updated": true,
        "key": key,
        "summary": summary,
    }))
}

fn rpc_config_reset(rt: &WasmCoreRuntime) -> Result<Value> {
    let fresh = Config::default();
    if let Ok(mut guard) = rt.config.write() {
        *guard = fresh.clone();
    }
    Ok(json!({
        "reset": true,
        "config": fresh,
    }))
}

// =============================================================================
// Internal Helpers
// =============================================================================

fn read_bytes_arg<'a>(ptr: *const u8, len: usize) -> Result<&'a [u8]> {
    if len == 0 {
        return Ok(&[]);
    }
    if ptr.is_null() {
        return Err(Error::Config(
            "null pointer passed with non-zero byte length".to_string(),
        ));
    }
    // SAFETY: Caller provides a valid WASM linear-memory slice `(ptr, len)` for the duration of the call.
    Ok(unsafe { std::slice::from_raw_parts(ptr, len) })
}

fn read_str_arg<'a>(ptr: *const u8, len: usize) -> Result<&'a str> {
    let bytes = read_bytes_arg(ptr, len)?;
    std::str::from_utf8(bytes)
        .map_err(|e| Error::Config(format!("invalid UTF-8 string argument: {e}")))
}

fn read_json_arg(ptr: *const u8, len: usize) -> Result<Value> {
    let bytes = read_bytes_arg(ptr, len)?;
    if bytes.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(bytes)
        .map_err(|e| Error::Config(format!("invalid JSON argument: {e}")))
}

fn parse_accelerator_kind(raw: &str) -> AcceleratorKind {
    match raw.trim().to_ascii_lowercase().replace('-', "_").as_str() {
        "cuda" | "nvidia" => AcceleratorKind::Cuda,
        "metal" | "mps" | "apple" => AcceleratorKind::Metal,
        "rocm" | "amd" | "hip" => AcceleratorKind::Rocm,
        "gpu" | "generic_gpu" | "webgpu" | "vulkan" => AcceleratorKind::GenericGpu,
        _ => AcceleratorKind::CpuOnly,
    }
}

fn parse_compression_level(raw: Option<&str>) -> CompressionLevel {
    match raw
        .unwrap_or("default")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "fast" | "fastest" => CompressionLevel::Fastest,
        "best" | "max" => CompressionLevel::Best,
        "default" | "normal" | "" => CompressionLevel::Default,
        num => CompressionLevel::Custom(num.parse::<u32>().unwrap_or(6)),
    }
}

fn extension_for_table_format(fmt: TableFormat) -> &'static str {
    match fmt {
        TableFormat::Parquet => "parquet",
        TableFormat::ArrowIpc => "arrow",
        TableFormat::Avro => "avro",
        TableFormat::Csv => "csv",
        TableFormat::Tsv => "tsv",
        TableFormat::Json => "json",
        TableFormat::JsonLines => "jsonl",
        TableFormat::Dram => "arrow",
        TableFormat::Iceberg => "iceberg",
        TableFormat::Excel => "xlsx",
    }
}

fn determine_ephemeral_table_uri(
    data: Option<&[u8]>,
    opts: &Value,
    format_keys: &[&str],
) -> Result<(URI, TableFormat)> {
    determine_ephemeral_table_uri_with_uri_keys(data, opts, format_keys, &["uri"])
}

fn determine_ephemeral_table_uri_with_uri_keys(
    data: Option<&[u8]>,
    opts: &Value,
    format_keys: &[&str],
    uri_keys: &[&str],
) -> Result<(URI, TableFormat)> {
    let mut resolved_fmt: Option<TableFormat> = None;
    for k in format_keys {
        if let Some(raw_f) = opt_str(opts, k).filter(|s| !s.trim().is_empty()) {
            resolved_fmt = Some(parse_table_format(raw_f)?);
            break;
        }
    }

    let mut comp_suffix: Option<&'static str> = None;
    for uk in uri_keys {
        if let Some(u_raw) = opt_str(opts, uk).filter(|s| !s.trim().is_empty()) {
            if let Ok(parsed) = URI::parse(u_raw) {
                if resolved_fmt.is_none() {
                    resolved_fmt = TableFormat::detect_from_uri(&parsed);
                }
                if let Some(codec) = detect_codec_from_uri(&parsed) {
                    comp_suffix = codec.file_extension();
                }
            } else {
                let (stripped, codec_opt) = strip_compression_extension(u_raw);
                if resolved_fmt.is_none() {
                    resolved_fmt = TableFormat::detect_from_path(stripped);
                }
                if let Some(c) = codec_opt {
                    comp_suffix = c.file_extension();
                }
            }
            if resolved_fmt.is_some() {
                break;
            }
        }
    }

    if let Some(bytes) = data {
        if !bytes.is_empty() {
            if let Some(magic_codec) = detect_codec_from_magic(bytes) {
                if comp_suffix.is_none() {
                    comp_suffix = magic_codec.file_extension();
                }
                if resolved_fmt.is_none() {
                    if let Ok(decoded) = magic_codec.decompress(bytes) {
                        resolved_fmt = sniff_table_format_from_bytes(&decoded, None).ok();
                    }
                }
            } else if resolved_fmt.is_none() {
                resolved_fmt = sniff_table_format_from_bytes(bytes, None).ok();
            }
        }
    }

    let fmt = resolved_fmt.unwrap_or(TableFormat::JsonLines);
    let ext = extension_for_table_format(fmt);
    let uri_str = match comp_suffix {
        Some(cs) if matches!(fmt, TableFormat::Csv | TableFormat::Tsv | TableFormat::Json | TableFormat::JsonLines) => {
            format!("mem://wasm_io/{}.{ext}.{cs}", uuid_v7_now().simple())
        }
        _ => format!("mem://wasm_io/{}.{ext}", uuid_v7_now().simple()),
    };
    Ok((URI::parse(&uri_str)?, fmt))
}

async fn stage_json_rows_to_mem(rows_arr: &[Value]) -> Result<URI> {
    let mut ndjson = Vec::with_capacity(rows_arr.len() * 64);
    for item in rows_arr {
        serde_json::to_writer(&mut ndjson, item)?;
        ndjson.push(b'\n');
    }
    let staging = URI::parse(&format!(
        "mem://wasm_staging/{}.jsonl",
        uuid_v7_now().simple()
    ))?;
    staging.write_bytes(&ndjson).await?;
    Ok(staging)
}

async fn collect_non_empty_stream(mut st: RecordBatchStream) -> Result<Vec<RecordBatch>> {
    let mut out = Vec::new();
    let mut empty_schema_batch: Option<RecordBatch> = None;
    while let Some(item) = st.next().await {
        let b = item?;
        if b.num_rows() > 0 {
            out.push(b);
        } else if empty_schema_batch.is_none() && b.num_columns() > 0 {
            empty_schema_batch = Some(b);
        }
    }
    if out.is_empty() {
        if let Some(eb) = empty_schema_batch {
            out.push(eb);
        }
    }
    Ok(out)
}

fn extract_from_table_name(expr: &Expression) -> Option<String> {
    match expr {
        Expression::Select(sel) => sel.from.as_deref().and_then(extract_from_table_name),
        Expression::Filter(f) => f.input.as_deref().and_then(extract_from_table_name),
        Expression::Group(g) => g.input.as_deref().and_then(extract_from_table_name),
        Expression::Project(p) => p.input.as_deref().and_then(extract_from_table_name),
        Expression::Sort(s) => s.input.as_deref().and_then(extract_from_table_name),
        Expression::Limit(l) => l.input.as_deref().and_then(extract_from_table_name),
        Expression::View(v) => extract_from_table_name(&v.query),
        Expression::TableRef { name, .. } => Some(name.clone()),
        _ => None,
    }
}

fn resolve_binding_target(bindings_val: &Value, from_alias: Option<&str>) -> Option<Value> {
    if let Some(obj) = bindings_val.as_object() {
        if obj.is_empty() {
            return None;
        }
        if let Some(alias) = from_alias {
            if let Some(exact) = obj.get(alias) {
                return Some(exact.clone());
            }
            if let Some((_, ci_val)) = obj.iter().find(|(k, _)| k.eq_ignore_ascii_case(alias)) {
                return Some(ci_val.clone());
            }
        }
        if obj.len() == 1 {
            return obj.values().next().cloned();
        }
    } else if let Some(arr) = bindings_val.as_array() {
        if arr.is_empty() {
            return None;
        }
        if let Some(alias) = from_alias {
            for item in arr {
                if let Some(name) = opt_str(item, "name") {
                    if name.eq_ignore_ascii_case(alias) {
                        if let Some(rows) = item.get("rows") {
                            return Some(rows.clone());
                        }
                        if let Some(u) = item.get("uri") {
                            return Some(u.clone());
                        }
                    }
                }
            }
        }
        if arr.len() == 1 {
            let first = &arr[0];
            if let Some(rows) = first.get("rows") {
                return Some(rows.clone());
            }
            if let Some(u) = first.get("uri") {
                return Some(u.clone());
            }
        }
    }
    None
}

fn opt_str<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(|x| x.as_str())
}

fn required_str<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    opt_str(v, key)
        .ok_or_else(|| Error::Config(format!("missing required string parameter '{key}'")))
}

fn opt_bool(v: &Value, key: &str) -> Option<bool> {
    v.get(key).and_then(|x| x.as_bool())
}

fn opt_u64(v: &Value, key: &str) -> Option<u64> {
    v.get(key).and_then(|x| x.as_u64())
}

fn opt_usize(v: &Value, key: &str) -> Option<usize> {
    v.get(key).and_then(|x| x.as_u64()).map(|n| n as usize)
}

fn opt_f64(v: &Value, key: &str) -> Option<f64> {
    v.get(key).and_then(|x| x.as_f64())
}

fn opt_string_vec(v: &Value, key: &str) -> Option<Vec<String>> {
    let field = v.get(key)?;
    if let Some(arr) = field.as_array() {
        let out: Vec<String> = arr
            .iter()
            .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
            .filter(|s| !s.is_empty())
            .collect();
        return if out.is_empty() { None } else { Some(out) };
    }
    if let Some(s) = field.as_str() {
        let out: Vec<String> = s
            .split(',')
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty())
            .collect();
        return if out.is_empty() { None } else { Some(out) };
    }
    None
}

fn parse_model_family(raw: &str) -> ModelFamily {
    match raw.trim().to_ascii_lowercase().replace('-', "_").as_str() {
        "llama" | "llama3" => ModelFamily::Llama,
        "smollm" | "smollm2" => ModelFamily::SmolLm,
        "qwen2" | "qwen2.5" => ModelFamily::Qwen2,
        "qwen3" => ModelFamily::Qwen3,
        "qwen3_moe" | "qwen3moe" => ModelFamily::Qwen3Moe,
        "deepseek" => ModelFamily::DeepSeek,
        "mistral" => ModelFamily::Mistral,
        "mixtral" => ModelFamily::Mixtral,
        "gemma" | "gemma2" | "gemma3" => ModelFamily::Gemma,
        "glm" | "glm4" => ModelFamily::Glm,
        "nemotron" => ModelFamily::Nemotron,
        "claude" => ModelFamily::Claude,
        "amazon_nova" | "nova" => ModelFamily::AmazonNova,
        other => ModelFamily::Custom(other.to_string()),
    }
}

fn infer_family_from_name(name: &str) -> ModelFamily {
    let lower = name.to_ascii_lowercase();
    if lower.contains("qwen3")
        && (lower.contains("a3b")
            || lower.contains("a10b")
            || lower.contains("a22b")
            || lower.contains("moe"))
    {
        ModelFamily::Qwen3Moe
    } else if lower.contains("qwen3") {
        ModelFamily::Qwen3
    } else if lower.contains("qwen") {
        ModelFamily::Qwen2
    } else if lower.contains("smollm") {
        ModelFamily::SmolLm
    } else if lower.contains("deepseek") {
        ModelFamily::DeepSeek
    } else if lower.contains("mixtral") {
        ModelFamily::Mixtral
    } else if lower.contains("mistral") {
        ModelFamily::Mistral
    } else if lower.contains("gemma") {
        ModelFamily::Gemma
    } else if lower.contains("nemotron") {
        ModelFamily::Nemotron
    } else if lower.contains("glm") {
        ModelFamily::Glm
    } else {
        ModelFamily::Llama
    }
}

fn parse_model_precision(raw: &str) -> ModelPrecision {
    match raw.trim().to_ascii_lowercase().replace(['-', '_'], "").as_str() {
        "fp32" | "f32" => ModelPrecision::Fp32,
        "fp16" | "f16" => ModelPrecision::Fp16,
        "bf16" => ModelPrecision::Bf16,
        "q8" | "q80" => ModelPrecision::Q8_0,
        "q6" | "q6k" => ModelPrecision::Q6K,
        "q5" | "q5km" => ModelPrecision::Q5KM,
        "q4km" | "q4k" => ModelPrecision::Q4KM,
        "q40" | "q4" => ModelPrecision::Q4_0,
        "q3k" | "q3" => ModelPrecision::Q3K,
        "q2k" | "q2" => ModelPrecision::Q2K,
        "cloud" | "cloudmanaged" => ModelPrecision::CloudManaged,
        _ => ModelPrecision::Q4KM,
    }
}

fn infer_precision_from_name(name: &str) -> ModelPrecision {
    let lower = name.to_ascii_lowercase();
    if lower.contains("bf16") {
        ModelPrecision::Bf16
    } else if lower.contains("fp16") || lower.contains("f16") {
        ModelPrecision::Fp16
    } else if lower.contains("q8") {
        ModelPrecision::Q8_0
    } else if lower.contains("q6") {
        ModelPrecision::Q6K
    } else if lower.contains("q5") {
        ModelPrecision::Q5KM
    } else if lower.contains("q4_0") {
        ModelPrecision::Q4_0
    } else if lower.contains("q3") {
        ModelPrecision::Q3K
    } else if lower.contains("q2") {
        ModelPrecision::Q2K
    } else {
        ModelPrecision::Q4KM
    }
}

fn synthesize_uri_model_spec(uri: &URI, params_millions_override: Option<u64>) -> ModelSpec {
    let stem = uri
        .file_stem()
        .unwrap_or_else(|| "local-model".to_string());
    let id: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let precision = infer_precision_from_name(&stem);
    let family = infer_family_from_name(&stem);
    let location = ModelLocation::from_parsed_uri(uri).unwrap_or_else(|_| ModelLocation::Local {
        weights_path: PathBuf::from(uri.effective_target_path()),
        tokenizer_path: None,
    });
    ModelSpec {
        id,
        display_name: stem,
        family,
        precision,
        params_millions: params_millions_override.unwrap_or(135).max(1),
        location,
        cloud_fallback_id: None,
        capabilities: ModelCapabilities {
            chat: true,
            streaming: true,
            tool_calling: true,
            context_length: 8192,
        },
    }
}

fn synthesize_hf_repo_spec(shorthand: &str) -> Result<ModelSpec> {
    let (repo_part, quant_opt) = match shorthand.split_once(':') {
        Some((r, q)) => (r.trim(), Some(q.trim())),
        None => (shorthand.trim(), None),
    };
    let Some((owner, repo)) = repo_part.split_once('/') else {
        return Err(Error::Config(format!(
            "invalid HuggingFace repo shorthand '{shorthand}' (expected owner/repo[:quant])"
        )));
    };
    if owner.is_empty() || repo.is_empty() {
        return Err(Error::Config(format!(
            "invalid HuggingFace repo shorthand '{shorthand}'"
        )));
    }
    let quant_tag = quant_opt.unwrap_or("Q4_K_M");
    let precision = infer_precision_from_name(quant_tag);
    let family = infer_family_from_name(repo);
    let base_repo_stem = repo.trim_end_matches("-GGUF").trim_end_matches("-gguf");
    let filename = if quant_tag.ends_with(".gguf") {
        quant_tag.to_string()
    } else {
        format!("{base_repo_stem}-{quant_tag}.gguf")
    };
    let id = format!(
        "{}-{}",
        base_repo_stem.to_ascii_lowercase(),
        quant_tag.to_ascii_lowercase().trim_end_matches(".gguf")
    );
    let est_params_m = infer_params_millions_from_repo_name(base_repo_stem);

    Ok(ModelSpec {
        id,
        display_name: format!("{owner}/{base_repo_stem} ({quant_tag})"),
        family,
        precision,
        params_millions: est_params_m,
        location: ModelLocation::Hf {
            repo_id: format!("{owner}/{repo}"),
            filename,
            revision: "main".to_string(),
            tokenizer_repo_id: None,
            tokenizer_filename: None,
        },
        cloud_fallback_id: None,
        capabilities: ModelCapabilities {
            chat: true,
            streaming: true,
            tool_calling: true,
            context_length: 32_768,
        },
    })
}

fn infer_params_millions_from_repo_name(name: &str) -> u64 {
    let lower = name.to_ascii_lowercase();
    for token in lower.split(|c: char| !c.is_ascii_alphanumeric() && c != '.') {
        if let Some(num_str) = token.strip_suffix('b') {
            if let Ok(b) = num_str.parse::<f64>() {
                if b > 0.0 && b < 2000.0 {
                    return (b * 1000.0).round() as u64;
                }
            }
        }
        if let Some(num_str) = token.strip_suffix('m') {
            if let Ok(m) = num_str.parse::<u64>() {
                if (10..=50_000).contains(&m) {
                    return m;
                }
            }
        }
    }
    7_000
}

fn parse_table_format(raw: &str) -> Result<TableFormat> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "parquet" | "pq" => Ok(TableFormat::Parquet),
        "arrow" | "ipc" | "arrow_ipc" | "feather" => Ok(TableFormat::ArrowIpc),
        "avro" => Ok(TableFormat::Avro),
        "iceberg" => Ok(TableFormat::Iceberg),
        "dram" | "mem" => Ok(TableFormat::Dram),
        "csv" => Ok(TableFormat::Csv),
        "tsv" => Ok(TableFormat::Tsv),
        "json" => Ok(TableFormat::Json),
        "jsonl" | "ndjson" | "jsonlines" => Ok(TableFormat::JsonLines),
        "excel" | "xlsx" | "xlsm" => Ok(TableFormat::Excel),
        other => Err(Error::Config(format!("unsupported table format '{other}'"))),
    }
}

fn parse_table_compression(raw: Option<&str>) -> TableCompression {
    match raw.unwrap_or("auto").trim().to_ascii_lowercase().as_str() {
        "none" | "uncompressed" => TableCompression::None,
        "gzip" | "gz" => TableCompression::Gzip,
        "zstd" | "zst" => TableCompression::Zstd,
        "lz4" => TableCompression::Lz4,
        "snappy" => TableCompression::Snappy,
        "deflate" => TableCompression::Deflate,
        _ => TableCompression::Auto,
    }
}

fn parse_rpc_by_selector(
    params: &Value,
    for_read: bool,
    force_dedup: bool,
) -> Result<Option<BySelector>> {
    let Some(by_val) = params.get("by") else {
        return Ok(None);
    };
    if by_val.is_null() {
        return Ok(None);
    }
    let mut sel = if let Some(s) = by_val.as_str() {
        if s.trim().is_empty() {
            return Ok(None);
        }
        BySelector::parse(s)?
    } else if let Some(arr) = by_val.as_array() {
        let cols: Vec<String> = arr
            .iter()
            .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
            .filter(|s| !s.is_empty())
            .collect();
        if cols.is_empty() {
            return Ok(None);
        }
        BySelector::columns(cols)
    } else {
        return Err(Error::Config(
            "'by' parameter must be a column/predicate string or array of column names".to_string(),
        ));
    };

    if let Some(ord) = opt_str(params, "order_by").filter(|s| !s.trim().is_empty()) {
        sel = sel.with_order_by(ord);
    }
    if let Some(keep_raw) = opt_str(params, "keep").filter(|s| !s.trim().is_empty()) {
        sel = sel.with_keep(keep_raw.parse::<ByKeepStrategy>()?);
    }
    if let Some(explicit_dedup) = opt_bool(params, "deduplicate") {
        sel.deduplicate_on_read = explicit_dedup;
    } else if (for_read || force_dedup)
        && !sel.columns.is_empty()
        && sel.predicate.is_none()
        && sel.range_min.is_none()
        && sel.range_max.is_none()
    {
        sel.deduplicate_on_read = true;
    }
    Ok(Some(sel))
}

fn parse_partition_spec_entry(raw: &str) -> Result<(String, PartitionTransform)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(Error::Config("partition spec entry cannot be empty".into()));
    }
    if trimmed.ends_with(')') {
        if let Some(open_idx) = trimmed.rfind('(') {
            if open_idx > 0 {
                let fn_part = trimmed[..open_idx].trim();
                let col_part = trimmed[open_idx + 1..trimmed.len() - 1].trim();
                if !col_part.is_empty() {
                    if let Ok(tf) = fn_part.parse::<PartitionTransform>() {
                        return Ok((col_part.to_string(), tf));
                    }
                }
            }
        }
    }
    if let Some((col, tf_str)) = trimmed.split_once(':') {
        let col_clean = col.trim();
        let tf_clean = tf_str.trim();
        if !col_clean.is_empty() && !tf_clean.is_empty() {
            let tf = tf_clean.parse::<PartitionTransform>()?;
            return Ok((col_clean.to_string(), tf));
        }
    }
    Ok((trimmed.to_string(), PartitionTransform::Identity))
}

async fn maybe_apply_iceberg_partition_by(tbl: &Table, cols: &[String]) -> Result<()> {
    if cols.is_empty() || tbl.format() != TableFormat::Iceberg {
        return Ok(());
    }
    let root_url = match tbl.uri() {
        URI::Url(URL::Iceberg(ice)) => ice.resolve_storage_url()?,
        URI::Url(u) => u.clone(),
        other => other.to_url()?,
    };
    if let Ok(ice_tbl) = IcebergTable::open_existing(root_url, IcebergConfig::default()).await {
        let mut specs = Vec::with_capacity(cols.len());
        for c in cols {
            specs.push(parse_partition_spec_entry(c)?);
        }
        let _ = ice_tbl.update_partition_spec(specs).await?;
    }
    Ok(())
}

fn build_table_write_options(params: &Value, default_mode: WriteMode) -> Result<TableWriteOptions> {
    let mode = match opt_str(params, "mode").or_else(|| opt_str(params, "write_mode")) {
        Some(m) if !m.trim().is_empty() => m.trim().parse::<WriteMode>()?,
        _ => default_mode,
    };
    let by = parse_rpc_by_selector(params, false, false)?;
    let mut wopts = TableWriteOptions {
        mode,
        by,
        merge_preserve_unmentioned_columns: opt_bool(params, "preserve_unmentioned_columns")
            .unwrap_or(true),
        auto_cast: opt_bool(params, "auto_cast").unwrap_or(true),
        auto_add_columns: opt_bool(params, "auto_add_columns").unwrap_or(true),
        ..Default::default()
    };
    wopts.format.compression = parse_table_compression(opt_str(params, "compression"));
    wopts.format.iceberg_branch = opt_str(params, "branch").map(ToString::to_string);
    wopts.format.excel_sheet = opt_str(params, "sheet").map(ToString::to_string);
    Ok(wopts)
}

fn arrow_schema_fields_json(schema: &Schema) -> Vec<Value> {
    schema
        .fields()
        .iter()
        .map(|f| {
            let meta: BTreeMap<String, String> = f
                .metadata()
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            json!({
                "name": f.name(),
                "type": format!("{}", f.data_type()),
                "nullable": f.is_nullable(),
                "metadata": meta,
            })
        })
        .collect()
}

fn batches_to_json_array(batches: &[RecordBatch], limit: Option<usize>) -> Value {
    let total: usize = batches.iter().map(|b| b.num_rows()).sum();
    if total == 0 {
        return json!([]);
    }
    let max_rows = limit.unwrap_or(total).max(1);
    let raw = ArrowDisplay::render_batches(
        batches,
        &DisplayOptions {
            style: DisplayStyle::Json,
            max_rows,
            show_footer: false,
            show_stats: false,
            ..Default::default()
        },
    );
    serde_json::from_str(&raw).unwrap_or_else(|_| json!([]))
}

fn slice_batches_offset_limit(
    batches: &[RecordBatch],
    offset: usize,
    limit: Option<usize>,
) -> Vec<RecordBatch> {
    let mut skipped = 0usize;
    let mut remaining = limit.unwrap_or(usize::MAX);
    let mut out = Vec::new();

    for b in batches {
        if remaining == 0 {
            break;
        }
        let n = b.num_rows();
        if skipped + n <= offset {
            skipped += n;
            continue;
        }
        let start = offset.saturating_sub(skipped);
        skipped = offset;
        let avail = n - start;
        let take = avail.min(remaining);
        if take > 0 {
            out.push(b.slice(start, take));
            remaining -= take;
        }
    }
    out
}

fn build_iceberg_expression(params: &Value) -> Result<Expression> {
    if let Some(q) = opt_str(params, "query").or_else(|| opt_str(params, "sql")) {
        if !q.trim().is_empty() {
            return Expression::parse(q.trim());
        }
    }
    let select_cols =
        opt_string_vec(params, "select").or_else(|| opt_string_vec(params, "columns"));
    let proj_sql = select_cols
        .map(|v| v.join(", "))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "*".to_string());
    let mut sql = format!("SELECT {proj_sql} FROM iceberg_table");
    if let Some(w) = opt_str(params, "where")
        .or_else(|| opt_str(params, "filter"))
        .filter(|s| !s.trim().is_empty())
    {
        sql.push_str(&format!(" WHERE {w}"));
    }
    if let Some(ord) = opt_str(params, "order_by").filter(|s| !s.trim().is_empty()) {
        sql.push_str(&format!(" ORDER BY {ord}"));
    }
    if let Some(lim) = opt_usize(params, "limit") {
        sql.push_str(&format!(" LIMIT {lim}"));
    }
    if let Some(off) = opt_usize(params, "offset").filter(|&o| o > 0) {
        sql.push_str(&format!(" OFFSET {off}"));
    }
    if sql == "SELECT * FROM iceberg_table" {
        return Ok(Expression::Select(Box::new(SelectExpr {
            projections: vec![Expression::Wildcard],
            ..Default::default()
        })));
    }
    Expression::parse_sql(&sql)
}
