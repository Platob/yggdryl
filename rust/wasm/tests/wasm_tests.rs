//! Integration tests for `yggdryl-wasm` covering the WebAssembly C-ABI, host hardware
//! injection, 3-tier `MemoryLedger` admission, zero-copy binary `Table` I/O across formats and
//! all write modes + `BySelector`, SQL `Expression` evaluation, Apache Iceberg v3 over `mem://`,
//! `gzip`/`deflate`/`lz4` compression & `.zip#entry`, `uri.inspect`, GGUF/Safetensors binary
//! header inspection, and `uuid.v7` + `time.now_ns`.

use serde_json::{Value, json};
use yggdryl_wasm::{
    dispatch_wasm_rpc, yggdryl_wasm_abi_version, yggdryl_wasm_alloc, yggdryl_wasm_bytes_len,
    yggdryl_wasm_bytes_ptr, yggdryl_wasm_clear_buffers, yggdryl_wasm_compress_bytes,
    yggdryl_wasm_configure_host, yggdryl_wasm_convert_table_bytes, yggdryl_wasm_dealloc,
    yggdryl_wasm_decompress_bytes, yggdryl_wasm_inspect_model_header,
    yggdryl_wasm_read_table_bytes, yggdryl_wasm_result_is_err, yggdryl_wasm_result_len,
    yggdryl_wasm_result_ptr, yggdryl_wasm_rpc, yggdryl_wasm_schema_table_bytes,
    yggdryl_wasm_stats_table_bytes, yggdryl_wasm_write_table_bytes,
};

struct AbiAlloc {
    ptr: *mut u8,
    len: usize,
}

impl AbiAlloc {
    fn from_bytes(data: &[u8]) -> Self {
        let len = data.len();
        let ptr = yggdryl_wasm_alloc(len);
        assert!(!ptr.is_null());
        if len > 0 {
            unsafe {
                std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, len);
            }
        }
        Self { ptr, len }
    }

    fn from_json(val: &Value) -> Self {
        let bytes = serde_json::to_vec(val).expect("valid JSON");
        Self::from_bytes(&bytes)
    }

    fn from_str(s: &str) -> Self {
        Self::from_bytes(s.as_bytes())
    }
}

impl Drop for AbiAlloc {
    fn drop(&mut self) {
        yggdryl_wasm_dealloc(self.ptr, self.len);
    }
}

fn read_abi_result_json() -> Value {
    let ptr = yggdryl_wasm_result_ptr();
    let len = yggdryl_wasm_result_len();
    let slice = if len == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(ptr, len) }
    };
    serde_json::from_slice(slice).expect("ABI result buffer must contain valid JSON")
}

fn read_abi_output_bytes() -> Vec<u8> {
    let ptr = yggdryl_wasm_bytes_ptr();
    let len = yggdryl_wasm_bytes_len();
    if len == 0 {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(ptr, len) }.to_vec()
    }
}

fn call_abi_rpc(method: &str, params: &Value) -> Value {
    let m = AbiAlloc::from_str(method);
    let p = AbiAlloc::from_json(params);
    let code = yggdryl_wasm_rpc(m.ptr, m.len, p.ptr, p.len);
    let res = read_abi_result_json();
    assert_eq!(
        code, 0,
        "expected yggdryl_wasm_rpc({method}) to succeed, got error: {res}"
    );
    assert_eq!(yggdryl_wasm_result_is_err(), 0);
    res
}

