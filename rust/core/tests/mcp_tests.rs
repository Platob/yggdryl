//! Isolated Domain Integration Test Suite for `yggdryl::mcp`
//! (`BaseMcpServer`, `YggdrylMcpServer`, JSON-RPC 2.0 `initialize`, `tools/list`, `tools/call`
//! across DuckDB SQL, universal tabular read/write/convert, URI & `MediaType` inspection,
//! Apache Iceberg v3, Arrow AI memory, system telemetry, `resources/read`, `prompts/get`,
//! dual-mode `Content-Length:` + newline stdio framing, and live `serve_http` HTTP/1.1 + SSE!).

use std::io::Cursor;
use std::sync::Arc;

use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::io::BufReader;

use yggdryl::mcp::{
    BaseMcpServer, JsonRpcId, JsonRpcRequest, MCP_DEFAULT_PROTOCOL_VERSION, McpServerConfig,
    McpStdioFrameMode, YggdrylMcpServer, read_next_stdio_frame, write_stdio_frame,
};

#[tokio::test]
async fn test_mcp_protocol_lifecycle_tools_resources_and_prompts() {
    let dir = tempdir().unwrap();
    let server = YggdrylMcpServer::new(McpServerConfig::default());

    // 1. `initialize` + `notifications/initialized` (notification must return `None`!)
    let init_resp = server
        .handle_request(JsonRpcRequest::new(
            JsonRpcId::Number(1),
            "initialize",
            Some(json!({
                "protocolVersion": MCP_DEFAULT_PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": { "name": "test-client", "version": "1.0" }
            })),
        ))
        .await
        .expect("initialize response");
    assert!(init_resp.error.is_none());
    let init_val = init_resp.result.unwrap();
    assert_eq!(init_val["protocolVersion"], MCP_DEFAULT_PROTOCOL_VERSION);
    assert_eq!(init_val["serverInfo"]["name"], "yggdryl");

    let notif_resp = server
        .handle_request(JsonRpcRequest::new(
            None,
            "notifications/initialized",
            None,
        ))
        .await;
    assert!(notif_resp.is_none());

    // 2. `tools/list` exposes all 12 built-in Yggdryl MCP tools
    let tools = server.list_tools();
    assert!(tools.len() >= 12);
    for expected in [
        "yggdryl_sql",
        "yggdryl_data_read",
        "yggdryl_data_write",
        "yggdryl_data_convert",
        "yggdryl_uri_inspect",
        "yggdryl_compress",
        "yggdryl_iceberg",
        "yggdryl_memory",
        "yggdryl_agent",
        "yggdryl_models",
        "yggdryl_engine",
        "yggdryl_system_status",
    ] {
        assert!(
            tools.iter().any(|t| t.name == expected),
            "missing expected MCP tool '{expected}'"
        );
    }

    // 3. `yggdryl_data_write` -> `.jsonl.gz`, `yggdryl_uri_inspect` -> `MediaType`, `yggdryl_data_read` (3-pass columns), and `yggdryl_sql`!
    let jsonl_gz_uri = dir
        .path()
        .join("events.jsonl.gz")
        .to_string_lossy()
        .replace('\\', "/");

    let write_res = server
        .call_tool(
            "yggdryl_data_write",
            json!({
                "uri": jsonl_gz_uri,
                "mode": "overwrite",
                "rows": [
                    { "userId": 10, "region": "EU", "spend": 120.5 },
                    { "userId": 20, "region": "US", "spend": 300.0 },
                    { "userId": 30, "region": "EU", "spend": 80.0 }
                ]
            }),
        )
        .await
        .unwrap();
    assert!(!write_res.is_error);
    assert_eq!(write_res.structured_content.as_ref().unwrap()["rows_written"], 3);

    let inspect_res = server
        .call_tool("yggdryl_uri_inspect", json!({ "uri": jsonl_gz_uri }))
        .await
        .unwrap();
    assert!(!inspect_res.is_error);
    let inspect_meta = inspect_res.structured_content.unwrap();
    assert_eq!(inspect_meta["encoding_mime"], "application/x-ndjson");
    assert_eq!(inspect_meta["compression_mimes"], json!(["application/gzip"]));
    assert_eq!(inspect_meta["table_detected"], true);

    // 3-pass snake_case column resolution (`user_id` resolves `userId`!)
    let read_res = server
        .call_tool(
            "yggdryl_data_read",
            json!({
                "uri": jsonl_gz_uri,
                "columns": ["user_id", "SPEND"],
                "filter": "region = 'EU'"
            }),
        )
        .await
        .unwrap();
    assert!(!read_res.is_error);
    assert_eq!(read_res.structured_content.as_ref().unwrap()["row_count"], 2);

    // Non-existent URI read through MCP yields `row_count: 0` without error!
    let missing_read = server
        .call_tool(
            "yggdryl_data_read",
            json!({ "uri": format!("{}/does_not_exist/table.parquet", dir.path().to_string_lossy().replace('\\', "/")) }),
        )
        .await
        .unwrap();
    assert!(!missing_read.is_error);
    assert_eq!(missing_read.structured_content.unwrap()["row_count"], 0);

    // Streaming DuckDB SQL export (`yggdryl_sql` with `output_uri` into an Iceberg v3 table!) + `yggdryl_iceberg` inspection!
    let ice_uri = format!(
        "iceberg://main/mcp_agg?warehouse={}",
        dir.path().join("ice_wh").to_string_lossy().replace('\\', "/")
    );
    let sql_res = server
        .call_tool(
            "yggdryl_sql",
            json!({
                "sql": format!("SELECT region, SUM(spend) AS total_spend FROM '{jsonl_gz_uri}' GROUP BY region ORDER BY region"),
                "output_uri": ice_uri
            }),
        )
        .await
        .unwrap();
    assert!(!sql_res.is_error);
    assert_eq!(sql_res.structured_content.unwrap()["rows_written"], 2);

    let ice_stats = server
        .call_tool(
            "yggdryl_iceberg",
            json!({ "action": "stats", "uri": ice_uri }),
        )
        .await
        .unwrap();
    assert!(!ice_stats.is_error);
    assert_eq!(ice_stats.structured_content.as_ref().unwrap()["format_version"], 3);
    assert_eq!(
        ice_stats.structured_content.unwrap()["isolation_level"],
        "snapshot"
    );

    // 4. `resources/read` & `prompts/get`
    let status_res = server.read_resource("yggdryl://system/status").await.unwrap();
    assert_eq!(status_res[0].mime_type.as_deref(), Some("application/json"));
    assert!(status_res[0].text.as_ref().unwrap().contains("compute_budget"));

    let table_res = server.read_resource(&jsonl_gz_uri).await.unwrap();
    assert_eq!(table_res[0].mime_type.as_deref(), Some("application/x-ndjson"));
    assert!(table_res[0].text.as_ref().unwrap().contains("\"spend\":300.0"));

    let prompt = server
        .get_prompt(
            "analyze_dataset",
            [("uri".to_string(), jsonl_gz_uri.clone())].into_iter().collect(),
        )
        .await
        .unwrap();
    assert_eq!(prompt.messages.len(), 1);
}

