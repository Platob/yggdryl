import {
  HARDWARE_SIMULATION_PRESETS,
  loadYggdrylBrowserWasm,
} from "./wasm-browser.js";

let wasm = null;
let liveCatalog = window.__YGGDRYL_INITIAL_CATALOG__ || null;
let activePresetKey = "apple_m4_max_64g";
let activeSubTab = "explore"; // 'explore' | 'yours'
let activeFamily = "all";
let activeFilterTag = "popular"; // 'popular' | 'moe' | 'reasoning' | 'finetunes' | 'aws'
let sortMode = "recommended"; // 'recommended' | 'speed' | 'size'
let selectedPickId = null;
let expandedRowIds = new Set();
let remoteHfHits = [];
let liveAwsModels = [];
let hfSearchTimer = null;

function getAwsCloudBadge(spec, entry) {
  const locKind = String(spec?.location?.kind || entry?.location?.kind || "").toLowerCase();
  const provider = String(spec?.provider || entry?.provider || "").toLowerCase();
  const id = String(spec?.id || entry?.id || "").toLowerCase();
  if (
    locKind === "aws_sagemaker" ||
    provider.includes("sagemaker") ||
    id.startsWith("sagemaker:")
  ) {
    return "☁️ AWS SageMaker";
  }
  if (
    locKind === "aws_bedrock" ||
    provider.includes("bedrock") ||
    provider === "aws" ||
    id.startsWith("bedrock:") ||
    id.startsWith("anthropic.") ||
    id.startsWith("amazon.") ||
    id.startsWith("us.anthropic.") ||
    id.startsWith("eu.anthropic.") ||
    id.startsWith("us.amazon.")
  ) {
    return "☁️ AWS Bedrock";
  }
  return "";
}

// Curated Hugging Face metadata enrichment (downloads/mo, author org, quant count, tags)
const HF_CATALOG_ENRICHMENT = {
  "qwen3-235b-a22b-q4": { downloads: "4.8M / mo", author: "Qwen", quants: 14, best: "Q4_K_M", tags: ["popular", "moe", "reasoning"] },
  "qwen3-30b-a3b-q4":   { downloads: "15.9M / mo", author: "Qwen", quants: 13, best: "Q4_K_M", tags: ["popular", "moe"] },
  "qwen3-30b-a3b-q8":   { downloads: "15.9M / mo", author: "Qwen", quants: 13, best: "Q8_0", tags: ["popular", "moe"] },
  "nemotron3-30b-a3b-q4": { downloads: "6.1M / mo", author: "nvidia", quants: 11, best: "Q4_K_M", tags: ["popular", "moe", "reasoning"] },
  "qwen3-32b-q4":       { downloads: "9.2M / mo", author: "unsloth", quants: 12, best: "Q4_K_M", tags: ["popular", "reasoning"] },
  "qwen3-14b-q4":       { downloads: "6.4M / mo", author: "bartowski", quants: 11, best: "Q4_K_M", tags: ["popular", "reasoning"] },
  "qwen3-8b-q8":        { downloads: "11.3M / mo", author: "Qwen", quants: 10, best: "Q8_0", tags: ["popular", "finetunes"] },
  "qwen3-8b-q4":        { downloads: "14.1M / mo", author: "Qwen", quants: 13, best: "Q4_K_M", tags: ["popular"] },
  "qwen3-4b-q4":        { downloads: "5.1M / mo", author: "Qwen", quants: 9, best: "Q4_K_M", tags: ["popular"] },
  "deepseek-v3-671b-a37b-q4": { downloads: "3.4M / mo", author: "unsloth", quants: 11, best: "UD-IQ1_S", tags: ["popular", "moe", "reasoning"] },
  "deepseek-r1-70b-q4": { downloads: "8.7M / mo", author: "unsloth", quants: 14, best: "Q4_K_M", tags: ["popular", "reasoning", "finetunes"] },
  "llama-3.3-70b-q4":   { downloads: "12.6M / mo", author: "bartowski", quants: 16, best: "Q4_K_M", tags: ["popular", "finetunes"] },
  "llama3-8b-q4":       { downloads: "9.8M / mo", author: "bartowski", quants: 12, best: "Q4_K_M", tags: ["popular"] },
  "llama-3.2-3b-q4":    { downloads: "7.9M / mo", author: "bartowski", quants: 10, best: "Q8_0", tags: ["popular"] },
  "mistral-large-123b-q4": { downloads: "2.8M / mo", author: "mistralai", quants: 10, best: "MXFP4", tags: ["popular", "reasoning"] },
  "mistral-nemo-12b-q4": { downloads: "5.7M / mo", author: "mistralai", quants: 12, best: "Q4_K_M", tags: ["popular", "finetunes"] },
  "gemma3-27b-q4":      { downloads: "6.9M / mo", author: "google", quants: 12, best: "Q4_K_M", tags: ["popular", "finetunes"] },
  "gemma-3-27b-q4":     { downloads: "6.9M / mo", author: "google", quants: 12, best: "Q4_K_M", tags: ["popular", "finetunes"] },
  "phi-4-14b-q4":       { downloads: "4.2M / mo", author: "microsoft", quants: 10, best: "Q4_K_M", tags: ["popular", "reasoning"] },
  "smollm2-135m-q4":    { downloads: "3.1M / mo", author: "HuggingFaceTB", quants: 8, best: "Q4_K_M", tags: ["popular"] },
};

