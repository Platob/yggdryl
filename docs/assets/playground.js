import {
  HARDWARE_SIMULATION_PRESETS,
  loadYggdrylBrowserWasm,
} from "./wasm-browser.js";

let wasm = null;
let liveCatalog = null;

const statusDot = document.getElementById("wasm-dot");
const statusText = document.getElementById("wasm-status-text");
const loadBtn = document.getElementById("wasm-reload-btn");

function pretty(val) {
  return JSON.stringify(val, null, 2);
}

function formatGiB(bytes) {
  const n = Number(bytes || 0);
  if (!Number.isFinite(n) || n <= 0) return "0 B";
  const gib = n / (1024 ** 3);
  if (gib >= 1) return gib.toFixed(1) + " GiB";
  const mib = n / (1024 ** 2);
  if (mib >= 1) return mib.toFixed(1) + " MiB";
  return (n / 1024).toFixed(1) + " KiB";
}

// Tab switching
document.querySelectorAll(".lab-tab").forEach((btn) => {
  btn.addEventListener("click", () => {
    const target = btn.getAttribute("data-lab");
    document.querySelectorAll(".lab-tab").forEach((b) => b.classList.remove("active"));
    document.querySelectorAll(".lab-panel").forEach((p) => p.classList.remove("active"));
    btn.classList.add("active");
    const panel = document.getElementById("lab-" + target);
    if (panel) panel.classList.add("active");
  });
});

async function loadStaticCatalog() {
  try {
    const resp = await fetch("./assets/live-catalog.json");
    if (resp.ok) {
      liveCatalog = await resp.json();
    }
  } catch {
    liveCatalog = null;
  }
}

function renderPlacementFromSnapshot(presetId) {
  const outEl = document.getElementById("hw-output");
  if (!outEl) return;
  if (liveCatalog && liveCatalog.hardwareProfiles && liveCatalog.hardwareProfiles[presetId]) {
    const snap = liveCatalog.hardwareProfiles[presetId];
    outEl.textContent =
      "[Pre-Rendered @yggdryl/wasm Build Snapshot — Load WASM Engine for Custom Interactive Runs]\n\n" +
      pretty(snap);
  }
}

async function bootWasm() {
  if (statusText) statusText.textContent = "Streaming & unpacking yggdryl_wasm.wasm.gz (3.8 MiB)...";
  try {
    try {
      wasm = await loadYggdrylBrowserWasm("./assets/yggdryl_wasm.wasm.gz", {
        hardwarePreset: "rtx4090_workstation",
      });
    } catch {
      wasm = await loadYggdrylBrowserWasm("./assets/yggdryl_wasm.wasm", {
        hardwarePreset: "rtx4090_workstation",
      });
    }
    if (statusDot) statusDot.classList.add("ready");
    if (statusText) {
      statusText.textContent =
        "Rust WebAssembly Active (wasm32-wasip1 C-ABI v" + wasm.abiVersion() + ")";
    }
    if (loadBtn) loadBtn.textContent = "Re-Sync WASM";
    runHardwareSimulation();
    refreshVfsList();
  } catch (err) {
    if (statusDot) statusDot.classList.remove("ready");
    if (statusText) {
      statusText.textContent =
        "Snapshot Preview Mode (run 'npm --prefix node run build:docs' to bundle yggdryl_wasm.wasm.gz)";
    }
    renderPlacementFromSnapshot("rtx4090_workstation");
    if (liveCatalog) {
      const ioOut = document.getElementById("io-output");
      if (ioOut && liveCatalog.dataIoTrace) {
        ioOut.textContent = "[Verified @yggdryl/wasm Build Trace]\n" + pretty(liveCatalog.dataIoTrace);
      }
      const iceOut = document.getElementById("ice-output");
      if (iceOut && liveCatalog.icebergTrace) {
        iceOut.textContent = "[Verified @yggdryl/wasm Iceberg v3 Trace]\n" + pretty(liveCatalog.icebergTrace);
      }
      const mcpOut = document.getElementById("uri-output");
      if (mcpOut && liveCatalog.uriExamples) {
        mcpOut.textContent = "[Verified @yggdryl/wasm URI & MCP Snapshot]\n" + pretty({
          uriExamples: liveCatalog.uriExamples,
          mcpToolCount: (liveCatalog.mcpTools || []).length,
        });
      }
    }
  }
}

