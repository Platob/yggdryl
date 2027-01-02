//! Isolated Integration Test Suite for `yggdryl-daemon` (`DaemonService`, `start_http_server`).
//!
//! Exercises live HTTP/1.1 + SSE (`127.0.0.1:0`) across `/health`, `/v1/models`,
//! `/v1/chat/completions` (JSON + `stream: true` SSE with miniature runnable GGUF + `agent:<id>`),
//! `/api/chat/stream`, `/mcp`, and `/api/rpc` across system, hardware, devices, memory limits,
//! models, engine, agents, universal data I/O (`append`, `overwrite`, `overwrite_range`,
//! `append_by`, `merge_by`), DuckDB 2.0 SQL, Apache Iceberg v3, AI memory, DRAM, and URI inspection.

use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;

use candle_core::quantized::{GgmlDType, QTensor, gguf_file};
use candle_core::{Device, Tensor};
use serde_json::{Value, json};
use tempfile::TempDir;

use yggdryl::config::Config;
use yggdryl::engine::EngineSupervisor;
use yggdryl::hardware::DeviceTopology;
use yggdryl_daemon::{DaemonService, start_http_server};

const GIB: u64 = 1024 * 1024 * 1024;

/// Writes a miniature runnable 2-layer Llama GGUF with embedded `tokenizer.ggml.*` metadata
/// so live `LocalEngine` + `AgentManager` HTTP/SSE chat completions execute deterministically offline.
fn write_mini_runnable_llama_gguf(path: &Path, rope_context_len: u32) {
    let vocab_tokens: [&str; 32] = [
        "<unk>",
        "<s>",
        "</s>",
        "<|im_start|>",
        "<|im_end|>",
        "<|begin_of_text|>",
        "<|start_header_id|>",
        "<|end_header_id|>",
        "<|eot_id|>",
        "system",
        "user",
        "assistant",
        "hello",
        "world",
        "rust",
        "yggdryl",
        "daemon",
        "moe",
        "k",
        "v",
        "kv",
        "cache",
        "prefill",
        "chunk",
        "alpha",
        "beta",
        "gamma",
        "delta",
        "one",
        "two",
        "three",
        "<|custom_eos|>",
    ];

    let tok_values: Vec<gguf_file::Value> = vocab_tokens
        .iter()
        .map(|s| gguf_file::Value::String((*s).to_string()))
        .collect();
    let tok_types: Vec<gguf_file::Value> = (0..32)
        .map(|idx| {
            if idx <= 8 || idx == 31 {
                gguf_file::Value::I32(3)
            } else {
                gguf_file::Value::I32(1)
            }
        })
        .collect();
    let merges = vec![gguf_file::Value::String("k v".to_string())];

    let mk_f32_1d = |n: usize| -> QTensor {
        QTensor::quantize(
            &Tensor::from_vec(vec![1.0f32; n], (n,), &Device::Cpu).unwrap(),
            GgmlDType::F32,
        )
        .unwrap()
    };
    let mk_q4_2d = |rows: usize, cols: usize, seed: f32| -> QTensor {
        let vals: Vec<f32> = (0..(rows * cols))
            .map(|i| (((i as f32) * 0.029 + seed).sin()) * 0.15)
            .collect();
        QTensor::quantize(
            &Tensor::from_vec(vals, (rows, cols), &Device::Cpu).unwrap(),
            GgmlDType::Q4_0,
        )
        .unwrap()
    };
    let mk_q4_zero_2d = |rows: usize, cols: usize| -> QTensor {
        QTensor::quantize(
            &Tensor::from_vec(vec![0.0f32; rows * cols], (rows, cols), &Device::Cpu).unwrap(),
            GgmlDType::Q4_0,
        )
        .unwrap()
    };

    let mut emb_vals = vec![0.0f32; 32 * 64];
    for r in 0..32 {
        emb_vals[r * 64] = 1.0;
    }
    let qt_emb = QTensor::quantize(
        &Tensor::from_vec(emb_vals, (32, 64), &Device::Cpu).unwrap(),
        GgmlDType::Q8_0,
    )
    .unwrap();

    let mut out_vals = vec![0.0f32; 32 * 64];
    out_vals[14 * 64] = 1.0; // Row 14 = "rust"
    let qt_output = QTensor::quantize(
        &Tensor::from_vec(out_vals, (32, 64), &Device::Cpu).unwrap(),
        GgmlDType::Q8_0,
    )
    .unwrap();
    let qt_out_norm = mk_f32_1d(64);

    let mut block_tensors: Vec<(String, QTensor)> = Vec::new();
    for b in 0..2 {
        let s = (b as f32) * 0.5;
        block_tensors.push((format!("blk.{b}.attn_norm.weight"), mk_f32_1d(64)));
        block_tensors.push((format!("blk.{b}.attn_q.weight"), mk_q4_2d(64, 64, s + 0.2)));
        block_tensors.push((format!("blk.{b}.attn_k.weight"), mk_q4_2d(32, 64, s + 0.3)));
        block_tensors.push((format!("blk.{b}.attn_v.weight"), mk_q4_2d(32, 64, s + 0.4)));
        block_tensors.push((
            format!("blk.{b}.attn_output.weight"),
            mk_q4_zero_2d(64, 64),
        ));
        block_tensors.push((format!("blk.{b}.ffn_norm.weight"), mk_f32_1d(64)));
        block_tensors.push((
            format!("blk.{b}.ffn_gate.weight"),
            mk_q4_2d(128, 64, s + 0.6),
        ));
        block_tensors.push((
            format!("blk.{b}.ffn_down.weight"),
            mk_q4_zero_2d(64, 128),
        ));
        block_tensors.push((format!("blk.{b}.ffn_up.weight"), mk_q4_2d(128, 64, s + 0.8)));
    }

    let v_arch = gguf_file::Value::String("llama".to_string());
    let v_blocks = gguf_file::Value::U32(2);
    let v_emb = gguf_file::Value::U32(64);
    let v_heads = gguf_file::Value::U32(4);
    let v_kv_heads = gguf_file::Value::U32(2);
    let v_ff = gguf_file::Value::U32(128);
    let v_eps = gguf_file::Value::F32(1e-5);
    let v_rope_dim = gguf_file::Value::U32(16);
    let v_ctx = gguf_file::Value::U32(rope_context_len);
    let v_tok_model = gguf_file::Value::String("ascii_bpe".to_string());
    let v_tok_arr = gguf_file::Value::Array(tok_values);
    let v_type_arr = gguf_file::Value::Array(tok_types);
    let v_merges_arr = gguf_file::Value::Array(merges);
    let v_eos = gguf_file::Value::U32(31);

    let mut tensor_refs: Vec<(&str, &QTensor)> = vec![
        ("token_embd.weight", &qt_emb),
        ("output_norm.weight", &qt_out_norm),
        ("output.weight", &qt_output),
    ];
    for (name, qt) in &block_tensors {
        tensor_refs.push((name.as_str(), qt));
    }

    let mut out = Cursor::new(Vec::new());
    gguf_file::write(
        &mut out,
        &[
            ("general.architecture", &v_arch),
            ("llama.block_count", &v_blocks),
            ("llama.embedding_length", &v_emb),
            ("llama.attention.head_count", &v_heads),
            ("llama.attention.head_count_kv", &v_kv_heads),
            ("llama.feed_forward_length", &v_ff),
            ("llama.attention.layer_norm_rms_epsilon", &v_eps),
            ("llama.rope.dimension_count", &v_rope_dim),
            ("llama.context_length", &v_ctx),
            ("tokenizer.ggml.model", &v_tok_model),
            ("tokenizer.ggml.tokens", &v_tok_arr),
            ("tokenizer.ggml.token_type", &v_type_arr),
            ("tokenizer.ggml.merges", &v_merges_arr),
            ("tokenizer.ggml.eos_token_id", &v_eos),
        ],
        &tensor_refs,
    )
    .unwrap();
    std::fs::write(path, out.into_inner()).unwrap();
}