#[test]
fn test_host_hardware_models_limits_and_ledger_c_abi() {
    assert_eq!(yggdryl_wasm_abi_version(), 1);

    const GIB: u64 = 1024 * 1024 * 1024;
    let host_cfg = AbiAlloc::from_json(&json!({
        "os": "darwin",
        "arch": "arm64",
        "cpu_brand": "Apple M3 Max (Injected via WASM Host)",
        "physical_cores": 14,
        "logical_cores": 14,
        "total_memory_bytes": 64 * GIB,
        "available_memory_bytes": 48 * GIB,
        "accelerator": "metal",
        "gpu_vram_bytes": 48 * GIB,
        "disk_name": "apple-nvme0",
        "disk_mount": "/",
        "disk_total_bytes": 1024 * GIB,
        "disk_available_bytes": 600 * GIB,
        "disk_bandwidth_bytes_per_sec": 6_500_000_000u64
    }));

    let rc = yggdryl_wasm_configure_host(host_cfg.ptr, host_cfg.len);
    assert_eq!(rc, 0);
    let configured = read_abi_result_json();
    assert_eq!(configured["ok"], true);
    assert_eq!(configured["topology"]["is_unified_memory"], true);

    // hardware.show & system.status
    let hw = call_abi_rpc("hardware.show", &json!({}));
    assert_eq!(
        hw["profile"]["cpu_brand"],
        "Apple M3 Max (Injected via WASM Host)"
    );
    assert_eq!(hw["profile"]["physical_cores"], 14);
    assert_eq!(hw["topology"]["is_unified_memory"], true);

    let sys = call_abi_rpc("system.status", &json!({}));
    assert_eq!(sys["status"], "ok");
    assert_eq!(sys["abi_version"], 1);

    // models.recommend & models.show & models.register & models.hide/unhide
    let rec = call_abi_rpc("models.recommend", &json!({ "limit": 5 }));
    assert!(rec["count"].as_u64().unwrap_or(0) >= 1);
    assert!(rec["recommendations"].as_array().is_some());

    let shown = call_abi_rpc("models.show", &json!({ "model": "smollm2-135m-q4" }));
    assert_eq!(shown["model"]["id"], "smollm2-135m-q4");
    assert!(shown["plan"]["estimated_decode_tok_per_sec"].as_f64().unwrap_or(0.0) > 0.0);

    let fams = call_abi_rpc("models.families", &json!({}));
    assert!(fams["count"].as_u64().unwrap_or(0) >= 10);

    let reg = call_abi_rpc(
        "models.register",
        &json!({
            "id": "wasm-custom-q4",
            "source_uri": "hf://HuggingFaceTB/SmolLM2-135M-Instruct-GGUF/smollm2-135m-instruct-q4_k_m.gguf",
            "family": "smollm",
            "precision": "q4km",
            "params_millions": 135,
            "context_length": 8192
        }),
    );
    assert_eq!(reg["registered"], true);

    let hidden = call_abi_rpc("models.hide", &json!({ "model": "wasm-custom-q4" }));
    assert_eq!(hidden["hidden"], true);
    let unhidden = call_abi_rpc("models.unhide", &json!({ "model": "wasm-custom-q4" }));
    assert_eq!(unhidden["hidden"], false);

    // memory.limits.set & reset
    let lim_set = call_abi_rpc(
        "memory.limits.set",
        &json!({ "ram_max_bytes": 16 * GIB }),
    );
    assert_eq!(lim_set["limits"]["ram_max_bytes"], 16 * GIB);

    let lim_reset = call_abi_rpc("memory.limits.reset", &json!({}));
    assert!(lim_reset["limits"]["ram_max_bytes"].is_null());

    // engine.admit & engine.ledger
    let admitted = call_abi_rpc(
        "engine.admit",
        &json!({
            "model": "smollm2-135m-q4",
            "prompt_tokens": 512,
            "max_tokens": 256
        }),
    );
    assert_eq!(admitted["model"], "smollm2-135m-q4");
    assert!(
        admitted["reservation"]["committed_bytes"]
            .as_u64()
            .unwrap_or(0)
            > 0
    );

    let ledger = call_abi_rpc("engine.ledger", &json!({}));
    assert!(
        !ledger["entries"]
            .as_array()
            .expect("ledger entries array")
            .is_empty()
    );
    let _ = call_abi_rpc("engine.release", &json!({ "model": "smollm2-135m-q4" }));

    // Reset injected host hardware override cleanly
    let reset_cfg = AbiAlloc::from_json(&json!({ "reset": true }));
    assert_eq!(
        yggdryl_wasm_configure_host(reset_cfg.ptr, reset_cfg.len),
        0
    );
    yggdryl_wasm_clear_buffers();
    assert_eq!(yggdryl_wasm_result_len(), 0);
    assert_eq!(yggdryl_wasm_bytes_len(), 0);
}