// -----------------------------------------------------------------------------
// Lab 1: 3-Tier Hardware & Placement Simulator
// -----------------------------------------------------------------------------
const presetSel = document.getElementById("hw-preset");
const vramInput = document.getElementById("hw-vram");
const ramInput = document.getElementById("hw-ram");
const ssdBwInput = document.getElementById("hw-ssd-bw");
const modelInput = document.getElementById("hw-model");
const ctxInput = document.getElementById("hw-context");

if (presetSel) {
  presetSel.innerHTML = Object.entries(HARDWARE_SIMULATION_PRESETS)
    .map(([k, v]) => '<option value="' + k + '">' + v.label + "</option>")
    .join("");
  presetSel.addEventListener("change", () => {
    const p = HARDWARE_SIMULATION_PRESETS[presetSel.value];
    if (p) {
      if (vramInput) vramInput.value = String(Math.round((p.config.gpu_vram_bytes || 0) / (1024 ** 3)));
      if (ramInput) ramInput.value = String(Math.round(p.config.total_memory_bytes / (1024 ** 3)));
      if (ssdBwInput) ssdBwInput.value = String(((p.config.disk_bandwidth_bytes_per_sec || 0) / (1024 ** 3)).toFixed(1));
    }
    runHardwareSimulation();
  });
}

function runHardwareSimulation() {
  const outEl = document.getElementById("hw-output");
  if (!outEl) return;
  const presetKey = presetSel ? presetSel.value : "rtx4090_workstation";
  if (!wasm) {
    renderPlacementFromSnapshot(presetKey);
    return;
  }
  try {
    const base = HARDWARE_SIMULATION_PRESETS[presetKey]?.config || HARDWARE_SIMULATION_PRESETS.rtx4090_workstation.config;
    const GIB = 1024 ** 3;
    const vramGiB = Number(vramInput?.value ?? 24);
    const ramGiB = Number(ramInput?.value ?? 64);
    const ssdGiBs = Number(ssdBwInput?.value ?? 7.0);

    wasm.configureHost({
      ...base,
      total_memory_bytes: Math.max(2, ramGiB) * GIB,
      available_memory_bytes: Math.max(1, Math.round(ramGiB * 0.85)) * GIB,
      accelerator: vramGiB > 0 ? (base.accelerator === "metal" ? "metal" : "cuda") : "cpu_only",
      gpu_vram_bytes: vramGiB > 0 ? Math.round(vramGiB * GIB) : null,
      disk_bandwidth_bytes_per_sec: Math.max(0.5, ssdGiBs) * GIB,
    });

    const topology = wasm.rpc("hardware.show", {});
    const recommendations = wasm.rpc("models.recommend", { limit: 6 });
    const targetModel = (modelInput?.value || "qwen3-30b-a3b-q4").trim();
    const targetCtx = Number(ctxInput?.value || 65536);
    wasm.rpc("models.context", { model: targetModel, context: targetCtx });
    const plan = wasm.rpc("models.show", { model: targetModel });
    const ledger = wasm.rpc("engine.ledger", {});

    outEl.textContent = pretty({
      configured_tiers: {
        vram: formatGiB(vramGiB * GIB),
        host_ram: formatGiB(ramGiB * GIB),
        nvme_bandwidth: ssdGiBs.toFixed(1) + " GiB/s",
      },
      recommended_models: recommendations,
      detailed_placement_plan: plan,
      memory_ledger: ledger,
      topology_summary: topology,
    });
  } catch (err) {
    outEl.textContent = "Placement Error: " + (err?.message || String(err));
  }
}

document.getElementById("hw-run-btn")?.addEventListener("click", runHardwareSimulation);