function getFamilyLogoSvg(familyRaw) {
  const f = String(familyRaw || "").toLowerCase();
  if (f.includes("mistral")) {
    return '<svg viewBox="0 0 36 36" fill="none"><rect x="4" y="6" width="6" height="6" fill="#fbbf24"/><rect x="26" y="6" width="6" height="6" fill="#fbbf24"/><rect x="4" y="12" width="12" height="6" fill="#f97316"/><rect x="20" y="12" width="12" height="6" fill="#f97316"/><rect x="4" y="18" width="28" height="6" fill="#ef4444"/><rect x="4" y="24" width="8" height="6" fill="#dc2626"/><rect x="14" y="24" width="8" height="6" fill="#dc2626"/><rect x="24" y="24" width="8" height="6" fill="#dc2626"/></svg>';
  }
  if (f.includes("llama") || f.includes("meta")) {
    return '<svg viewBox="0 0 36 36" fill="none"><path d="M18 19.5C15.2 15 12.2 12 8.8 12C5.5 12 3.5 14.7 3.5 18.3C3.5 22.1 5.7 24.5 8.8 24.5C11.8 24.5 14.6 22.1 18 16.8C21.4 22.1 24.2 24.5 27.2 24.5C30.3 24.5 32.5 22.1 32.5 18.3C32.5 14.7 30.5 12 27.2 12C23.8 12 20.8 15 18 19.5Z" stroke="#0ea5e9" stroke-width="3.4" stroke-linecap="round" stroke-linejoin="round"/></svg>';
  }
  if (f.includes("deep")) {
    return '<svg viewBox="0 0 36 36" fill="none"><path d="M6 20C6 13.5 11.5 9 18.5 9C24.5 9 29 12.8 30.2 17.8C31.8 17.2 33.2 16 34 14.5C33.8 18.5 31.6 21.2 28.8 22.2C27.2 25.8 23.2 28 18.2 28C11.4 28 6 24.8 6 20Z" fill="#3b82f6"/><circle cx="22.5" cy="15.5" r="1.7" fill="#eff6ff"/></svg>';
  }
  if (f.includes("gemma") || f.includes("google") || f.includes("nemotron") || f.includes("nvidia")) {
    return '<svg viewBox="0 0 36 36" fill="none"><path d="M18 4L29 15L18 32L7 15L18 4Z" stroke="#38bdf8" stroke-width="2.8" fill="rgba(56,189,248,0.16)"/><path d="M7 15H29M18 4L13 15L18 32L23 15L18 4Z" stroke="#34d399" stroke-width="1.8"/></svg>';
  }
  if (f.includes("phi") || f.includes("smol")) {
    return '<svg viewBox="0 0 36 36" fill="none"><circle cx="18" cy="18" r="11" stroke="#34d399" stroke-width="3"/><path d="M18 5V31" stroke="#38bdf8" stroke-width="3" stroke-linecap="round"/></svg>';
  }
  return '<svg viewBox="0 0 36 36" fill="none"><path d="M18 4L29.5 11V25L18 32L6.5 25V11L18 4Z" stroke="#818cf8" stroke-width="2.8" fill="rgba(129,140,248,0.14)"/><path d="M18 9L25.5 22H10.5L18 9Z" stroke="#a78bfa" stroke-width="2.2" stroke-linejoin="round"/><path d="M18 27L10.5 14H25.5L18 27Z" stroke="#6366f1" stroke-width="2.2" stroke-linejoin="round"/></svg>';
}

function escapeHtml(s) {
  return String(s ?? "")
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;");
}

function formatGB(bytes) {
  const n = Number(bytes || 0);
  if (!Number.isFinite(n) || n <= 0) return "0.1 GB";
  const gb = n / 1e9;
  if (gb >= 100) return Math.round(gb) + " GB";
  if (gb >= 10) return gb.toFixed(1) + " GB";
  if (gb >= 1) return gb.toFixed(2).replace(/0$/, "") + " GB";
  return Math.max(0.1, n / 1e6).toFixed(0) + " MB";
}

function formatQuantTag(precision) {
  const p = String(precision || "q4_k_m").toUpperCase();
  if (p.includes("8")) return { bits: "8-bit", code: p };
  if (p.includes("6")) return { bits: "6-bit", code: p };
  if (p.includes("2")) return { bits: "2-bit", code: p };
  if (p.includes("3")) return { bits: "3-bit", code: p };
  if (p.includes("16")) return { bits: "16-bit", code: p };
  return { bits: "4-bit", code: p };
}

function formatSpecBadge(method) {
  const m = String(method || "").toLowerCase();
  if (m.includes("flash")) return "DFlash 2";
  if (m.includes("mtp")) return "MTP";
  if (m.includes("lookup") || m.includes("ngram")) return "PromptLookup";
  return "";
}

function describeResidency(plan, totalCapacityBytes) {
  const kind = String(plan?.mode?.kind || plan?.residency_mode || "whole_in_device").toLowerCase();
  const vram = Number(plan?.vram_bytes || 0);
  const ram = Number(plan?.host_ram_bytes || 0);
  const ssd = Number(plan?.ssd_streamed_bytes || 0);
  const totalFootprint = Math.max(1, vram + ram + ssd);

  if (kind === "unfit") {
    return { label: "Streams from SSD", pct: 32, dashed: true, footprintBytes: totalFootprint };
  }
  if (kind.includes("ssd")) {
    const fastRatio = Math.min(82, Math.max(24, Math.round(((vram + ram) / totalFootprint) * 100)));
    return { label: "Streams from SSD", pct: fastRatio, dashed: false, footprintBytes: totalFootprint };
  }
  if (kind.includes("device_plus_host_ram")) {
    const ratio = totalCapacityBytes > 0 ? Math.min(94, Math.max(45, Math.round((totalFootprint / totalCapacityBytes) * 100))) : 72;
    return { label: "VRAM + Host RAM", pct: ratio, dashed: ratio > 82, footprintBytes: totalFootprint };
  }
  const usagePct = totalCapacityBytes > 0 ? Math.round((totalFootprint / totalCapacityBytes) * 100) : 65;
  if (usagePct > 84) {
    return { label: "Fits in memory", pct: Math.min(78, usagePct), dashed: true, footprintBytes: totalFootprint };
  }
  return { label: "Fits in memory", pct: 100, dashed: false, footprintBytes: totalFootprint };
}

function cleanDisplayName(spec) {
  const raw = String(spec?.display_name || spec?.id || "Model");
  return raw.replace(/\s*\([^)]*GGUF\)\s*/i, "").trim();
}

// Navigation & Chrome Interactions
const appRoot = document.getElementById("ygg-app");
document.getElementById("rail-collapse-btn")?.addEventListener("click", () => {
  appRoot?.classList.toggle("collapsed");
});

function switchView(viewId) {
  document.querySelectorAll(".rail-item[data-view]").forEach((btn) => {
    btn.classList.toggle("active", btn.getAttribute("data-view") === viewId);
  });
  document.querySelectorAll(".ygg-view").forEach((v) => {
    v.classList.toggle("active", v.id === "view-" + viewId);
  });
  if (history.replaceState) {
    history.replaceState(null, "", viewId === "models" ? "./index.html" : "#" + viewId);
  }
}