#[test]
fn test_zero_copy_binary_table_io_all_formats_and_write_modes() {
    let seed_rows = json!([
        { "id": 1, "name": "alpha", "v": 10 },
        { "id": 2, "name": "beta",  "v": 20 },
        { "id": 3, "name": "gamma", "v": 30 }
    ]);

    // 1. Round-trip across Parquet, Arrow IPC, CSV, JSONL, and Avro
    for fmt in ["parquet", "arrow", "csv", "jsonl", "avro"] {
        let opts = AbiAlloc::from_json(&json!({
            "format": fmt,
            "mode": "overwrite",
            "rows": seed_rows
        }));
        let code = yggdryl_wasm_write_table_bytes(std::ptr::null(), 0, opts.ptr, opts.len);
        assert_eq!(code, 0, "write_table_bytes failed for {fmt}: {}", read_abi_result_json());
        let write_rep = read_abi_result_json();
        let encoded = read_abi_output_bytes();
        assert!(!encoded.is_empty(), "{fmt} output bytes should be non-empty");
        assert_eq!(write_rep["rows_written"], 3);

        // Schema & Stats from raw bytes
        let raw_buf = AbiAlloc::from_bytes(&encoded);
        let fmt_opts = AbiAlloc::from_json(&json!({ "format": fmt }));
        assert_eq!(
            yggdryl_wasm_schema_table_bytes(raw_buf.ptr, raw_buf.len, fmt_opts.ptr, fmt_opts.len),
            0
        );
        let sch = read_abi_result_json();
        assert_eq!(sch["fields"].as_array().unwrap().len(), 3);

        assert_eq!(
            yggdryl_wasm_stats_table_bytes(raw_buf.ptr, raw_buf.len, fmt_opts.ptr, fmt_opts.len),
            0
        );
        let st = read_abi_result_json();
        assert_eq!(st["total_bytes"].as_u64().unwrap(), encoded.len() as u64);

        // Filtered read from raw bytes
        let read_opts = AbiAlloc::from_json(&json!({
            "format": fmt,
            "where": "v >= 20",
            "select": ["id", "name"]
        }));
        assert_eq!(
            yggdryl_wasm_read_table_bytes(raw_buf.ptr, raw_buf.len, read_opts.ptr, read_opts.len),
            0
        );
        let read_res = read_abi_result_json();
        assert_eq!(read_res["row_count"], 2, "filtered read mismatch for {fmt}");
    }

    // 2. WriteModes on Parquet bytes: append -> append-by -> merge-by (--by id --order-by v --keep last) -> overwrite-range
    let init_opts = AbiAlloc::from_json(&json!({
        "format": "parquet",
        "mode": "overwrite",
        "rows": [
            { "id": 1, "name": "a_v1", "v": 1 },
            { "id": 2, "name": "b_v1", "v": 1 }
        ]
    }));
    assert_eq!(
        yggdryl_wasm_write_table_bytes(std::ptr::null(), 0, init_opts.ptr, init_opts.len),
        0
    );
    let mut pq_bytes = read_abi_output_bytes();

    // `append`: add id=3
    {
        let ex = AbiAlloc::from_bytes(&pq_bytes);
        let opts = AbiAlloc::from_json(&json!({
            "format": "parquet",
            "mode": "append",
            "rows": [{ "id": 3, "name": "c_v1", "v": 1 }]
        }));
        assert_eq!(
            yggdryl_wasm_write_table_bytes(ex.ptr, ex.len, opts.ptr, opts.len),
            0
        );
        pq_bytes = read_abi_output_bytes();
    }

    // `append-by` (`by: "id"`): id=2 skipped, id=4 inserted
    {
        let ex = AbiAlloc::from_bytes(&pq_bytes);
        let opts = AbiAlloc::from_json(&json!({
            "format": "parquet",
            "mode": "append-by",
            "by": "id",
            "rows": [
                { "id": 2, "name": "b_dup_ignored", "v": 99 },
                { "id": 4, "name": "d_v1", "v": 1 }
            ]
        }));
        assert_eq!(
            yggdryl_wasm_write_table_bytes(ex.ptr, ex.len, opts.ptr, opts.len),
            0
        );
        let rep = read_abi_result_json();
        assert_eq!(rep["rows_inserted"], 1);
        assert_eq!(rep["rows_skipped"], 1);
        pq_bytes = read_abi_output_bytes();
    }

    // `merge-by` (`by: "id", order_by: "v", keep: "last"`): duplicate id=2 within incoming + existing updates cleanly to v=50
    {
        let ex = AbiAlloc::from_bytes(&pq_bytes);
        let opts = AbiAlloc::from_json(&json!({
            "format": "parquet",
            "mode": "merge-by",
            "by": "id",
            "order_by": "v",
            "keep": "last",
            "rows": [
                { "id": 2, "name": "b_v10", "v": 10 },
                { "id": 2, "name": "b_v50", "v": 50 },
                { "id": 5, "name": "e_v5",  "v": 5 }
            ]
        }));
        assert_eq!(
            yggdryl_wasm_write_table_bytes(ex.ptr, ex.len, opts.ptr, opts.len),
            0
        );
        pq_bytes = read_abi_output_bytes();
    }

    // `overwrite-range` (`by: "id"`): replace range [3..=4] with single updated id=3
    {
        let ex = AbiAlloc::from_bytes(&pq_bytes);
        let opts = AbiAlloc::from_json(&json!({
            "format": "parquet",
            "mode": "overwrite-range",
            "by": "id",
            "rows": [
                { "id": 3, "name": "c_replaced", "v": 33 }
            ]
        }));
        assert_eq!(
            yggdryl_wasm_write_table_bytes(ex.ptr, ex.len, opts.ptr, opts.len),
            0
        );
        pq_bytes = read_abi_output_bytes();
    }

    // Convert Parquet -> Arrow IPC and verify final merged state (ids 1, 2(v=50), 3(v=33), 5)
    let src_pq = AbiAlloc::from_bytes(&pq_bytes);
    let conv_opts = AbiAlloc::from_json(&json!({
        "src_format": "parquet",
        "dst_format": "arrow"
    }));
    assert_eq!(
        yggdryl_wasm_convert_table_bytes(
            src_pq.ptr,
            src_pq.len,
            std::ptr::null(),
            0,
            conv_opts.ptr,
            conv_opts.len
        ),
        0
    );
    let arrow_bytes = read_abi_output_bytes();
    let arrow_alloc = AbiAlloc::from_bytes(&arrow_bytes);
    let empty_opts = AbiAlloc::from_json(&json!({ "format": "arrow" }));
    assert_eq!(
        yggdryl_wasm_read_table_bytes(
            arrow_alloc.ptr,
            arrow_alloc.len,
            empty_opts.ptr,
            empty_opts.len
        ),
        0
    );
    let final_read = read_abi_result_json();
    let rows = final_read["rows"].as_array().unwrap();
    let row2 = rows.iter().find(|r| r["id"] == 2).expect("id=2 present");
    assert_eq!(row2["name"], "b_v50");
    assert_eq!(row2["v"], 50);

    // 3. Read-side `BySelector` deduplication on raw JSONL bytes
    let dup_jsonl = br#"{"id":1,"v":10,"tag":"old"}
{"id":1,"v":99,"tag":"latest"}
{"id":2,"v":5,"tag":"only"}
"#;
    let dup_buf = AbiAlloc::from_bytes(dup_jsonl);
    let dedup_opts = AbiAlloc::from_json(&json!({
        "format": "jsonl",
        "by": "id",
        "order_by": "v",
        "keep": "last",
        "deduplicate": true
    }));
    assert_eq!(
        yggdryl_wasm_read_table_bytes(dup_buf.ptr, dup_buf.len, dedup_opts.ptr, dedup_opts.len),
        0
    );
    let dedup_res = read_abi_result_json();
    assert_eq!(dedup_res["row_count"], 2);
    let dedup_rows = dedup_res["rows"].as_array().unwrap();
    let r1 = dedup_rows.iter().find(|r| r["id"] == 1).unwrap();
    assert_eq!(r1["tag"], "latest");
    assert_eq!(r1["v"], 99);
}