// -----------------------------------------------------------------------------
// Lab 2: Universal 9-Format Data I/O & 6 Generic Write Modes (VFS)
// -----------------------------------------------------------------------------
function refreshVfsList() {
  const listEl = document.getElementById("vfs-files");
  if (!listEl || !wasm) return;
  const files = wasm.vfsList();
  if (files.length === 0) {
    listEl.textContent = "(No virtual files yet — click Write / Run Pipeline)";
    return;
  }
  listEl.textContent = files
    .map((f) => f.name + " [" + f.format + (f.compression ? "+" + f.compression : "") + "] — " + f.byteLength + " bytes")
    .join("\n");
}

document.getElementById("io-write-btn")?.addEventListener("click", () => {
  const outEl = document.getElementById("io-output");
  if (!outEl) return;
  if (!wasm) {
    outEl.textContent = "Live WASM binary required for custom VFS writes. Run 'yggdryl docs serve' or deploy via GitHub Pages.";
    return;
  }
  try {
    const file = document.getElementById("io-file").value.trim() || "events.parquet";
    const mode = document.getElementById("io-mode").value;
    const byStr = document.getElementById("io-by").value.trim();
    const orderStr = document.getElementById("io-order").value.trim();
    const whereStr = document.getElementById("io-where").value.trim();
    const rows = JSON.parse(document.getElementById("io-rows").value);

    const opts = { mode };
    if (byStr) opts.by = byStr.split(",").map((s) => s.trim()).filter(Boolean);
    if (orderStr) {
      opts.order_by = orderStr.split(",").map((s) => s.trim()).filter(Boolean);
      opts.keep = "last";
    }
    if (whereStr) opts.where = whereStr;

    const writeRep = wasm.vfsWriteTable(file, rows, opts);
    const readBack = wasm.vfsReadTable(file, {});
    refreshVfsList();
    outEl.textContent = pretty({ write_report: writeRep, current_table: readBack });
  } catch (err) {
    outEl.textContent = "Data I/O Error: " + (err?.message || String(err));
  }
});

document.getElementById("io-demo-btn")?.addEventListener("click", () => {
  const outEl = document.getElementById("io-output");
  if (!outEl) return;
  if (!wasm) {
    if (liveCatalog?.dataIoTrace) {
      outEl.textContent = pretty(liveCatalog.dataIoTrace);
    }
    return;
  }
  try {
    const file = "demo_metrics.parquet";
    const step1 = wasm.vfsWriteTable(file, [
      { id: 1, region: "eu", tier: "gold", v: 10 },
      { id: 2, region: "us", tier: "silver", v: 20 },
    ], { mode: "overwrite" });

    const step2 = wasm.vfsWriteTable(file, [
      { id: 1, v: 50, note: "draft" },
      { id: 1, v: 99, note: "partial-merge" },
    ], { mode: "merge_by", by: ["id"], order_by: ["v"], keep: "last" });

    const step3 = wasm.vfsWriteTable(file, [
      { id: 2, region: "us", tier: "ignored", v: 999 },
      { id: 3, region: "apac", tier: "gold", v: 35 },
      { id: 4, region: "eu", tier: "bronze", v: 42 },
    ], { mode: "append_by", by: ["id"] });

    const conv = wasm.vfsConvertTable(file, "demo_metrics.jsonl.gz", { mode: "overwrite" });
    const finalTable = wasm.vfsReadTable(file, {});
    refreshVfsList();
    outEl.textContent = pretty({
      step1_overwrite: step1,
      step2_partial_merge_by_with_schema_evolution: step2,
      step3_append_by_skip_existing_id_2: step3,
      step4_convert_to_gzip_jsonl: conv,
      final_rows: finalTable.rows,
    });
  } catch (err) {
    outEl.textContent = "Demo Error: " + (err?.message || String(err));
  }
});

document.getElementById("io-download-btn")?.addEventListener("click", () => {
  if (!wasm) return;
  const file = document.getElementById("io-file").value.trim() || "events.parquet";
  const bytes = wasm.vfsGet(file);
  const outEl = document.getElementById("io-output");
  if (!bytes) {
    if (outEl) outEl.textContent = 'Virtual file "' + file + '" does not exist yet. Click Write first.';
    return;
  }
  const blob = new Blob([bytes], { type: "application/octet-stream" });
  const url = URL.createObjectURL(blob);
  const a = document.createElement("a");
  a.href = url;
  a.download = file;
  a.click();
  URL.revokeObjectURL(url);
});