document.querySelectorAll(".rail-item[data-view]").forEach((btn) => {
  btn.addEventListener("click", () => {
    const v = btn.getAttribute("data-view");
    if (v) switchView(v);
  });
});

const initialHash = (location.hash || "").replace(/^#/, "").trim();
if (["models", "connections", "chat", "data", "engine"].includes(initialHash)) {
  switchView(initialHash);
}

// Install OS pill switcher (macOS/Linux vs Windows PowerShell)
document.querySelectorAll("[data-install-os]").forEach((btn) => {
  btn.addEventListener("click", () => {
    const osKey = btn.getAttribute("data-install-os");
    document.querySelectorAll("[data-install-os]").forEach((b) =>
      b.classList.toggle("active", b.getAttribute("data-install-os") === osKey)
    );
    const cmdCode = document.getElementById("quick-install-code");
    const copyBtn = document.getElementById("quick-install-copy");
    const cmd = osKey === "win"
      ? "irm https://platob.github.io/yggdryl/install.ps1 | iex"
      : "curl -fsSL https://platob.github.io/yggdryl/install.sh | sh";
    if (cmdCode) cmdCode.textContent = cmd;
    if (copyBtn) copyBtn.setAttribute("data-copy-text", cmd);
  });
});

// Explore vs Your models toggle
document.querySelectorAll("[data-subtab]").forEach((btn) => {
  btn.addEventListener("click", () => {
    activeSubTab = btn.getAttribute("data-subtab") || "explore";
    document.querySelectorAll("[data-subtab]").forEach((b) =>
      b.classList.toggle("active", b.getAttribute("data-subtab") === activeSubTab)
    );
    document.getElementById("models-explore-pane").style.display = activeSubTab === "explore" ? "block" : "none";
    document.getElementById("models-yours-pane").style.display = activeSubTab === "yours" ? "block" : "none";
  });
});

// Supported families dropdown
const famBtn = document.getElementById("families-btn");
const famPopover = document.getElementById("families-popover");
famBtn?.addEventListener("click", (e) => {
  e.stopPropagation();
  famPopover?.classList.toggle("open");
});
document.addEventListener("click", () => famPopover?.classList.remove("open"));
document.querySelectorAll("[data-family]").forEach((opt) => {
  opt.addEventListener("click", () => {
    activeFamily = opt.getAttribute("data-family") || "all";
    document.querySelectorAll("[data-family]").forEach((o) =>
      o.classList.toggle("active", o.getAttribute("data-family") === activeFamily)
    );
    const labelSpan = document.getElementById("families-btn-label");
    if (labelSpan) {
      const firstSpan = opt.querySelector("span");
      labelSpan.textContent = activeFamily === "all" ? "Supported families" : "Family: " + (firstSpan ? firstSpan.textContent.trim() : activeFamily);
    }
    renderModelsScreen();
  });
});

// Popular / MoE / Reasoning / Finetunes filter pills
document.querySelectorAll("[data-tag-filter]").forEach((pill) => {
  pill.addEventListener("click", () => {
    activeFilterTag = pill.getAttribute("data-tag-filter") || "popular";
    document.querySelectorAll("[data-tag-filter]").forEach((p) =>
      p.classList.toggle("active", p.getAttribute("data-tag-filter") === activeFilterTag)
    );
    renderModelsScreen();
  });
});

// Sort button
document.getElementById("sort-models-btn")?.addEventListener("click", () => {
  const order = ["recommended", "speed", "size"];
  sortMode = order[(order.indexOf(sortMode) + 1) % order.length];
  const btn = document.getElementById("sort-models-btn");
  if (btn) {
    btn.textContent = sortMode === "recommended" ? "⇅ Rank" : sortMode === "speed" ? "⇅ Speed" : "⇅ Size";
  }
  renderModelsScreen();
});

// Hardware Settings Modal
const hwModal = document.getElementById("hw-modal");
const openHwModal = () => hwModal?.classList.add("open");
const closeHwModal = () => hwModal?.classList.remove("open");
document.getElementById("rail-gear-btn")?.addEventListener("click", openHwModal);
document.getElementById("machine-switch-btn")?.addEventListener("click", openHwModal);
document.getElementById("hw-modal-close")?.addEventListener("click", closeHwModal);
hwModal?.addEventListener("click", (e) => { if (e.target === hwModal) closeHwModal(); });

const presetSelect = document.getElementById("modal-preset-select");
if (presetSelect) {
  presetSelect.innerHTML = Object.entries(HARDWARE_SIMULATION_PRESETS)
    .map(([k, p]) => '<option value="' + k + '">' + escapeHtml(p.label) + "</option>")
    .join("");
  presetSelect.value = activePresetKey;
}

document.getElementById("modal-apply-btn")?.addEventListener("click", () => {
  if (presetSelect) {
    activePresetKey = presetSelect.value;
    if (wasm) {
      wasm.applyHardwarePreset(activePresetKey);
    }
    syncMachineHeader();
    renderModelsScreen();
    renderEngineScreen();
  }
  closeHwModal();
});

function syncMachineHeader() {
  const p = HARDWARE_SIMULATION_PRESETS[activePresetKey] || HARDWARE_SIMULATION_PRESETS.apple_m4_max_64g;
  const nameEl = document.getElementById("mach-name");
  const chipEl = document.getElementById("mach-chip");
  const memEl = document.getElementById("mach-mem");
  const diskEl = document.getElementById("mach-disk");
  if (nameEl) nameEl.textContent = p.machineName;
  if (chipEl) chipEl.textContent = p.chipLabel;
  if (memEl) memEl.textContent = p.memoryLabel;
  if (diskEl) diskEl.textContent = p.diskLabel;
}

// Live Hugging Face Hub Search + Local Filter
const searchInput = document.getElementById("hf-search-input");
searchInput?.addEventListener("input", () => {
  renderModelsScreen();
  const q = searchInput.value.trim();
  if (hfSearchTimer) clearTimeout(hfSearchTimer);
  if (q.length < 3) {
    remoteHfHits = [];
    return;
  }
  hfSearchTimer = setTimeout(() => queryLiveHuggingFace(q), 340);
});

function stripHfPrefix(raw) {
  let s = String(raw || "").trim();
  if (s.toLowerCase().startsWith("https://huggingface.co/")) {
    s = s.slice("https://huggingface.co/".length);
  } else if (s.toLowerCase().startsWith("http://huggingface.co/")) {
    s = s.slice("http://huggingface.co/".length);
  } else if (s.toLowerCase().startsWith("hf://")) {
    s = s.slice("hf://".length);
  }
  return s.trim();
}

async function queryLiveHuggingFace(rawQuery) {
  try {
    const cleanQ = stripHfPrefix(rawQuery);
    const url = "https://huggingface.co/api/models?search=" + encodeURIComponent(cleanQ) + "&filter=gguf&sort=downloads&direction=-1&limit=8";
    const resp = await fetch(url);
    if (!resp.ok) return;
    const items = await resp.json();
    if (!Array.isArray(items)) return;

    const preset = HARDWARE_SIMULATION_PRESETS[activePresetKey] || HARDWARE_SIMULATION_PRESETS.apple_m4_max_64g;
    const memCap = preset.config.total_memory_bytes;
    const bwBytes = preset.config.accelerator === "cuda" ? 720e9 : preset.config.accelerator === "metal" ? 400e9 : 64e9;

    remoteHfHits = items.map((item) => {
      const repoId = String(item.id || item.modelId || "hf/model");
      const [author, repoName] = repoId.includes("/") ? repoId.split("/") : ["hf", repoId];
      const bMatch = /(\d+(?:\.\d+)?)\s*[bB]\b/.exec(repoName || "");
      const paramsB = bMatch ? Math.max(0.5, Number(bMatch[1])) : 8;
      const weightBytes = Math.round(paramsB * 0.58 * 1e9);
      const fitsInMem = weightBytes <= memCap * 0.88;
      const estSpeed = fitsInMem
        ? Math.max(6, Math.min(140, Math.round((bwBytes / Math.max(1e9, weightBytes)) * 0.58)))
        : Math.max(3, Math.round(((preset.config.disk_bandwidth_bytes_per_sec || 5e9) / Math.max(1e9, weightBytes)) * 2.2));
      const dlCount = Number(item.downloads || 0);
      const dlLabel = dlCount >= 1e6 ? (dlCount / 1e6).toFixed(1) + "M / mo" : dlCount >= 1e3 ? (dlCount / 1e3).toFixed(0) + "K / mo" : dlCount + " / mo";

      return {
        isRemoteHf: true,
        spec: {
          id: repoId,
          display_name: repoName || repoId,
          family: repoId.toLowerCase(),
          precision: "q4_k_m",
          location: { repo_id: repoId },
        },
        plan: {
          estimated_decode_tok_per_sec: estSpeed,
          vram_bytes: fitsInMem ? weightBytes : 0,
          host_ram_bytes: 0,
          ssd_streamed_bytes: fitsInMem ? 0 : weightBytes,
          served_context_tokens: 32768,
          native_context_tokens: 131072,
          kv_precision: "q8_0",
          speculative_method: "prompt_lookup",
          mode: { kind: fitsInMem ? "whole_in_device" : "streamed_from_ssd" },
          summary: repoId + " (live Hugging Face GGUF repository)",
        },
        hfMeta: {
          downloads: dlLabel,
          author,
          quants: 8,
          best: "Q4_K_M",
          tags: ["popular", "finetunes"],
        },
      };
    });
    renderModelsScreen();
  } catch {
    // Offline or CORS restricted — keep local WASM catalog seamlessly
  }
}

function getActiveModelsAndPicks() {
  const preset = HARDWARE_SIMULATION_PRESETS[activePresetKey] || HARDWARE_SIMULATION_PRESETS.apple_m4_max_64g;
  const totalCap = preset.config.total_memory_bytes;

  if (wasm) {
    const recRes = wasm.rpc("models.recommend", { limit: 3 });
    const listRes = wasm.rpc("models.list", { all: true, sort: "intelligence" });
    return {
      picks: recRes.recommendations || [],
      models: listRes.models || [],
      totalCap,
    };
  }

  const snap = liveCatalog?.hardwareProfiles?.[activePresetKey] || liveCatalog?.hardwareProfiles?.apple_m4_max_64g || liveCatalog?.hardwareProfiles?.rtx4090_workstation;
  const recs = snap?.recommendations || [];
  const allSnapModels = snap?.allModels || recs.map((r) => ({ spec: r.spec, plan: r.plan }));
  return {
    picks: recs.slice(0, 3),
    models: allSnapModels,
    totalCap,
  };
}

function renderModelsScreen() {
  const picksEl = document.getElementById("picks-grid");
  const drawerEl = document.getElementById("pick-drawer");
  const listEl = document.getElementById("hf-models-list");
  const yoursEl = document.getElementById("yours-models-list");
  if (!picksEl || !listEl) return;

  const { picks, models, totalCap } = getActiveModelsAndPicks();
  const query = (searchInput?.value || "").trim().toLowerCase();

  if (picks.length > 0) {
    picksEl.innerHTML = picks.slice(0, 3).map((rec, idx) => {
      const spec = rec.spec || {};
      const plan = rec.plan || {};
      const id = String(spec.id || plan.model_id || "model-" + idx);
      const title = cleanDisplayName(spec);
      const qTag = formatQuantTag(spec.precision);
      const speed = Math.max(1, Math.round(Number(plan.estimated_decode_tok_per_sec || 25)));
      const specBadge = formatSpecBadge(plan.speculative_method);
      const res = describeResidency(plan, totalCap);
      const isSel = selectedPickId === id;

      return '<div class="pick-card' + (isSel ? " selected" : "") + '" data-pick-id="' + escapeHtml(id) + '">' +
        '<div>' +
          '<div class="pick-top">' +
            '<div class="pick-ident">' +
              '<div class="model-logo">' + getFamilyLogoSvg(spec.family || id) + '</div>' +
              '<div style="min-width:0">' +
                '<div class="pick-name">' + escapeHtml(title) + '</div>' +
                '<div class="pick-quant"><strong>' + escapeHtml(qTag.bits) + '</strong> ' + escapeHtml(qTag.code) + '</div>' +
              '</div>' +
            '</div>' +
            '<span class="rank-badge">' + (idx + 1) + '</span>' +
          '</div>' +
        '</div>' +
        '<div>' +
          '<div class="pick-mid">' +
            '<span class="pick-speed">Est. ' + speed + ' tok/s</span>' +
            (specBadge ? '<span class="spec-pill">⚡ ' + escapeHtml(specBadge) + '</span>' : '') +
          '</div>' +
          '<div class="residency-track' + (res.dashed ? " dashed-tail" : "") + '">' +
            '<div class="residency-fill" style="width:' + res.pct + '%"></div>' +
          '</div>' +
          '<div class="pick-foot">' +
            '<span class="pick-fit-label">' + escapeHtml(res.label) + '</span>' +
            '<span class="pick-size-label">' + escapeHtml(formatGB(res.footprintBytes)) + '</span>' +
          '</div>' +
        '</div>' +
      '</div>';
    }).join("");

    picksEl.querySelectorAll("[data-pick-id]").forEach((card) => {
      card.addEventListener("click", () => {
        const id = card.getAttribute("data-pick-id");
        selectedPickId = selectedPickId === id ? null : id;
        renderModelsScreen();
      });
    });
  }

  if (drawerEl) {
    const activePick = picks.find((p) => String(p.spec?.id || p.plan?.model_id) === selectedPickId);
    if (activePick) {
      const s = activePick.spec || {};
      const pl = activePick.plan || {};
      const pullCmd = "yggdryl pull " + s.id + " --context " + Math.round(Number(pl.served_context_tokens || 65536) / 1024) + "K";
      drawerEl.classList.add("open");
      drawerEl.innerHTML =
        '<div style="display:flex;justify-content:space-between;align-items:center;margin-bottom:10px;flex-wrap:wrap;gap:8px">' +
          '<strong>3-Tier Placement Plan — ' + escapeHtml(cleanDisplayName(s)) + '</strong>' +
          '<span style="font-family:var(--app-mono);font-size:12px;color:var(--app-cyan-bright)">Context: ' +
            Math.round(Number(pl.served_context_tokens || 32768) / 1024) + 'K of ' +
            Math.round(Number(pl.native_context_tokens || 131072) / 1024) + 'K @ ' + escapeHtml(String(pl.kv_precision || "q8_0").toUpperCase()) +
          '</span>' +
        '</div>' +
        '<div class="tier-mini-grid">' +
          '<div class="tier-mini-box"><div class="tier-mini-title">Tier 1 Accelerator VRAM</div><div class="tier-mini-val">' + formatGB(pl.vram_bytes) + '</div></div>' +
          '<div class="tier-mini-box"><div class="tier-mini-title">Tier 2 Host DRAM</div><div class="tier-mini-val">' + formatGB(pl.host_ram_bytes) + '</div></div>' +
          '<div class="tier-mini-box"><div class="tier-mini-title">Tier 3 NVMe SSD Stream</div><div class="tier-mini-val">' + formatGB(pl.ssd_streamed_bytes) + '</div></div>' +
          '<div class="tier-mini-box"><div class="tier-mini-title">KV Cache Reservation</div><div class="tier-mini-val">' + formatGB(pl.kv_cache_bytes) + '</div></div>' +
        '</div>' +
        '<div class="cli-strip">' +
          '<code>' + escapeHtml(pullCmd) + '</code>' +
          '<button type="button" class="ygg-btn" data-copy-text="' + escapeHtml(pullCmd) + '">Copy CLI</button>' +
        '</div>';
    } else {
      drawerEl.classList.remove("open");
      drawerEl.innerHTML = "";
    }
  }

  const combined = [...models];
  for (const awsEntry of liveAwsModels) {
    const awsId = String(awsEntry?.spec?.id || awsEntry?.id || "").toLowerCase();
    if (awsId && !combined.some((m) => String(m?.spec?.id || m?.id || "").toLowerCase() === awsId)) {
      combined.push(awsEntry);
    }
  }
  for (const hit of remoteHfHits) {
    if (!combined.some((m) => String(m.spec?.location?.repo_id || "").toLowerCase() === String(hit.spec.id).toLowerCase())) {
      combined.push(hit);
    }
  }

  const filtered = combined.filter((entry) => {
    const spec = entry.spec || entry || {};
    const id = String(spec.id || entry.id || "");
    const fam = String(spec.family || entry.family || "").toLowerCase();
    const repo = String(spec.location?.repo_id || "");
    const awsBadge = getAwsCloudBadge(spec, entry);
    const baseMeta = entry.hfMeta || HF_CATALOG_ENRICHMENT[id] || { tags: ["popular"] };
    const tags = awsBadge ? Array.from(new Set([...(baseMeta.tags || []), "aws"])) : (baseMeta.tags || []);

    if (activeFamily !== "all" && !fam.includes(activeFamily)) return false;
    if (!query && activeFilterTag !== "popular" && !tags.includes(activeFilterTag)) {
      return false;
    }
    if (query) {
      const hay = (id + " " + (spec.display_name || "") + " " + fam + " " + repo + " " + awsBadge).toLowerCase();
      if (!hay.includes(query)) return false;
    }
    return true;
  });

  if (sortMode === "speed") {
    filtered.sort((a, b) => Number(b.plan?.estimated_decode_tok_per_sec || 0) - Number(a.plan?.estimated_decode_tok_per_sec || 0));
  } else if (sortMode === "size") {
    const weightOf = (x) => Number(x.plan?.vram_bytes || 0) + Number(x.plan?.host_ram_bytes || 0) + Number(x.plan?.ssd_streamed_bytes || 0) || (Number(x.spec?.params_millions || 1000) * 600000);
    filtered.sort((a, b) => weightOf(a) - weightOf(b));
  }

  if (filtered.length > 0 || query || activeFilterTag === "aws") {
    listEl.innerHTML = filtered.length === 0
      ? (activeFilterTag === "aws" && !query
          ? '<div class="app-panel" style="color:var(--app-muted)"><strong>☁️ AWS Bedrock &amp; SageMaker Discovery</strong><p style="margin-top:6px">No live AWS cloud models are currently hydrated in this static browser session. Run <code>yggdryl aws sso login</code> or configure AWS credentials and run <code>yggdryl models list --provider aws</code> / <code>yggdryl aws bedrock models</code> (or connect to a live <code>yggdryl serve</code> daemon) to stream discovered Bedrock foundation models, inference profiles, and SageMaker endpoints.</p></div>'
          : '<div class="app-panel" style="color:var(--app-muted)">No models matched "' + escapeHtml(query) + '". Try searching "qwen", "deepseek", "llama", or "mistral".</div>')
      : filtered.map((entry) => {
        const spec = entry.spec || entry || {};
        const plan = entry.plan || entry.placement || {};
        const id = String(spec.id || entry.id || "model");
        const awsBadge = getAwsCloudBadge(spec, entry);
        const meta = entry.hfMeta || HF_CATALOG_ENRICHMENT[id] || {
          downloads: awsBadge ? "AWS Managed" : "1.4M / mo",
          author: awsBadge ? (awsBadge.includes("SageMaker") ? "aws-sagemaker" : "aws-bedrock") : String(spec.location?.repo_id || "Qwen/GGUF").split("/")[0],
          quants: awsBadge ? 1 : 10,
          best: String(spec.precision || (awsBadge ? "BF16" : "Q4_K_M")).toUpperCase(),
        };
        const repoId = String(spec.location?.repo_id || id);
        const weightFallback = Math.max(80_000_000, Number(spec.params_millions || 7000) * 580_000);
        const res = awsBadge
          ? { label: awsBadge, pct: 100, dashed: false, footprintBytes: 0 }
          : describeResidency(plan, totalCap);
        const footprint = (Number(plan.vram_bytes || 0) + Number(plan.host_ram_bytes || 0) + Number(plan.ssd_streamed_bytes || 0)) || weightFallback;
        const tokS = Number(plan.estimated_decode_tok_per_sec || 0);
        const speedStr = awsBadge && tokS <= 0
          ? "Cloud API"
          : tokS > 0 ? "Est. " + Math.max(1, Math.round(tokS)) + " tok/s" : "Est. 4 tok/s";
        const isExp = expandedRowIds.has(id);
        const pullCmd = awsBadge ? "yggdryl aws bedrock test --model " + id : "yggdryl pull " + id;
        const askCmd = 'yggdryl ask -m ' + id + ' "Explain our Apache Iceberg v3 schema"';
        const badgeHtml = awsBadge ? '<span class="aws-cloud-badge">' + escapeHtml(awsBadge) + '</span>' : '';

        return '<div class="hf-row-card' + (isExp ? " expanded" : "") + '" data-row-id="' + escapeHtml(id) + '">' +
          '<div class="hf-row-main">' +
            '<div class="hf-row-ident">' +
              '<div class="model-logo">' + getFamilyLogoSvg(spec.family || id) + '</div>' +
              '<div style="min-width:0">' +
                '<div class="hf-row-title">' + escapeHtml(cleanDisplayName(spec)) + badgeHtml + '</div>' +
                '<div class="hf-row-sub">' +
                  '<span>' + (awsBadge ? '☁ ' : '↓ ') + escapeHtml(meta.downloads) + '</span>' +
                  '<span>·</span>' +
                  (awsBadge
                    ? '<span style="color:var(--app-muted)">' + escapeHtml(meta.author) + '</span>'
                    : '<a href="https://huggingface.co/' + escapeHtml(repoId) + '" target="_blank" rel="noopener noreferrer" data-ext-link="1" style="color:var(--app-muted)">' + escapeHtml(meta.author) + ' ↗</a>') +
                  '<span>·</span>' +
                  '<span>' + (awsBadge ? escapeHtml(id) : escapeHtml(String(meta.quants)) + ' quants') + '</span>' +
                '</div>' +
              '</div>' +
            '</div>' +
            '<div class="hf-metric-col">' +
              '<div class="hf-metric-val">' + escapeHtml(speedStr) + '</div>' +
              '<div class="hf-metric-sub">' + escapeHtml(res.label) + '</div>' +
            '</div>' +
            '<div class="hf-metric-col hf-size-col">' +
              '<div class="hf-metric-val">' + (awsBadge ? "Managed" : escapeHtml(formatGB(footprint))) + '</div>' +
              '<div class="hf-metric-sub">Best: ' + escapeHtml(meta.best) + '</div>' +
            '</div>' +
            '<div class="hf-chevron">' +
              '<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><polyline points="6 9 12 15 18 9"/></svg>' +
            '</div>' +
          '</div>' +
          '<div class="hf-row-detail">' +
            '<div class="tier-mini-grid">' +
              '<div class="tier-mini-box"><div class="tier-mini-title">Placement Strategy</div><div class="tier-mini-val">' + escapeHtml(awsBadge || String(plan.mode?.kind || "tiered")) + '</div></div>' +
              '<div class="tier-mini-box"><div class="tier-mini-title">Negotiated Context</div><div class="tier-mini-val">' + (Number(plan.served_context_tokens || 0) > 0 ? Math.round(Number(plan.served_context_tokens) / 1024) + "K tokens" : "Auto-stream") + '</div></div>' +
              '<div class="tier-mini-box"><div class="tier-mini-title">KV Precision</div><div class="tier-mini-val">' + escapeHtml(String(plan.kv_precision || "q8_0").toUpperCase()) + '</div></div>' +
              '<div class="tier-mini-box"><div class="tier-mini-title">' + (awsBadge ? "AWS Model Identifier" : "Hugging Face Repo") + '</div><div class="tier-mini-val" style="font-size:12px">' + escapeHtml(repoId) + '</div></div>' +
            '</div>' +
            '<div class="cli-strip">' +
              '<code>' + escapeHtml(pullCmd + " && " + askCmd) + '</code>' +
              '<button type="button" class="ygg-btn" data-copy-text="' + escapeHtml(pullCmd) + '">' + (awsBadge ? "Copy Test Command" : "Copy Pull Command") + '</button>' +
            '</div>' +
          '</div>' +
        '</div>';
      }).join("");

    listEl.querySelectorAll("[data-ext-link]").forEach((a) => {
      a.addEventListener("click", (e) => e.stopPropagation());
    });
    listEl.querySelectorAll(".hf-row-main").forEach((rowMain) => {
      rowMain.addEventListener("click", () => {
        const card = rowMain.closest(".hf-row-card");
        const id = card?.getAttribute("data-row-id");
        if (!id) return;
        if (expandedRowIds.has(id)) expandedRowIds.delete(id);
        else expandedRowIds.add(id);
        renderModelsScreen();
      });
    });
  }

  if (yoursEl && picks.length > 0) {
    yoursEl.innerHTML = picks.map((r) => {
      const s = r.spec || {};
      const pl = r.plan || {};
      return '<div class="app-panel" style="margin-bottom:10px;display:flex;justify-content:space-between;align-items:center;gap:12px;flex-wrap:wrap">' +
        '<div style="display:flex;align-items:center;gap:12px">' +
          '<div class="model-logo">' + getFamilyLogoSvg(s.family || s.id) + '</div>' +
          '<div><div style="font-weight:600;color:#fff">' + escapeHtml(cleanDisplayName(s)) + '</div>' +
          '<div style="font-size:12.5px;color:var(--app-muted)"><code>' + escapeHtml(s.id) + '</code> · Est. ' + Math.round(Number(pl.estimated_decode_tok_per_sec || 20)) + ' tok/s</div></div>' +
        '</div>' +
        '<button type="button" class="ygg-btn" data-copy-text="yggdryl models load ' + escapeHtml(s.id) + '">Copy Load CLI</button>' +
      '</div>';
    }).join("");
  }

  bindCopyButtons();
}

function bindCopyButtons() {
  document.querySelectorAll("[data-copy-text]").forEach((btn) => {
    if (btn.dataset.boundCopy) return;
    btn.dataset.boundCopy = "1";
    btn.addEventListener("click", async (e) => {
      e.stopPropagation();
      const txt = btn.getAttribute("data-copy-text") || "";
      try {
        await navigator.clipboard.writeText(txt);
        const orig = btn.textContent;
        btn.textContent = "Copied!";
        setTimeout(() => { btn.textContent = orig; }, 1200);
      } catch {
        btn.textContent = "Copy failed";
      }
    });
  });
}

document.getElementById("header-file-input")?.addEventListener("change", async (e) => {
  const out = document.getElementById("header-inspect-out");
  const file = e.target.files?.[0];
  if (!file || !out) return;
  if (!wasm) {
    out.textContent = "WASM engine still loading...";
    return;
  }
  try {
    const slice = new Uint8Array(await file.slice(0, 2 * 1024 * 1024).arrayBuffer());
    const parsed = wasm.inspectModelHeaderBytes(slice, "auto");
    out.textContent = JSON.stringify({ file: file.name, size_bytes: file.size, ...parsed }, null, 2);
  } catch (err) {
    out.textContent = "Header Parse Error: " + (err?.message || String(err));
  }
});

function renderEngineScreen() {
  const out = document.getElementById("engine-ledger-out");
  const cards = document.getElementById("engine-tier-cards");
  if (!wasm || !out) return;
  try {
    const ledger = wasm.rpc("engine.ledger", {});
    const hw = wasm.rpc("hardware.show", {});
    const stores = ledger?.stores || [];
    if (cards) {
      cards.innerHTML = stores.map((st) => {
        const cap = Number(st.capacity_bytes || 1);
        const used = Number(st.used_bytes || 0);
        const pct = Math.min(100, Math.round((used / cap) * 100));
        return '<div class="app-panel">' +
          '<h3>' + escapeHtml(String(st.store)) + '</h3>' +
          '<p>Capacity: <strong style="color:#fff">' + formatGB(cap) + '</strong> · Available: <strong style="color:var(--app-emerald)">' + formatGB(st.available_bytes) + '</strong></p>' +
          '<div class="residency-track"><div class="residency-fill" style="width:' + Math.max(4, pct) + '%"></div></div>' +
          '<div style="display:flex;justify-content:space-between;font-size:12px;color:var(--app-muted)">' +
            '<span>Committed: ' + formatGB(st.committed_bytes) + '</span>' +
            '<span>Reclaimable Cache: ' + formatGB(st.cache_bytes) + '</span>' +
          '</div>' +
        '</div>';
      }).join("");
    }
    out.textContent = JSON.stringify({ memory_ledger: ledger, compute_budget: hw.compute_budget }, null, 2);
  } catch (err) {
    out.textContent = String(err);
  }
}

document.getElementById("engine-admit-btn")?.addEventListener("click", () => {
  if (!wasm) return;
  const modelId = document.getElementById("engine-model-id")?.value.trim() || "qwen3-8b-q4";
  try { wasm.rpc("engine.admit", { model: modelId }); } catch {}
  renderEngineScreen();
});

document.getElementById("engine-flex-btn")?.addEventListener("click", () => {
  if (!wasm) return;
  try { wasm.rpc("engine.flex", {}); } catch {}
  renderEngineScreen();
});

// Universal Data I/O, SQL Expressions & Apache Iceberg v3 Screen
document.getElementById("app-io-demo-btn")?.addEventListener("click", () => {
  const out = document.getElementById("app-io-out");
  if (!out || !wasm) return;
  try {
    const f = "events.parquet";
    const s1 = wasm.vfsWriteTable(f, [
      { id: 1, region: "eu", tier: "gold", v: 10 },
      { id: 2, region: "us", tier: "silver", v: 20 },
    ], { mode: "overwrite" });
    const s2 = wasm.vfsWriteTable(f, [
      { id: 1, v: 99, note: "partial-merge-retained-eu" },
    ], { mode: "merge_by", by: ["id"], order_by: ["v"], keep: "last" });
    const s3 = wasm.vfsWriteTable(f, [
      { id: 2, region: "us", tier: "ignored", v: 999 },
      { id: 3, region: "apac", tier: "gold", v: 45 },
    ], { mode: "append_by", by: ["id"] });
    const readBack = wasm.vfsReadTable(f, {});
    out.textContent = JSON.stringify({
      overwrite: s1,
      partial_column_merge_by: s2,
      append_by: s3,
      rows: readBack.rows,
    }, null, 2);
  } catch (err) {
    out.textContent = "Data I/O Error: " + (err?.message || String(err));
  }
});

document.getElementById("app-io-write-btn")?.addEventListener("click", () => {
  const out = document.getElementById("app-io-out");
  if (!out || !wasm) return;
  try {
    const file = document.getElementById("app-io-file").value.trim() || "events.parquet";
    const mode = document.getElementById("app-io-mode").value;
    const by = document.getElementById("app-io-by").value.trim();
    const rows = JSON.parse(document.getElementById("app-io-rows").value);
    const opts = { mode };
    if (by) opts.by = by.split(",").map((s) => s.trim()).filter(Boolean);
    const rep = wasm.vfsWriteTable(file, rows, opts);
    const cur = wasm.vfsReadTable(file, {});
    out.textContent = JSON.stringify({ write_report: rep, table: cur }, null, 2);
  } catch (err) {
    out.textContent = "Write Error: " + (err?.message || String(err));
  }
});

document.getElementById("app-io-dl-btn")?.addEventListener("click", () => {
  if (!wasm) return;
  const file = document.getElementById("app-io-file").value.trim() || "events.parquet";
  const bytes = wasm.vfsGet(file);
  if (!bytes) return;
  const url = URL.createObjectURL(new Blob([bytes], { type: "application/octet-stream" }));
  const a = document.createElement("a");
  a.href = url;
  a.download = file;
  a.click();
  URL.revokeObjectURL(url);
});

document.getElementById("app-sql-ice-btn")?.addEventListener("click", () => {
  const out = document.getElementById("app-sql-out");
  if (!out || !wasm) return;
  try {
    const uri = "mem://app_lake/orders_v3";
    const rows = JSON.parse(document.getElementById("app-sql-rows").value);
    const sql = document.getElementById("app-sql-query").value.trim();
    wasm.rpc("data.write", { uri, format: "iceberg", mode: "overwrite", rows });
    wasm.rpc("iceberg.create_branch", { uri, branch: "staging" });
    wasm.rpc("iceberg.delete_where", { uri, where: "v < 15" });
    const iceRows = wasm.rpc("iceberg.query", { uri });
    const sqlEval = wasm.evaluateSql(sql, rows);
    out.textContent = JSON.stringify({
      vectorized_sql_result: sqlEval,
      iceberg_v3_after_deletion_vector: iceRows,
    }, null, 2);
  } catch (err) {
    out.textContent = "SQL / Iceberg Error: " + (err?.message || String(err));
  }
});

// Chat & @A2A Specialist Router Simulator
document.getElementById("chat-send-btn")?.addEventListener("click", async () => {
  const promptInput = document.getElementById("chat-prompt-input");
  const endpointInput = document.getElementById("chat-endpoint-input");
  const logEl = document.getElementById("chat-log");
  if (!promptInput || !logEl) return;
  const text = promptInput.value.trim();
  if (!text) return;

  const lower = text.toLowerCase();
  let specialist = "reasoning -> multi_agent";
  if (lower.includes("iceberg") || lower.includes("parquet") || lower.includes("sql") || lower.includes("merge")) {
    specialist = "coding -> data_lakehouse_sql";
  } else if (lower.includes("aws") || lower.includes("s3") || lower.includes("arn") || lower.includes("uri")) {
    specialist = "sysops -> aws_cloud_uri";
  } else if (lower.includes("rust") || lower.includes("wasm") || lower.includes("code")) {
    specialist = "coding -> rust_wasm_systems";
  }

  const uuid = wasm ? wasm.uuidV7() : "01941f2a-7c00-7000-8000-yggdryl";
  const endpoint = (endpointInput?.value || "").trim().replace(/\/+$/, "");

  let reply = "[@A2A MoeRouter Selected: " + specialist + " · Frame UUIDv7: " + uuid + "]\n";
  if (endpoint) {
    try {
      const resp = await fetch(endpoint + "/v1/chat/completions", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          model: "yggdryl-local-q4",
          messages: [{ role: "user", content: text }],
        }),
      });
      const data = await resp.json();
      reply += data?.choices?.[0]?.message?.content || JSON.stringify(data);
    } catch (err) {
      reply += "Could not reach local daemon at " + endpoint + " (" + (err?.message || err) + "). Start it locally with: yggdryl serve --background";
    }
  } else {
    reply += "Browser @A2A route preview ready. To stream live local LLM tokens, run 'yggdryl serve --background' and enter http://127.0.0.1:41117 above, or run:\n  yggdryl ask " + JSON.stringify(text);
  }

  logEl.textContent = "> " + text + "\n\n" + reply + "\n\n" + logEl.textContent;
  promptInput.value = "";
});