#[test]
fn test_sql_expression_eval_and_iceberg_v3_over_mem() {
    // 1. expr.parse & expr.eval over inline JSON rows
    let parsed = dispatch_wasm_rpc(
        "expr.parse",
        json!({ "sql": "SELECT dept, COUNT(*) AS cnt FROM staff WHERE score >= 80 GROUP BY dept" }),
    )
    .expect("expr.parse ok");
    assert!(
        parsed["canonical_sql"]
            .as_str()
            .unwrap()
            .contains("SELECT")
    );

    let eval_res = dispatch_wasm_rpc(
        "expr.eval",
        json!({
            "sql": "SELECT name, score FROM staff WHERE score >= 85 ORDER BY score DESC",
            "rows": [
                { "name": "Ada",   "score": 98 },
                { "name": "Bob",   "score": 72 },
                { "name": "Grace", "score": 91 }
            ]
        }),
    )
    .expect("expr.eval over rows ok");
    assert_eq!(eval_res["row_count"], 2);
    assert_eq!(eval_res["rows"][0]["name"], "Ada");
    assert_eq!(eval_res["rows"][1]["name"], "Grace");

    // 2. sql.query over `mem://` table + `bindings` alias map
    let mem_pq = "mem://wasm_tests/orders.parquet";
    dispatch_wasm_rpc(
        "data.write",
        json!({
            "uri": mem_pq,
            "mode": "overwrite",
            "rows": [
                { "order_id": 101, "region": "EU", "amount": 250 },
                { "order_id": 102, "region": "US", "amount": 400 },
                { "order_id": 103, "region": "EU", "amount": 350 }
            ]
        }),
    )
    .expect("data.write mem:// parquet ok");

    let sql_res = dispatch_wasm_rpc(
        "sql.query",
        json!({
            "query": "SELECT order_id, amount FROM orders WHERE region = 'EU' ORDER BY amount DESC",
            "bindings": {
                "orders": mem_pq
            }
        }),
    )
    .expect("sql.query with bindings ok");
    assert_eq!(sql_res["row_count"], 2);
    assert_eq!(sql_res["rows"][0]["order_id"], 103);
    assert_eq!(sql_res["rows"][1]["order_id"], 101);

    // 3. Apache Iceberg v3 over `mem://` (`data.write` format `iceberg`, `iceberg.create_branch`, `iceberg.query`)
    let ice_uri = "mem://wasm_tests/events_iceberg";
    let ice_write = dispatch_wasm_rpc(
        "data.write",
        json!({
            "uri": ice_uri,
            "format": "iceberg",
            "mode": "overwrite",
            "rows": [
                { "id": 1, "kind": "click",    "latency_ms": 12 },
                { "id": 2, "kind": "purchase", "latency_ms": 45 }
            ]
        }),
    )
    .expect("Iceberg v3 write on mem:// ok");
    assert_eq!(ice_write["format"], "iceberg");
    assert_eq!(ice_write["rows_written"], 2);

    let stats = dispatch_wasm_rpc("iceberg.stats", json!({ "uri": ice_uri }))
        .expect("iceberg.stats ok");
    assert_eq!(stats["format_version"], 3);

    let branch_created = dispatch_wasm_rpc(
        "iceberg.create_branch",
        json!({
            "uri": ice_uri,
            "branch": "experiment"
        }),
    )
    .expect("iceberg.create_branch ok");
    assert_eq!(branch_created["branch"], "experiment");

    // Append a row only onto the `experiment` branch
    dispatch_wasm_rpc(
        "data.write",
        json!({
            "uri": ice_uri,
            "format": "iceberg",
            "branch": "experiment",
            "mode": "append",
            "rows": [
                { "id": 3, "kind": "purchase", "latency_ms": 19 }
            ]
        }),
    )
    .expect("append to experiment branch ok");

    let main_q = dispatch_wasm_rpc(
        "iceberg.query",
        json!({
            "uri": ice_uri,
            "branch": "main",
            "where": "kind = 'purchase'"
        }),
    )
    .expect("iceberg.query main ok");
    assert_eq!(main_q["row_count"], 1);

    let exp_q = dispatch_wasm_rpc(
        "iceberg.query",
        json!({
            "uri": ice_uri,
            "branch": "experiment",
            "where": "kind = 'purchase'",
            "order_by": "id ASC"
        }),
    )
    .expect("iceberg.query experiment ok");
    assert_eq!(exp_q["row_count"], 2);
}