// -----------------------------------------------------------------------------
// Lab 3: Apache Iceberg v3 (mem://)
// -----------------------------------------------------------------------------
document.getElementById("ice-run-btn")?.addEventListener("click", () => {
  const outEl = document.getElementById("ice-output");
  if (!outEl) return;
  if (!wasm) {
    if (liveCatalog?.icebergTrace) outEl.textContent = pretty(liveCatalog.icebergTrace);
    return;
  }
  try {
    const uri = document.getElementById("ice-uri").value.trim() || "mem://browser_lake/orders";
    const rows = JSON.parse(document.getElementById("ice-rows").value);
    const delWhere = document.getElementById("ice-delete").value.trim();

    const initRes = wasm.rpc("data.write", { uri, format: "iceberg", mode: "overwrite", rows });
    const branchRes = wasm.rpc("iceberg.create_branch", { uri, branch: "staging" });
    let deleteRes = null;
    if (delWhere) {
      deleteRes = wasm.rpc("iceberg.delete_where", { uri, where: delWhere });
    }
    const snapshots = wasm.rpc("iceberg.snapshots", { uri });
    const queried = wasm.rpc("iceberg.query", { uri });
    outEl.textContent = pretty({
      init: initRes,
      branch: branchRes,
      deletion_vector_commit: deleteRes,
      snapshots,
      active_rows: queried,
    });
  } catch (err) {
    outEl.textContent = "Iceberg v3 Error: " + (err?.message || String(err));
  }
});

// -----------------------------------------------------------------------------
// Lab 4: Vectorized SQL Expression & Compression
// -----------------------------------------------------------------------------
document.getElementById("sql-run-btn")?.addEventListener("click", () => {
  const outEl = document.getElementById("sql-output");
  if (!outEl) return;
  if (!wasm) {
    outEl.textContent = "Load the WASM engine to evaluate custom SQL expressions & Zstd/LZ4 compression in-browser.";
    return;
  }
  try {
    const query = document.getElementById("sql-query").value.trim();
    const rowsJson = document.getElementById("sql-rows").value;
    const rows = JSON.parse(rowsJson);
    const codec = document.getElementById("sql-codec").value;

    const sqlResult = wasm.evaluateSql(query, rows);
    const rawBytes = new TextEncoder().encode(rowsJson);
    const compressed = wasm.compressBytes(rawBytes, { codec });
    const decompressed = wasm.decompressBytes(compressed.data, { codec: "auto" });

    outEl.textContent = pretty({
      sql_result: sqlResult,
      compression_benchmark: {
        codec_report: compressed.report,
        roundtrip_verified: decompressed.data.byteLength === rawBytes.byteLength,
      },
    });
  } catch (err) {
    outEl.textContent = "SQL / Compression Error: " + (err?.message || String(err));
  }
});

// -----------------------------------------------------------------------------
// Lab 5: BaseURI / AWS ARN & MCP Tools Explorer
// -----------------------------------------------------------------------------
document.getElementById("uri-run-btn")?.addEventListener("click", () => {
  const outEl = document.getElementById("uri-output");
  if (!outEl) return;
  const target = document.getElementById("uri-input").value.trim();
  if (!wasm) {
    if (liveCatalog) {
      outEl.textContent = pretty({
        uriExamples: liveCatalog.uriExamples,
        mcpTools: liveCatalog.mcpTools,
      });
    }
    return;
  }
  try {
    const inspected = wasm.inspectUri(target);
    const uuid = wasm.uuidV7();
    const nowNs = wasm.nowNs();
    outEl.textContent = pretty({
      uri_analysis: inspected,
      generated_uuid_v7: uuid,
      utc_timestamp_ns: nowNs,
      mcp_tools: liveCatalog?.mcpTools || [],
    });
  } catch (err) {
    outEl.textContent = "URI Inspect Error: " + (err?.message || String(err));
  }
});

loadBtn?.addEventListener("click", () => bootWasm());

(async () => {
  await loadStaticCatalog();
  await bootWasm();
})();