#[tokio::test]
async fn test_mcp_dual_stdio_framing_and_live_http_server() {
    let server = Arc::new(YggdrylMcpServer::new(McpServerConfig::default()));

    // 1. Mixed `Content-Length:` AND newline-delimited JSON-RPC over async stdio streams!
    let mut input_buf = Vec::new();
    let ping_cl = br#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
    write_stdio_frame(&mut input_buf, ping_cl, McpStdioFrameMode::ContentLength)
        .await
        .unwrap();
    let ping_line = br#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#;
    write_stdio_frame(&mut input_buf, ping_line, McpStdioFrameMode::LineDelimited)
        .await
        .unwrap();

    let mut output_buf = Vec::new();
    server
        .serve_stdio_streams(BufReader::new(Cursor::new(input_buf)), &mut output_buf)
        .await
        .unwrap();

    let mut out_reader = BufReader::new(Cursor::new(output_buf));
    let (frame1, mode1) = read_next_stdio_frame(&mut out_reader).await.unwrap().unwrap();
    assert_eq!(mode1, McpStdioFrameMode::ContentLength);
    let v1: Value = serde_json::from_slice(&frame1).unwrap();
    assert_eq!(v1["id"], 1);

    let (frame2, mode2) = read_next_stdio_frame(&mut out_reader).await.unwrap().unwrap();
    assert_eq!(mode2, McpStdioFrameMode::LineDelimited);
    let v2: Value = serde_json::from_slice(&frame2).unwrap();
    assert_eq!(v2["id"], 2);
    assert!(v2["result"]["tools"].as_array().unwrap().len() >= 10);

    // 2. Live `serve_http("127.0.0.1:0")` HTTP/1.1 JSON-RPC & `/health` roundtrips!
    let mut handle = Arc::clone(&server).serve_http("127.0.0.1:0").await.unwrap();
    let addr = handle.local_addr();
    let client = reqwest::Client::new();

    let health: Value = client
        .get(format!("http://{addr}/health"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["status"], "ok");

    let rpc_resp: Value = client
        .post(handle.endpoint_url())
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 99,
            "method": "tools/call",
            "params": {
                "name": "yggdryl_sql",
                "arguments": {
                    "sql": "SELECT yggdryl_media_type('s3://b/events.jsonl.gz') AS mt, length(yggdryl_uuid_v7()) AS ulen"
                }
            }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    assert_eq!(rpc_resp["id"], 99);
    assert_eq!(rpc_resp["result"]["isError"], false);
    let rendered_text = rpc_resp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(rendered_text.contains("application/x-ndjson"));
    assert!(rendered_text.contains("36"));

    handle.shutdown().await;
}

#[tokio::test]
async fn test_mcp_generic_io_modes_append_by_merge_by_overwrite_range_and_read_by() {
    let dir = tempdir().unwrap();
    let server = YggdrylMcpServer::new(McpServerConfig::default());
    let orders_uri = dir
        .path()
        .join("orders.parquet")
        .to_string_lossy()
        .replace('\\', "/");

    // 1. Seed initial rows
    let seed = server
        .call_tool(
            "yggdryl_data_write",
            json!({
                "uri": orders_uri,
                "mode": "overwrite",
                "rows": [
                    { "order_id": 1, "tenant": "eu", "ts": 100, "amount": 10.0, "note": "orig1" },
                    { "order_id": 2, "tenant": "eu", "ts": 200, "amount": 20.0, "note": "orig2" },
                    { "order_id": 3, "tenant": "us", "ts": 150, "amount": 30.0, "note": "orig3" }
                ]
            }),
        )
        .await
        .unwrap();
    assert!(!seed.is_error);
    assert_eq!(seed.structured_content.unwrap()["rows_inserted"], 3);

    // 2. `append_by` on `order_id`: skips existing `order_id=2`, inserts new `order_id=4`
    let app_by = server
        .call_tool(
            "yggdryl_data_write",
            json!({
                "uri": orders_uri,
                "mode": "append_by",
                "by": "order_id",
                "rows": [
                    { "order_id": 2, "tenant": "eu", "ts": 210, "amount": 999.0, "note": "dup" },
                    { "order_id": 4, "tenant": "us", "ts": 300, "amount": 40.0, "note": "new4" }
                ]
            }),
        )
        .await
        .unwrap();
    assert!(!app_by.is_error);
    let app_meta = app_by.structured_content.unwrap();
    assert_eq!(app_meta["rows_inserted"], 1);
    assert_eq!(app_meta["rows_skipped"], 1);

    // 3. `merge_by` on `order_id` with partial columns (`note` omitted -> preserved on `order_id=2`!)
    let mrg_by = server
        .call_tool(
            "yggdryl_data_write",
            json!({
                "uri": orders_uri,
                "mode": "merge_by",
                "by": ["ORDER_ID"],
                "rows": [
                    { "order_id": 2, "tenant": "eu", "ts": 220, "amount": 25.0 },
                    { "order_id": 5, "tenant": "apac", "ts": 400, "amount": 50.0 }
                ]
            }),
        )
        .await
        .unwrap();
    assert!(!mrg_by.is_error);
    let mrg_meta = mrg_by.structured_content.unwrap();
    assert_eq!(mrg_meta["rows_updated"], 1);
    assert_eq!(mrg_meta["rows_inserted"], 1);

    // Verify `note` == `"orig2"` was preserved on `order_id = 2`!
    let check_2 = server
        .call_tool(
            "yggdryl_data_read",
            json!({ "uri": orders_uri, "filter": "order_id = 2" }),
        )
        .await
        .unwrap();
    let row2 = &check_2.structured_content.as_ref().unwrap()["rows"][0];
    assert_eq!(row2["amount"], 25.0);
    assert_eq!(row2["note"], "orig2");

    // 4. Partitioned `overwrite_range` on `["tenant", "ts"]`: replaces `tenant='eu' AND ts IN [100, 250]`
    //    without touching `tenant='us'` (`ts=150`, `ts=300`) or `tenant='apac'`!
    let ovr = server
        .call_tool(
            "yggdryl_data_write",
            json!({
                "uri": orders_uri,
                "mode": "overwrite_range",
                "by": ["tenant", "ts"],
                "rows": [
                    { "order_id": 10, "tenant": "eu", "ts": 100, "amount": 110.0, "note": "repl_a" },
                    { "order_id": 20, "tenant": "eu", "ts": 250, "amount": 220.0, "note": "repl_b" }
                ]
            }),
        )
        .await
        .unwrap();
    assert!(!ovr.is_error);
    let ovr_meta = ovr.structured_content.unwrap();
    assert_eq!(ovr_meta["rows_deleted"], 2);
    assert_eq!(ovr_meta["rows_inserted"], 2);

    // Total rows now: 2 (`eu`) + 2 (`us`: 3, 4) + 1 (`apac`: 5) = 5; deduplicate-on-read by `tenant` with `order_by: "ts"` -> 3 latest per tenant!
    let dedup_read = server
        .call_tool(
            "yggdryl_data_read",
            json!({
                "uri": orders_uri,
                "by": "tenant",
                "order_by": "ts",
                "keep": "last"
            }),
        )
        .await
        .unwrap();
    assert!(!dedup_read.is_error);
    assert_eq!(
        dedup_read.structured_content.as_ref().unwrap()["row_count"],
        3
    );
}

#[tokio::test]
async fn test_mcp_models_and_engine_tools_and_resources() {
    let dir = tempdir().unwrap();
    let server = YggdrylMcpServer::new(McpServerConfig::default());
    let tools = server.list_tools();
    assert!(tools.iter().any(|t| t.name == "yggdryl_models"));
    assert!(tools.iter().any(|t| t.name == "yggdryl_engine"));

    let rec_res = server
        .call_tool("yggdryl_models", json!({ "action": "recommend" }))
        .await
        .unwrap();
    assert!(!rec_res.is_error);
    let rec_val = rec_res.structured_content.unwrap();
    assert!(rec_val["count"].as_u64().unwrap() >= 1);

    let list_res = server
        .call_tool("yggdryl_models", json!({ "action": "list" }))
        .await
        .unwrap();
    assert!(!list_res.is_error);
    assert!(list_res.structured_content.unwrap()["count"].as_u64().unwrap() >= 1);

    let plan_res = server
        .call_tool(
            "yggdryl_models",
            json!({ "action": "plan", "model_id": "qwen3-30b-a3b-q4" }),
        )
        .await
        .unwrap();
    assert!(!plan_res.is_error);
    let plan_val = plan_res.structured_content.unwrap();
    assert_eq!(plan_val["geometry"]["is_moe"], true);
    assert!(
        plan_val["active_weight_bytes"].as_u64().unwrap()
            < plan_val["total_weight_bytes"].as_u64().unwrap()
    );

    // Inspect a safetensors header via `yggdryl_models` (`inspect_header`)
    let st_header = json!({
        "__metadata__": { "format": "pt" },
        "model.embed_tokens.weight": { "dtype": "BF16", "shape": [64, 64], "data_offsets": [0, 64] }
    });
    let st_json = serde_json::to_vec(&st_header).unwrap();
    let mut st_bytes = Vec::with_capacity(8 + st_json.len() + 64);
    st_bytes.extend_from_slice(&(st_json.len() as u64).to_le_bytes());
    st_bytes.extend_from_slice(&st_json);
    st_bytes.resize(8 + st_json.len() + 64, 0);
    let st_path = dir.path().join("inspect.safetensors");
    std::fs::write(&st_path, st_bytes).unwrap();
    let hdr_res = server
        .call_tool(
            "yggdryl_models",
            json!({
                "action": "inspect_header",
                "uri": st_path.to_string_lossy().replace('\\', "/")
            }),
        )
        .await
        .unwrap();
    assert!(!hdr_res.is_error);
    assert_eq!(hdr_res.structured_content.unwrap()["format"], "safetensors");

    let admit_res = server
        .call_tool(
            "yggdryl_engine",
            json!({
                "action": "admit",
                "model_id": "smollm2-135m-q4",
                "prompt_tokens": 512,
                "max_tokens": 128
            }),
        )
        .await
        .unwrap();
    assert!(!admit_res.is_error);

    let ledger_res = server
        .call_tool(
            "yggdryl_engine",
            json!({ "action": "ledger", "flex": true }),
        )
        .await
        .unwrap();
    assert!(!ledger_res.is_error);
    assert!(
        !ledger_res.structured_content.unwrap()["stores"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    let limits_res = server
        .call_tool(
            "yggdryl_engine",
            json!({ "action": "limits", "ram_reserve_bytes": 134_217_728u64 }),
        )
        .await
        .unwrap();
    assert!(!limits_res.is_error);

    let reset_limits = server
        .call_tool(
            "yggdryl_engine",
            json!({ "action": "limits", "reset": true }),
        )
        .await
        .unwrap();
    assert!(!reset_limits.is_error);

    let devices_res = server
        .call_tool("yggdryl_engine", json!({ "action": "devices" }))
        .await
        .unwrap();
    assert!(!devices_res.is_error);

    let rec_resource = server
        .read_resource("yggdryl://models/recommendations")
        .await
        .unwrap();
    assert_eq!(rec_resource[0].mime_type.as_deref(), Some("application/json"));
    assert!(rec_resource[0].text.as_ref().unwrap().contains("recommendations"));

    let ledger_resource = server
        .read_resource("yggdryl://engine/ledger")
        .await
        .unwrap();
    assert_eq!(ledger_resource[0].mime_type.as_deref(), Some("application/json"));
    assert!(ledger_resource[0].text.as_ref().unwrap().contains("stores"));

    let hw_resource = server
        .read_resource("yggdryl://hardware")
        .await
        .unwrap();
    let hw_json: Value = serde_json::from_str(hw_resource[0].text.as_ref().unwrap()).unwrap();
    assert!(hw_json.get("topology").is_some());
}