#[test]
fn test_compression_zip_uri_inspect_model_headers_and_uuid_time() {
    // 1. Compression (`gzip`, `deflate`, `lz4`) binary C-ABI round-trips
    let payload: Vec<u8> = b"yggdryl-wasm zero-copy arrow & iceberg columnar engine! ".repeat(64);
    let raw_alloc = AbiAlloc::from_bytes(&payload);

    for codec in ["gzip", "deflate", "lz4"] {
        let copts = AbiAlloc::from_json(&json!({ "codec": codec }));
        assert_eq!(
            yggdryl_wasm_compress_bytes(raw_alloc.ptr, raw_alloc.len, copts.ptr, copts.len),
            0
        );
        let crep = read_abi_result_json();
        let compressed = read_abi_output_bytes();
        assert_eq!(crep["codec"], codec);
        assert!(compressed.len() < payload.len());

        let comp_alloc = AbiAlloc::from_bytes(&compressed);
        let decode_codec = if codec == "deflate" { "deflate" } else { "auto" };
        let dopts = AbiAlloc::from_json(&json!({ "codec": decode_codec }));
        assert_eq!(
            yggdryl_wasm_decompress_bytes(
                comp_alloc.ptr,
                comp_alloc.len,
                dopts.ptr,
                dopts.len
            ),
            0
        );
        let decoded = read_abi_output_bytes();
        assert_eq!(decoded, payload, "round-trip mismatch for codec {codec}");
    }

    // 2. `.zip#entry` virtual archive read/write on `mem://` + `uri.inspect` (ARN & `.zip#entry`)
    dispatch_wasm_rpc(
        "data.write",
        json!({
            "uri": "mem://wasm_zip/bundle.zip#datasets/metrics.csv",
            "mode": "overwrite",
            "rows": [
                { "step": 1, "loss": 1.25 },
                { "step": 2, "loss": 0.75 }
            ]
        }),
    )
    .expect("write into mem:// .zip#entry ok");

    let zip_read = dispatch_wasm_rpc(
        "data.read",
        json!({ "uri": "mem://wasm_zip/bundle.zip#datasets/metrics.csv" }),
    )
    .expect("read from mem:// .zip#entry ok");
    assert_eq!(zip_read["row_count"], 2);

    let arn_info = dispatch_wasm_rpc(
        "uri.inspect",
        json!({ "uri": "arn:aws:s3:::yggdryl-lake/warehouse/sales.parquet" }),
    )
    .expect("uri.inspect ARN ok");
    assert_eq!(arn_info["is_arn"], true);
    assert_eq!(arn_info["is_urn"], true);
    assert_eq!(arn_info["table_format"], "parquet");
    assert_eq!(
        arn_info["media_type"]["essence"],
        "application/vnd.apache.parquet"
    );

    let zip_info = dispatch_wasm_rpc(
        "uri.inspect",
        json!({ "uri": "mem://wasm_zip/bundle.zip?compression=deflate#datasets/events.jsonl.gz" }),
    )
    .expect("uri.inspect .zip#entry ok");
    assert_eq!(zip_info["is_url"], true);
    assert_eq!(zip_info["fragment"], "datasets/events.jsonl.gz");
    assert_eq!(zip_info["query"]["compression"], "deflate");
    assert_eq!(zip_info["table_format"], "jsonlines");
    assert_eq!(zip_info["compression_codec"], "deflate");
    assert_eq!(
        zip_info["media_type"]["compressions"],
        json!(["application/zip", "application/gzip"])
    );

    // 3. GGUF v3 & Safetensors binary header inspection via C-ABI
    let gguf_bytes = build_minimal_gguf_v3_bytes();
    let gguf_alloc = AbiAlloc::from_bytes(&gguf_bytes);
    assert_eq!(
        yggdryl_wasm_inspect_model_header(gguf_alloc.ptr, gguf_alloc.len, std::ptr::null(), 0),
        0
    );
    let gguf_res = read_abi_result_json();
    assert_eq!(gguf_res["format"], "gguf");
    assert_eq!(gguf_res["header"]["architecture"], "llama");
    assert_eq!(gguf_res["header"]["block_count"], 12);
    assert_eq!(gguf_res["header"]["context_length"], 4096);
    assert_eq!(gguf_res["header"]["tensor_count"], 1);
    assert_eq!(gguf_res["header"]["total_elements"], 64 * 128);

    let st_bytes = build_minimal_safetensors_bytes();
    let st_alloc = AbiAlloc::from_bytes(&st_bytes);
    assert_eq!(
        yggdryl_wasm_inspect_model_header(st_alloc.ptr, st_alloc.len, std::ptr::null(), 0),
        0
    );
    let st_res = read_abi_result_json();
    assert_eq!(st_res["format"], "safetensors");
    assert_eq!(st_res["header"]["tensor_count"], 1);
    assert_eq!(st_res["header"]["inferred_layers"], 4);
    assert_eq!(st_res["header"]["total_elements"], 16 * 32);

    // 4. uuid.v7 & time.now_ns
    let u1 = dispatch_wasm_rpc("uuid.v7", json!({})).expect("uuid.v7 ok");
    let uuid_str = u1["uuid"].as_str().expect("uuid string");
    let parsed_uuid = uuid::Uuid::parse_str(uuid_str).expect("valid RFC 9562 UUID");
    assert_eq!(parsed_uuid.get_version_num(), 7);

    let t1 = dispatch_wasm_rpc("time.now_ns", json!({})).expect("time.now_ns ok");
    let t2 = dispatch_wasm_rpc("time.now_ns", json!({})).expect("time.now_ns ok");
    let ns1 = t1["timestamp_ns"].as_i64().unwrap();
    let ns2 = t2["timestamp_ns"].as_i64().unwrap();
    assert!(ns1 > 0);
    assert!(ns2 >= ns1);
}