// Boot Sequence: Instant Pre-Embedded Hydration -> Live Rust WebAssembly (.wasm.gz)
(async () => {
  syncMachineHeader();
  if (liveCatalog) {
    renderModelsScreen();
  } else {
    try {
      const snapResp = await fetch("./assets/live-catalog.json");
      if (snapResp.ok) {
        liveCatalog = await snapResp.json();
        renderModelsScreen();
      }
    } catch {}
  }
  bindCopyButtons();

  const badge = document.getElementById("wasm-live-badge");
  const badgeText = document.getElementById("wasm-live-text");
  try {
    try {
      wasm = await loadYggdrylBrowserWasm("./assets/yggdryl_wasm.wasm.gz", {
        hardwarePreset: activePresetKey,
      });
    } catch {
      wasm = await loadYggdrylBrowserWasm("./assets/yggdryl_wasm.wasm", {
        hardwarePreset: activePresetKey,
      });
    }
    badge?.classList.remove("loading");
    if (badgeText) badgeText.textContent = "Rust WASM v" + wasm.abiVersion() + " Live";
    renderModelsScreen();
    renderEngineScreen();
  } catch {
    if (badgeText) badgeText.textContent = "Catalog Ready";
  }

  // Non-blocking live server probe for dynamically discovered AWS Bedrock & SageMaker models
  if (typeof location !== "undefined" && (location.hostname === "127.0.0.1" || location.hostname === "localhost")) {
    try {
      const rpcResp = await fetch("./api/rpc", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ jsonrpc: "2.0", id: 1, method: "models.list", params: { all: true, provider: "aws" } }),
      });
      if (rpcResp.ok) {
        const rpcData = await rpcResp.json();
        const discovered = rpcData?.result?.models || (Array.isArray(rpcData?.result) ? rpcData.result : []);
        if (Array.isArray(discovered) && discovered.length > 0) {
          liveAwsModels = discovered;
          renderModelsScreen();
        }
      }
    } catch {
      // Static docs server without /api/rpc — ignore quietly
    }
  }
})();