async fn rpc_call(client: &reqwest::Client, base_url: &str, method: &str, params: Value) -> Value {
    let resp: Value = client
        .post(format!("{base_url}/api/rpc"))
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        }))
        .send()
        .await
        .expect("http send")
        .json()
        .await
        .expect("rpc json");
    if let Some(err) = resp.get("error") {
        panic!("RPC '{method}' failed with error: {err}");
    }
    resp["result"].clone()
}

#[tokio::test]
async fn daemon_http_openai_sse_mcp_models_engine_and_agents_e2e() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = Config::default();
    cfg.cache.root_dir = tmp.path().join("cache");
    cfg.dram.dram_dir = tmp.path().join("dram");
    cfg.aws.enabled = false;
    cfg.aws.credentials_file = Some(tmp.path().join("no_aws_credentials"));
    cfg.aws.config_file = Some(tmp.path().join("no_aws_config"));

    let topo = DeviceTopology::synthetic_discrete_gpu(
        "RTX 4090 24GB",
        24 * GIB,
        936.0,
        64 * GIB,
        56 * GIB,
        90.0,
        24.0,
        2048 * GIB,
        7.0,
    );
    let supervisor = Arc::new(EngineSupervisor::with_topology(topo));
    let service = Arc::new(DaemonService::with_config_and_supervisor(
        cfg,
        supervisor,
        false,
    ));

    let mut handle = start_http_server(Arc::clone(&service), "127.0.0.1:0")
        .await
        .unwrap();
    let base = handle.endpoint_url();
    let client = reqwest::Client::new();

    // 1. `/health` before Runtime boot (fast-path, runtime_initialized == false)
    let health: Value = client
        .get(format!("{base}/health"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["status"], "ok");
    assert_eq!(health["state"], "Ready");
    assert_eq!(health["endpoints"]["rpc"], "/api/rpc");
    assert_eq!(health["endpoints"]["openai"], "/v1");
    assert_eq!(health["endpoints"]["mcp"], "/mcp");

    // 2. System, Hardware, Devices, Memory Limits RPCs
    let sys_status = rpc_call(&client, &base, "system.status", json!({})).await;
    assert_eq!(sys_status["runtime_initialized"], false);
    assert_eq!(sys_status["status"], "ok");

    let doctor = rpc_call(&client, &base, "system.doctor", json!({})).await;
    assert_eq!(doctor["healthy"], true);

    let hw = rpc_call(&client, &base, "hardware.show", json!({})).await;
    assert_eq!(
        hw["topology"]["stores"][0]["name"].as_str().unwrap(),
        "RTX 4090 24GB"
    );

    let dev_list = rpc_call(&client, &base, "devices.list", json!({})).await;
    assert_eq!(dev_list["mode"], "auto");

    let dev_cpu = rpc_call(
        &client,
        &base,
        "devices.set",
        json!({ "selection": ["cpu"] }),
    )
    .await;
    assert_eq!(dev_cpu["mode"], "manual");

    let dev_auto = rpc_call(
        &client,
        &base,
        "devices.set",
        json!({ "selection": ["auto"] }),
    )
    .await;
    assert_eq!(dev_auto["mode"], "auto");

    let lim_set = rpc_call(
        &client,
        &base,
        "memory.limits.set",
        json!({ "ram_max_bytes": 16 * GIB, "vram_max_bytes": 12 * GIB }),
    )
    .await;
    assert_eq!(lim_set["limits"]["ram_max_bytes"], 16 * GIB);
    assert_eq!(lim_set["limits"]["vram_max_bytes"], 12 * GIB);

    let lim_reset = rpc_call(&client, &base, "memory.limits.reset", json!({})).await;
    assert!(lim_reset["limits"]["ram_max_bytes"].is_null());

    // 3. Models RPCs: recommend, search, show (ID, HF shorthand, local GGUF), context, drafter, sampling, folders, register, load
    let recs = rpc_call(&client, &base, "models.recommend", json!({ "limit": 5 })).await;
    assert!(recs["count"].as_u64().unwrap() >= 1);

    let search = rpc_call(
        &client,
        &base,
        "models.search",
        json!({ "query": "qwen3", "fits": true }),
    )
    .await;
    assert!(search["count"].as_u64().unwrap() >= 1);

    let watched_dir = tmp.path().join("watched_models");
    std::fs::create_dir_all(&watched_dir).unwrap();
    let gguf_path = watched_dir.join("mini-daemon-q4_0.gguf");
    write_mini_runnable_llama_gguf(&gguf_path, 256);

    let show_file = rpc_call(
        &client,
        &base,
        "models.show",
        json!({ "model": gguf_path.to_string_lossy().replace('\\', "/") }),
    )
    .await;
    assert_eq!(show_file["format"], "gguf");
    assert_eq!(show_file["gguf_header"]["block_count"], 2);

    let show_hf = rpc_call(
        &client,
        &base,
        "models.show",
        json!({ "model": "Qwen/Qwen3-8B-GGUF:Q4_K_M" }),
    )
    .await;
    assert_eq!(show_hf["model"]["family"], "qwen3");

    let folders_res = rpc_call(
        &client,
        &base,
        "models.folders",
        json!({
            "action": "add",
            "path": watched_dir.to_string_lossy().replace('\\', "/")
        }),
    )
    .await;
    assert!(folders_res["discovered_count"].as_u64().unwrap() >= 1);

    let reg_res = rpc_call(
        &client,
        &base,
        "models.register",
        json!({
            "id": "mini-local-test",
            "display_name": "Mini Local Test GGUF",
            "family": "smollm",
            "precision": "q4_0",
            "params_millions": 1,
            "source_uri": gguf_path.to_string_lossy().replace('\\', "/"),
            "context_length": 128
        }),
    )
    .await;
    assert_eq!(reg_res["registered"], true);

    let ctx_res = rpc_call(
        &client,
        &base,
        "models.context",
        json!({ "model": "mini-local-test", "context": 256 }),
    )
    .await;
    assert_eq!(ctx_res["context_length"], 256);

    let draft_res = rpc_call(
        &client,
        &base,
        "models.drafter",
        json!({ "model": "mini-local-test", "drafter": "prompt_lookup" }),
    )
    .await;
    assert_eq!(draft_res["drafter"], "prompt_lookup");

    let samp_res = rpc_call(
        &client,
        &base,
        "models.sampling",
        json!({
            "model": "mini-local-test",
            "temperature": 0.0,
            "max_tokens": 3,
            "repetition_penalty": 1.05
        }),
    )
    .await;
    assert_eq!(samp_res["sampling"]["max_tokens"], 3);

    // 4. Engine RPCs: ledger, admit, flex, goal
    let _ = rpc_call(
        &client,
        &base,
        "engine.admit",
        json!({ "model": "mini-local-test", "prompt_tokens": 32, "max_tokens": 8 }),
    )
    .await;
    let ledger = rpc_call(&client, &base, "engine.ledger", json!({})).await;
    assert!(!ledger["stores"].as_array().unwrap().is_empty());
    let _ = rpc_call(&client, &base, "engine.flex", json!({})).await;
    let goal = rpc_call(&client, &base, "engine.goal", json!({ "goal": "low_latency" })).await;
    assert_eq!(goal["goal"], "low_latency");

    // 5. OpenAI `/v1/models` and `/v1/chat/completions` (JSON + `stream: true` SSE + missing-weights 404)
    let models_v1: Value = client
        .get(format!("{base}/v1/models"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(models_v1["object"], "list");
    let model_ids: Vec<&str> = models_v1["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect();
    assert!(model_ids.contains(&"mini-local-test"));

    // Missing weights on undownloaded remote model returns clean 404 JSON error
    let missing_resp = client
        .post(format!("{base}/v1/chat/completions"))
        .json(&json!({
            "model": "qwen3-235b-a22b-q4",
            "messages": [{ "role": "user", "content": "hello" }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(missing_resp.status().as_u16(), 404);

    // Non-streaming OpenAI Chat Completion on miniature runnable GGUF
    let chat_json: Value = client
        .post(format!("{base}/v1/chat/completions"))
        .json(&json!({
            "model": "mini-local-test",
            "stream": false,
            "max_tokens": 2,
            "temperature": 0.0,
            "messages": [
                { "role": "system", "content": "rust yggdryl" },
                { "role": "user", "content": "hello world" }
            ]
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(chat_json["object"], "chat.completion");
    assert!(!chat_json["choices"][0]["message"]["content"]
        .as_str()
        .unwrap()
        .is_empty());

    // Streaming OpenAI Chat Completion (`stream: true` SSE)
    let sse_text = client
        .post(format!("{base}/inference/v1/chat/completions"))
        .json(&json!({
            "model": "mini-local-test",
            "stream": true,
            "max_tokens": 2,
            "temperature": 0.0,
            "messages": [{ "role": "user", "content": "hello daemon" }]
        }))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(sse_text.contains("\"object\":\"chat.completion.chunk\""));
    assert!(sse_text.contains("data: [DONE]"));

    // 6. Managed Agents RPCs (`create`, `fork`, `child`, `tree`, `chat`) + `/api/chat/stream` SSE
    let ag_created = rpc_call(
        &client,
        &base,
        "agents.create",
        json!({
            "name": "daemon-coder",
            "model": "mini-local-test",
            "system_prompt": "rust yggdryl",
            "activate": true
        }),
    )
    .await;
    assert_eq!(ag_created["agent"]["name"], "daemon-coder");

    let _ = rpc_call(
        &client,
        &base,
        "agents.child",
        json!({
            "action": "add",
            "agent": "daemon-coder",
            "name": "sql_helper",
            "topic": "DuckDB SQL Specialist",
            "domain": "coding",
            "keywords": ["duckdb", "parquet"]
        }),
    )
    .await;

    let tree = rpc_call(
        &client,
        &base,
        "agents.tree",
        json!({ "agent": "daemon-coder" }),
    )
    .await;
    assert!(tree["total_agents"].as_u64().unwrap() >= 2);
    assert!(tree["tree"].as_str().unwrap().contains("sql_helper"));

    let forked = rpc_call(
        &client,
        &base,
        "agents.fork",
        json!({ "source": "daemon-coder", "name": "daemon-coder-fork" }),
    )
    .await;
    assert_eq!(forked["agent"]["name"], "daemon-coder-fork");

    let ag_chat = rpc_call(
        &client,
        &base,
        "agents.chat",
        json!({
            "agent": "daemon-coder",
            "prompt": "hello world",
            "max_tokens": 2,
            "temperature": 0.0
        }),
    )
    .await;
    assert!(!ag_chat["content"].as_str().unwrap().is_empty());

    // `/api/chat/stream` SSE endpoint
    let api_sse = client
        .post(format!("{base}/api/chat/stream"))
        .json(&json!({
            "agent": "daemon-coder",
            "prompt": "hello rust",
            "max_tokens": 2,
            "temperature": 0.0
        }))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(api_sse.contains("\"type\":\"token\""));
    assert!(api_sse.contains("\"type\":\"done\""));

    // 7. `/mcp` JSON-RPC endpoint on `yggdryl-daemon`
    let mcp_tools: Value = client
        .post(format!("{base}/mcp"))
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 77,
            "method": "tools/list",
            "params": {}
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let mcp_names: Vec<&str> = mcp_tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(mcp_names.contains(&"yggdryl_models"));
    assert!(mcp_names.contains(&"yggdryl_engine"));

    handle.shutdown().await;
}

#[tokio::test]
async fn daemon_data_write_modes_sql_iceberg_ai_memory_and_uri_fastpath_e2e() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = Config::default();
    cfg.cache.root_dir = tmp.path().join("cache");
    cfg.dram.dram_dir = tmp.path().join("dram");

    // Launch with `no_runtime: true` to prove data/SQL/Iceberg/memory/URI RPCs never boot LLM Runtime!
    let service = Arc::new(DaemonService::with_config(cfg, true));
    let mut handle = start_http_server(Arc::clone(&service), "127.0.0.1:0")
        .await
        .unwrap();
    let base = handle.endpoint_url();
    let client = reqwest::Client::new();

    let parquet_uri = tmp
        .path()
        .join("orders.parquet")
        .to_string_lossy()
        .replace('\\', "/");

    // 1. `data.write` across `overwrite`, `append`, `append_by`, `merge_by`, `overwrite_range`!
    let w_ovr = rpc_call(
        &client,
        &base,
        "data.write",
        json!({
            "uri": parquet_uri,
            "mode": "overwrite",
            "rows": [
                { "order_id": 1, "tenant": "eu", "ts": 100, "amount": 10.0, "note": "n1" },
                { "order_id": 2, "tenant": "eu", "ts": 200, "amount": 20.0, "note": "n2" }
            ]
        }),
    )
    .await;
    assert_eq!(w_ovr["rows_inserted"], 2);

    let w_app = rpc_call(
        &client,
        &base,
        "data.write",
        json!({
            "uri": parquet_uri,
            "mode": "append",
            "rows": [
                { "order_id": 3, "tenant": "us", "ts": 150, "amount": 30.0, "note": "n3" }
            ]
        }),
    )
    .await;
    assert_eq!(w_app["rows_inserted"], 1);

    let w_app_by = rpc_call(
        &client,
        &base,
        "data.write",
        json!({
            "uri": parquet_uri,
            "mode": "append_by",
            "by": "order_id",
            "rows": [
                { "order_id": 2, "tenant": "eu", "ts": 205, "amount": 999.0, "note": "dup" },
                { "order_id": 4, "tenant": "us", "ts": 300, "amount": 40.0, "note": "n4" }
            ]
        }),
    )
    .await;
    assert_eq!(w_app_by["rows_inserted"], 1);
    assert_eq!(w_app_by["rows_skipped"], 1);

    let w_merge = rpc_call(
        &client,
        &base,
        "data.write",
        json!({
            "uri": parquet_uri,
            "mode": "merge_by",
            "by": ["order_id"],
            "rows": [
                { "order_id": 2, "tenant": "eu", "ts": 220, "amount": 25.0 },
                { "order_id": 5, "tenant": "apac", "ts": 400, "amount": 50.0 }
            ]
        }),
    )
    .await;
    assert_eq!(w_merge["rows_updated"], 1);
    assert_eq!(w_merge["rows_inserted"], 1);

    let r_row2 = rpc_call(
        &client,
        &base,
        "data.read",
        json!({ "uri": parquet_uri, "where": "order_id = 2" }),
    )
    .await;
    assert_eq!(r_row2["row_count"], 1);
    assert_eq!(r_row2["rows"][0]["amount"], 25.0);
    assert_eq!(r_row2["rows"][0]["note"], "n2");

    let w_range = rpc_call(
        &client,
        &base,
        "data.write",
        json!({
            "uri": parquet_uri,
            "mode": "overwrite_range",
            "by": ["tenant", "ts"],
            "rows": [
                { "order_id": 11, "tenant": "eu", "ts": 100, "amount": 110.0, "note": "r1" },
                { "order_id": 22, "tenant": "eu", "ts": 250, "amount": 220.0, "note": "r2" }
            ]
        }),
    )
    .await;
    assert_eq!(w_range["rows_deleted"], 2);
    assert_eq!(w_range["rows_inserted"], 2);

    // 2. `data.convert` -> `.jsonl.gz` + `uri.inspect`
    let jsonl_gz_uri = tmp
        .path()
        .join("orders_export.jsonl.gz")
        .to_string_lossy()
        .replace('\\', "/");
    let conv = rpc_call(
        &client,
        &base,
        "data.convert",
        json!({
            "src_uri": parquet_uri,
            "dst_uri": jsonl_gz_uri,
            "mode": "overwrite"
        }),
    )
    .await;
    assert_eq!(conv["rows_written"], 5);

    let inspected = rpc_call(&client, &base, "uri.inspect", json!({ "uri": jsonl_gz_uri })).await;
    assert_eq!(inspected["encoding_mime"], "application/x-ndjson");
    assert_eq!(inspected["is_compressed"], true);
    assert_eq!(inspected["table_detected"], true);

    // 3. `sql.query` with `bindings` and `output_uri` into an Apache Iceberg v3 table!
    let ice_uri = format!(
        "iceberg://main/tenant_totals?warehouse={}",
        tmp.path().join("ice_wh").to_string_lossy().replace('\\', "/")
    );
    let sql_res = rpc_call(
        &client,
        &base,
        "sql.query",
        json!({
            "query": "SELECT tenant, COUNT(*) AS cnt, SUM(amount) AS total_amount FROM orders GROUP BY tenant ORDER BY tenant",
            "bindings": { "orders": jsonl_gz_uri },
            "output_uri": ice_uri,
            "mode": "overwrite"
        }),
    )
    .await;
    assert_eq!(sql_res["row_count"], 3);
    assert_eq!(sql_res["write_report"]["rows_written"], 3);

    // 4. `iceberg.inspect`, `iceberg.query`, `iceberg.mutate`
    let ice_stats = rpc_call(
        &client,
        &base,
        "iceberg.inspect",
        json!({ "uri": ice_uri, "action": "stats" }),
    )
    .await;
    assert_eq!(ice_stats["format_version"], 3);

    let ice_q = rpc_call(
        &client,
        &base,
        "iceberg.query",
        json!({
            "uri": ice_uri,
            "where": "tenant = 'eu'"
        }),
    )
    .await;
    assert_eq!(ice_q["row_count"], 1);
    assert_eq!(ice_q["rows"][0]["total_amount"], 330.0);

    let ice_branch = rpc_call(
        &client,
        &base,
        "iceberg.mutate",
        json!({
            "uri": ice_uri,
            "action": "create_branch",
            "branch": "staging"
        }),
    )
    .await;
    assert_eq!(ice_branch["branch"], "staging");

    let _ = rpc_call(
        &client,
        &base,
        "iceberg.mutate",
        json!({ "uri": ice_uri, "action": "compact" }),
    )
    .await;

    // 5. `ai_memory.remember` & `ai_memory.recall`
    let mem_rem = rpc_call(
        &client,
        &base,
        "ai_memory.remember",
        json!({
            "content": "Yggdryl EngineSupervisor negotiates 3-tier VRAM, Host DRAM, and NVMe SSD expert residency.",
            "category": "coding",
            "importance": 0.95
        }),
    )
    .await;
    assert_eq!(mem_rem["category"], "coding");

    let mem_rec = rpc_call(
        &client,
        &base,
        "ai_memory.recall",
        json!({ "query": "EngineSupervisor 3-tier expert residency", "top_k": 3 }),
    )
    .await;
    assert!(mem_rec["count"].as_u64().unwrap() >= 1);
    assert!(mem_rec["records"][0]["content"]
        .as_str()
        .unwrap()
        .contains("EngineSupervisor"));

    // 6. `fs.put` / `fs.cat` / `fs.hash`, `table.convert` (.xlsx), `sql.query` (`MERGE INTO`), `sql.duckdb_ext_info`, & `dram.defragment`
    let txt_uri = tmp
        .path()
        .join("hello.txt")
        .to_string_lossy()
        .replace('\\', "/");
    let put_res = rpc_call(
        &client,
        &base,
        "fs.put",
        json!({ "uri": txt_uri, "content": "Grüezi Zürich €100" }),
    )
    .await;
    assert!(put_res["bytes_written"].as_u64().unwrap() > 0);
    let cat_res = rpc_call(&client, &base, "fs.cat", json!({ "uri": txt_uri })).await;
    assert_eq!(cat_res["text"], "Grüezi Zürich €100");
    let hash_res = rpc_call(&client, &base, "fs.hash", json!({ "uri": txt_uri })).await;
    assert_eq!(hash_res["xxh3_64"], put_res["xxh3_64"]);

    let xlsx_uri = format!(
        "{}#Orders",
        tmp.path()
            .join("orders_export.xlsx")
            .to_string_lossy()
            .replace('\\', "/")
    );
    let conv_xlsx = rpc_call(
        &client,
        &base,
        "table.convert",
        json!({ "source": parquet_uri, "target": xlsx_uri }),
    )
    .await;
    assert_eq!(conv_xlsx["dst_format"], "excel");
    assert!(conv_xlsx["rows_written"].as_u64().unwrap() >= 1);

    let merge_sql = format!(
        "MERGE INTO '{parquet_uri}' AS t USING (SELECT 99 AS order_id, 'ch' AS tenant, 900 AS ts, 99.5 AS amount, 'zrh' AS note) AS s ON t.order_id = s.order_id WHEN MATCHED THEN UPDATE SET * WHEN NOT MATCHED THEN INSERT *"
    );
    let merge_res = rpc_call(&client, &base, "sql.query", json!({ "query": merge_sql })).await;
    assert_eq!(merge_res["dml"], true);
    assert!(merge_res["rows_affected"].as_u64().unwrap() >= 1);

    let ext_info = rpc_call(&client, &base, "sql.duckdb_ext_info", json!({})).await;
    assert_eq!(ext_info["extension_name"], "yggdryl");

    let defrag = rpc_call(&client, &base, "dram.defragment", json!({})).await;
    assert!(defrag.get("compacted_ram_entries").is_some());

    handle.shutdown().await;
}