fn push_gguf_str(buf: &mut Vec<u8>, s: &str) {
    buf.extend_from_slice(&(s.len() as u64).to_le_bytes());
    buf.extend_from_slice(s.as_bytes());
}

fn build_minimal_gguf_v3_bytes() -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(b"GGUF");
    b.extend_from_slice(&3u32.to_le_bytes()); // version 3
    b.extend_from_slice(&1u64.to_le_bytes()); // tensor_count = 1
    b.extend_from_slice(&3u64.to_le_bytes()); // kv_count = 3

    // KV 1: general.architecture = "llama" (type 8 = STRING)
    push_gguf_str(&mut b, "general.architecture");
    b.extend_from_slice(&8u32.to_le_bytes());
    push_gguf_str(&mut b, "llama");

    // KV 2: llama.block_count = 12u32 (type 4 = UINT32)
    push_gguf_str(&mut b, "llama.block_count");
    b.extend_from_slice(&4u32.to_le_bytes());
    b.extend_from_slice(&12u32.to_le_bytes());

    // KV 3: llama.context_length = 4096u32 (type 4 = UINT32)
    push_gguf_str(&mut b, "llama.context_length");
    b.extend_from_slice(&4u32.to_le_bytes());
    b.extend_from_slice(&4096u32.to_le_bytes());

    // Tensor 0: "blk.0.attn_q.weight", rank 2 [64, 128], ggml_dtype = 2 (Q4_0), offset = 0
    push_gguf_str(&mut b, "blk.0.attn_q.weight");
    b.extend_from_slice(&2u32.to_le_bytes());
    b.extend_from_slice(&64u64.to_le_bytes());
    b.extend_from_slice(&128u64.to_le_bytes());
    b.extend_from_slice(&2u32.to_le_bytes()); // Q4_0
    b.extend_from_slice(&0u64.to_le_bytes()); // offset

    // Pad to 32-byte alignment + dummy tensor payload so Candle's Content::read is happy
    while b.len() % 32 != 0 {
        b.push(0);
    }
    b.resize(b.len() + 64, 0);
    b
}

fn build_minimal_safetensors_bytes() -> Vec<u8> {
    let header_json = serde_json::to_vec(&json!({
        "__metadata__": { "format": "pt" },
        "model.layers.3.self_attn.q_proj.weight": {
            "dtype": "BF16",
            "shape": [16, 32],
            "data_offsets": [0, 1024]
        }
    }))
    .unwrap();
    let mut out = Vec::with_capacity(8 + header_json.len() + 1024);
    out.extend_from_slice(&(header_json.len() as u64).to_le_bytes());
    out.extend_from_slice(&header_json);
    out.resize(out.len() + 1024, 0);
    out
}
