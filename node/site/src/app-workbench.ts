/**
 * Sleek Desktop-Grade Yggdryl Web Application Shell (`docs/index.html`)
 *
 * Renders the persistent left-rail App UI (`Models`, `Connections`, `Chat`,
 * `Data & SQL`, `Engine & Ledger`, `Docs ↗`, `Settings ⚙`) powered live in the
 * browser by `@yggdryl/wasm/browser` (`assets/yggdryl_wasm.wasm.gz`).
 */

import { escapeHtml } from "./markdown.js";

export const APP_WORKBENCH_CSS = `:root {
  --app-sidebar: #070a10;
  --app-canvas: #0a0f18;
  --app-card: #0e1522;
  --app-card-hover: #121b2c;
  --app-input: #0c121e;
  --app-border: #1a2538;
  --app-border-hi: #2b4263;
  --app-pill-active: #102238;
  --app-cyan: #2eaadc;
  --app-cyan-bright: #38bdf8;
  --app-emerald: #34d399;
  --app-amber: #fbbf24;
  --app-rose: #fb7185;
  --app-text: #f1f5f9;
  --app-text-soft: #cbd5e1;
  --app-muted: #7c8ea8;
  --app-mono: "JetBrains Mono", "Cascadia Code", "SF Mono", "Fira Code", ui-monospace, Consolas, monospace;
  --app-sans: Inter, -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
}
* { box-sizing: border-box; }
html, body {
  margin: 0;
  padding: 0;
  height: 100%;
  background: var(--app-canvas);
  color: var(--app-text);
  font-family: var(--app-sans);
  font-size: 14px;
  line-height: 1.5;
  -webkit-font-smoothing: antialiased;
}
a { color: var(--app-cyan-bright); text-decoration: none; }
a:hover { text-decoration: underline; }

/* App Frame: Collapsible Left Rail + Scrollable Main Canvas */
.ygg-app {
  display: grid;
  grid-template-columns: 232px minmax(0, 1fr);
  min-height: 100vh;
  transition: grid-template-columns 0.18s ease;
}
.ygg-app.collapsed {
  grid-template-columns: 68px minmax(0, 1fr);
}

/* Left Rail */
.ygg-rail {
  position: sticky;
  top: 0;
  height: 100vh;
  background: var(--app-sidebar);
  border-right: 1px solid #141d2b;
  display: flex;
  flex-direction: column;
  justify-content: space-between;
  padding: 14px 12px;
  user-select: none;
  z-index: 40;
}
.rail-top-toggle {
  display: flex;
  justify-content: flex-end;
  margin-bottom: 6px;
}
.rail-collapse-btn {
  background: transparent;
  border: 0;
  color: var(--app-muted);
  cursor: pointer;
  padding: 5px;
  border-radius: 6px;
  display: inline-flex;
  align-items: center;
  justify-content: center;
}
.rail-collapse-btn:hover { color: var(--app-text); background: rgba(255,255,255,0.05); }
.rail-brand {
  display: flex;
  align-items: center;
  gap: 11px;
  padding: 8px 10px 20px;
  color: var(--app-text);
  font-family: var(--app-mono);
  font-size: 19px;
  font-weight: 700;
  letter-spacing: -0.02em;
}
.rail-brand:hover { text-decoration: none; }
.rail-brand svg { width: 30px; height: 30px; flex-shrink: 0; }
.ygg-app.collapsed .rail-label,
.ygg-app.collapsed .rail-brand-text { display: none; }

.rail-nav {
  display: flex;
  flex-direction: column;
  gap: 4px;
}
.rail-item {
  appearance: none;
  width: 100%;
  border: 0;
  background: transparent;
  color: #8b9cb5;
  display: flex;
  align-items: center;
  gap: 12px;
  padding: 10px 12px;
  border-radius: 10px;
  font-family: var(--app-sans);
  font-size: 14px;
  font-weight: 500;
  cursor: pointer;
  text-align: left;
  transition: background 0.14s ease, color 0.14s ease;
}
.rail-item:hover {
  background: rgba(255, 255, 255, 0.04);
  color: var(--app-text);
  text-decoration: none;
}
.rail-item.active {
  background: var(--app-pill-active);
  color: var(--app-cyan-bright);
  font-weight: 600;
}
.rail-item svg {
  width: 18px;
  height: 18px;
  flex-shrink: 0;
  opacity: 0.92;
}

.rail-footer {
  border-top: 1px solid #141d2b;
  padding-top: 12px;
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 6px;
}
.rail-docs-link {
  display: inline-flex;
  align-items: center;
  gap: 9px;
  color: #8b9cb5;
  font-size: 13.5px;
  font-weight: 500;
  padding: 7px 10px;
  border-radius: 8px;
}
.rail-docs-link:hover {
  color: var(--app-text);
  background: rgba(255,255,255,0.04);
  text-decoration: none;
}
.rail-gear-btn {
  background: transparent;
  border: 0;
  color: #8b9cb5;
  padding: 7px;
  border-radius: 8px;
  cursor: pointer;
  display: inline-flex;
  align-items: center;
}
.rail-gear-btn:hover { color: var(--app-text); background: rgba(255,255,255,0.05); }

/* Main Viewport */
.ygg-viewport {
  padding: 34px 42px 64px;
  max-width: 1220px;
  width: 100%;
  margin: 0 auto;
}
.ygg-view { display: none; }
.ygg-view.active { display: block; }

/* Page Header + Segmented Pill */
.view-header-row {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  justify-content: space-between;
  gap: 16px;
  margin-bottom: 10px;
}
.view-title {
  margin: 0;
  font-family: var(--app-mono);
  font-size: 30px;
  font-weight: 700;
  letter-spacing: -0.025em;
  color: #f8fafc;
}
.seg-toggle {
  display: inline-flex;
  align-items: center;
  background: #0d1420;
  border: 1px solid var(--app-border);
  border-radius: 11px;
  padding: 3px;
  gap: 2px;
}
.seg-btn {
  appearance: none;
  border: 0;
  background: transparent;
  color: var(--app-muted);
  padding: 7px 14px;
  border-radius: 8px;
  font-size: 13px;
  font-weight: 600;
  cursor: pointer;
  display: inline-flex;
  align-items: center;
  gap: 6px;
  transition: all 0.14s ease;
}
.seg-btn:hover { color: var(--app-text); }
.seg-btn.active {
  background: #1a2639;
  color: #f8fafc;
  box-shadow: 0 1px 3px rgba(0,0,0,0.3);
}

/* Machine Telemetry Strip */
.machine-strip {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 18px;
  color: var(--app-muted);
  font-size: 13px;
  margin-bottom: 20px;
}
.machine-item {
  display: inline-flex;
  align-items: center;
  gap: 7px;
}
.machine-item strong {
  color: #e2e8f0;
  font-weight: 600;
}
.machine-item svg {
  width: 15px;
  height: 15px;
  color: #64748b;
}
.machine-switch-btn {
  appearance: none;
  background: rgba(56, 189, 248, 0.08);
  border: 1px solid rgba(56, 189, 248, 0.25);
  color: var(--app-cyan-bright);
  font-size: 12px;
  font-weight: 600;
  padding: 3px 10px;
  border-radius: 999px;
  cursor: pointer;
}
.machine-switch-btn:hover { background: rgba(56, 189, 248, 0.16); }
.wasm-live-badge {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  font-family: var(--app-mono);
  font-size: 11.5px;
  padding: 2px 9px;
  border-radius: 999px;
  background: rgba(52, 211, 153, 0.1);
  border: 1px solid rgba(52, 211, 153, 0.28);
  color: var(--app-emerald);
}
.wasm-live-badge.loading {
  background: rgba(251, 191, 36, 0.1);
  border-color: rgba(251, 191, 36, 0.3);
  color: var(--app-amber);
}
.wasm-dot-sm {
  width: 7px;
  height: 7px;
  border-radius: 50%;
  background: currentColor;
}

/* Quick Install & Portal Action Bar */
.quick-install-bar {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  padding: 11px 15px;
  margin-bottom: 20px;
  border-radius: 12px;
  background: linear-gradient(90deg, rgba(16, 34, 56, 0.72), rgba(14, 21, 34, 0.92));
  border: 1px solid var(--app-border-hi);
}
.quick-install-left {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 10px;
  min-width: 0;
  flex: 1;
}
.install-os-toggle {
  display: inline-flex;
  background: #080d16;
  border: 1px solid var(--app-border);
  border-radius: 8px;
  padding: 2px;
  gap: 2px;
}
.install-os-btn {
  appearance: none;
  border: 0;
  background: transparent;
  color: var(--app-muted);
  font-size: 11.5px;
  font-weight: 600;
  padding: 4px 9px;
  border-radius: 6px;
  cursor: pointer;
}
.install-os-btn:hover { color: var(--app-text); }
.install-os-btn.active {
  background: var(--app-pill-active);
  color: var(--app-cyan-bright);
}
.quick-install-code {
  font-family: var(--app-mono);
  font-size: 12.5px;
  color: #bae6fd;
  background: #070b13;
  border: 1px solid var(--app-border);
  border-radius: 7px;
  padding: 5px 10px;
  overflow-x: auto;
  white-space: nowrap;
  max-width: 100%;
}
.quick-install-actions {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 8px;
}

/* Search & Supported Families Bar */
.search-bar-row {
  display: grid;
  grid-template-columns: minmax(0, 1fr) auto;
  gap: 12px;
  margin-bottom: 28px;
  position: relative;
}
.hf-search-box {
  display: flex;
  align-items: center;
  gap: 10px;
  background: var(--app-input);
  border: 1px solid var(--app-border);
  border-radius: 10px;
  padding: 0 14px;
  height: 44px;
  transition: border-color 0.15s ease;
}
.hf-search-box:focus-within {
  border-color: var(--app-cyan);
}
.hf-search-box svg {
  width: 16px;
  height: 16px;
  color: #64748b;
  flex-shrink: 0;
}
.hf-search-input {
  flex: 1;
  background: transparent;
  border: 0;
  outline: none;
  color: var(--app-text);
  font-size: 13.8px;
  font-family: var(--app-sans);
}
.hf-search-input::placeholder { color: #5b6d87; }

.families-dropdown-wrap { position: relative; }
.families-btn {
  height: 44px;
  padding: 0 16px;
  background: var(--app-input);
  border: 1px solid var(--app-border);
  border-radius: 10px;
  color: var(--app-text-soft);
  font-size: 13px;
  font-weight: 500;
  cursor: pointer;
  display: inline-flex;
  align-items: center;
  gap: 8px;
}
.families-btn:hover { border-color: var(--app-border-hi); color: #fff; }
.families-popover {
  display: none;
  position: absolute;
  right: 0;
  top: 50px;
  width: 260px;
  background: #101827;
  border: 1px solid var(--app-border-hi);
  border-radius: 12px;
  padding: 8px;
  box-shadow: 0 16px 40px rgba(0,0,0,0.55);
  z-index: 50;
}
.families-popover.open { display: block; }
.fam-option {
  width: 100%;
  border: 0;
  background: transparent;
  color: var(--app-text-soft);
  padding: 8px 10px;
  border-radius: 8px;
  text-align: left;
  font-size: 13px;
  cursor: pointer;
  display: flex;
  justify-content: space-between;
  align-items: center;
}
.fam-option:hover, .fam-option.active {
  background: var(--app-pill-active);
  color: var(--app-cyan-bright);
}

/* Section Headers */
.sec-heading-row {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  margin-bottom: 14px;
}
.sec-heading {
  display: inline-flex;
  align-items: center;
  gap: 9px;
  font-family: var(--app-mono);
  font-size: 16px;
  font-weight: 700;
  color: #f1f5f9;
  margin: 0;
}
.star-cyan { color: var(--app-cyan-bright); font-size: 16px; }

/* Yggdryl Picks 3-Column Grid */
.picks-grid {
  display: grid;
  grid-template-columns: repeat(3, minmax(0, 1fr));
  gap: 14px;
  margin-bottom: 16px;
}
.pick-card {
  background: var(--app-card);
  border: 1px solid var(--app-border);
  border-radius: 14px;
  padding: 18px;
  cursor: pointer;
  transition: border-color 0.15s ease, background 0.15s ease, transform 0.15s ease;
  display: flex;
  flex-direction: column;
  justify-content: space-between;
  gap: 16px;
}
.pick-card:hover {
  background: var(--app-card-hover);
  border-color: var(--app-border-hi);
  transform: translateY(-1px);
}
.pick-card.selected {
  border-color: var(--app-cyan-bright);
  box-shadow: 0 0 0 1px rgba(56, 189, 248, 0.28);
}
.pick-top {
  display: flex;
  align-items: flex-start;
  justify-content: space-between;
  gap: 10px;
}
.pick-ident {
  display: flex;
  align-items: center;
  gap: 12px;
  min-width: 0;
}
.model-logo {
  width: 38px;
  height: 38px;
  border-radius: 10px;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  flex-shrink: 0;
  background: rgba(255,255,255,0.03);
}
.model-logo svg { width: 28px; height: 28px; }
.pick-name {
  font-weight: 600;
  font-size: 15px;
  color: #f8fafc;
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}
.pick-quant {
  font-size: 12.5px;
  color: var(--app-muted);
  margin-top: 1px;
}
.pick-quant strong { color: #cbd5e1; font-weight: 600; }
.rank-badge {
  width: 22px;
  height: 22px;
  border-radius: 6px;
  background: #1a2538;
  color: #94a3b8;
  font-family: var(--app-mono);
  font-size: 11.5px;
  font-weight: 700;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  flex-shrink: 0;
}
.pick-mid {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
}
.pick-speed {
  font-size: 13.5px;
  font-weight: 700;
  color: #f1f5f9;
}
.spec-pill {
  display: inline-flex;
  align-items: center;
  gap: 4px;
  padding: 2px 8px;
  border-radius: 6px;
  font-size: 11.5px;
  font-weight: 600;
  background: rgba(46, 170, 220, 0.14);
  color: #5cc8f2;
}
.residency-track {
  height: 6px;
  border-radius: 999px;
  background: #1b2638;
  overflow: hidden;
  display: flex;
  align-items: stretch;
  margin: 10px 0 8px;
}
.residency-track.dashed-tail {
  background: repeating-linear-gradient(
    90deg,
    #25354d 0px,
    #25354d 4px,
    #111927 4px,
    #111927 8px
  );
}
.residency-fill {
  height: 100%;
  background: linear-gradient(90deg, #279fd3, #38bdf8);
  border-radius: 999px;
  transition: width 0.25s ease;
}
.pick-foot {
  display: flex;
  align-items: center;
  justify-content: space-between;
  font-size: 12.5px;
}
.pick-fit-label { color: var(--app-muted); }
.pick-size-label { color: #cbd5e1; font-weight: 600; }

/* Selected Pick Drawer */
.pick-drawer {
  display: none;
  margin-bottom: 30px;
  padding: 18px 20px;
  border-radius: 13px;
  background: #0c1320;
  border: 1px solid var(--app-border-hi);
}
.pick-drawer.open { display: block; }

/* Filter Tabs for Popular on Hugging Face */
.filter-pills {
  display: flex;
  align-items: center;
  gap: 6px;
  flex-wrap: wrap;
}
.filter-pill {
  appearance: none;
  border: 0;
  background: transparent;
  color: var(--app-muted);
  padding: 5px 12px;
  border-radius: 999px;
  font-size: 12.5px;
  font-weight: 600;
  cursor: pointer;
}
.filter-pill:hover { color: var(--app-text); }
.filter-pill.active {
  background: #132c44;
  color: var(--app-cyan-bright);
}
.sort-icon-btn {
  appearance: none;
  border: 1px solid var(--app-border);
  background: var(--app-card);
  color: var(--app-muted);
  padding: 5px 10px;
  border-radius: 8px;
  font-size: 12px;
  cursor: pointer;
}
.sort-icon-btn:hover { color: var(--app-text); border-color: var(--app-border-hi); }

/* Popular on Hugging Face Model Rows */
.hf-list {
  display: flex;
  flex-direction: column;
  gap: 10px;
}
.hf-row-card {
  background: var(--app-card);
  border: 1px solid var(--app-border);
  border-radius: 13px;
  overflow: hidden;
  transition: border-color 0.14s ease, background 0.14s ease;
}
.hf-row-card:hover {
  border-color: var(--app-border-hi);
  background: var(--app-card-hover);
}
.hf-row-main {
  display: grid;
  grid-template-columns: minmax(0, 1.8fr) 150px 145px 28px;
  align-items: center;
  gap: 16px;
  padding: 15px 20px;
  cursor: pointer;
}
.hf-row-ident {
  display: flex;
  align-items: center;
  gap: 14px;
  min-width: 0;
}
.hf-row-title {
  font-weight: 600;
  font-size: 15px;
  color: #f8fafc;
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}
.hf-row-sub {
  font-size: 12.5px;
  color: var(--app-muted);
  margin-top: 2px;
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 6px;
}
.hf-metric-col {
  text-align: right;
}
.hf-metric-val {
  font-weight: 600;
  font-size: 14.5px;
  color: #f1f5f9;
}
.hf-metric-sub {
  font-size: 12px;
  color: var(--app-muted);
  margin-top: 2px;
}
.hf-chevron {
  color: #64748b;
  display: inline-flex;
  justify-content: flex-end;
  transition: transform 0.16s ease;
}
.hf-row-card.expanded .hf-chevron {
  transform: rotate(180deg);
  color: var(--app-cyan-bright);
}
.hf-row-detail {
  display: none;
  padding: 16px 20px 18px;
  background: #0a101b;
  border-top: 1px solid var(--app-border);
}
.hf-row-card.expanded .hf-row-detail { display: block; }
.aws-cloud-badge {
  display: inline-flex;
  align-items: center;
  gap: 4px;
  padding: 2px 7px;
  border-radius: 999px;
  font-size: 11px;
  font-weight: 600;
  background: rgba(251, 191, 36, 0.14);
  color: var(--app-amber);
  border: 1px solid rgba(251, 191, 36, 0.34);
  margin-left: 7px;
  vertical-align: middle;
}

/* CLI Snippet Strip & Buttons inside Expanded Cards & Other Tabs */
.cli-strip {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  background: #070b13;
  border: 1px solid var(--app-border);
  border-radius: 9px;
  padding: 9px 13px;
  font-family: var(--app-mono);
  font-size: 12.5px;
  color: #93c5fd;
  margin-top: 10px;
}
.ygg-btn {
  appearance: none;
  border: 1px solid var(--app-border-hi);
  background: #142033;
  color: #e2e8f0;
  padding: 7px 13px;
  border-radius: 8px;
  font-size: 12.5px;
  font-weight: 600;
  cursor: pointer;
  display: inline-flex;
  align-items: center;
  gap: 6px;
}
.ygg-btn:hover { border-color: var(--app-cyan-bright); color: #fff; }
.ygg-btn-primary {
  background: linear-gradient(135deg, #279fd3, #34d399);
  color: #04121d;
  border-color: transparent;
  font-weight: 700;
}
.ygg-btn-primary:hover { filter: brightness(1.06); color: #04121d; }

/* Panels & Forms for Connections, Chat, Data & SQL, Engine */
.panel-grid {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(330px, 1fr));
  gap: 16px;
  margin-top: 18px;
}
.app-panel {
  background: var(--app-card);
  border: 1px solid var(--app-border);
  border-radius: 14px;
  padding: 20px;
}
.app-panel h3 {
  margin: 0 0 8px;
  font-family: var(--app-mono);
  font-size: 15.5px;
  color: #f8fafc;
}
.app-panel p {
  margin: 0 0 12px;
  color: var(--app-muted);
  font-size: 13px;
}
.app-label {
  display: block;
  font-size: 12px;
  font-weight: 600;
  color: var(--app-muted);
  margin: 10px 0 4px;
}
.app-input, .app-select, .app-textarea {
  width: 100%;
  background: var(--app-input);
  border: 1px solid var(--app-border);
  border-radius: 9px;
  padding: 8px 11px;
  color: var(--app-text);
  font-family: var(--app-mono);
  font-size: 12.5px;
  outline: none;
}
.app-input:focus, .app-select:focus, .app-textarea:focus {
  border-color: var(--app-cyan);
}
.app-textarea { min-height: 105px; resize: vertical; }
.app-pre {
  margin: 12px 0 0;
  padding: 13px;
  border-radius: 10px;
  background: #070b12;
  border: 1px solid var(--app-border);
  font-family: var(--app-mono);
  font-size: 12px;
  color: #dbeafe;
  max-height: 390px;
  overflow: auto;
  white-space: pre-wrap;
}

/* Tier Breakdown Mini-Grid */
.tier-mini-grid {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(180px, 1fr));
  gap: 10px;
  margin-bottom: 10px;
}
.tier-mini-box {
  background: #0e1624;
  border: 1px solid var(--app-border);
  border-radius: 9px;
  padding: 10px 12px;
}
.tier-mini-title { font-size: 11.5px; color: var(--app-muted); }
.tier-mini-val { font-family: var(--app-mono); font-size: 14px; font-weight: 700; color: #f8fafc; margin-top: 2px; }

/* Settings Modal */
.modal-backdrop {
  display: none;
  position: fixed;
  inset: 0;
  background: rgba(3, 6, 12, 0.76);
  backdrop-filter: blur(5px);
  z-index: 100;
  align-items: center;
  justify-content: center;
  padding: 18px;
}
.modal-backdrop.open { display: flex; }
.modal-card {
  width: 100%;
  max-width: 540px;
  background: #0e1522;
  border: 1px solid var(--app-border-hi);
  border-radius: 16px;
  padding: 24px;
  box-shadow: 0 24px 60px rgba(0,0,0,0.65);
}
.modal-card h2 {
  margin: 0 0 6px;
  font-family: var(--app-mono);
  font-size: 19px;
}

@media (max-width: 1024px) {
  .picks-grid { grid-template-columns: 1fr; }
  .hf-row-main { grid-template-columns: minmax(0, 1fr) 120px 24px; }
  .hf-size-col { display: none; }
}
@media (max-width: 760px) {
  .ygg-app { grid-template-columns: 1fr; }
  .ygg-rail {
    position: static;
    height: auto;
    flex-direction: row;
    flex-wrap: wrap;
    align-items: center;
    border-right: 0;
    border-bottom: 1px solid #141d2b;
  }
  .rail-top-toggle { display: none; }
  .rail-brand { padding: 4px 8px; }
  .rail-nav { flex-direction: row; flex-wrap: wrap; width: 100%; }
  .rail-item { width: auto; padding: 7px 10px; font-size: 13px; }
  .rail-footer { width: 100%; margin-top: 6px; }
  .ygg-viewport { padding: 22px 16px 48px; }
  .search-bar-row { grid-template-columns: 1fr; }
}
`;

export const APP_WORKBENCH_JS = String.raw`import {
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
`;

function ssrFamilyLogoSvg(familyRaw: string): string {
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

function ssrFormatGB(bytes: unknown): string {
  const n = Number(bytes || 0);
  if (!Number.isFinite(n) || n <= 0) return "0.1 GB";
  const gb = n / 1e9;
  if (gb >= 100) return `${Math.round(gb)} GB`;
  if (gb >= 10) return `${gb.toFixed(1)} GB`;
  if (gb >= 1) return `${gb.toFixed(2).replace(/0$/, "")} GB`;
  return `${Math.max(0.1, n / 1e6).toFixed(0)} MB`;
}

const SSR_HF_META: Record<string, { downloads: string; author: string; quants: number; best: string }> = {
  "qwen3-235b-a22b-q4": { downloads: "4.8M / mo", author: "Qwen", quants: 14, best: "Q4_K_M" },
  "qwen3-30b-a3b-q4": { downloads: "15.9M / mo", author: "Qwen", quants: 13, best: "Q4_K_M" },
  "qwen3-30b-a3b-q8": { downloads: "15.9M / mo", author: "Qwen", quants: 13, best: "Q8_0" },
  "nemotron3-30b-a3b-q4": { downloads: "6.1M / mo", author: "nvidia", quants: 11, best: "Q4_K_M" },
  "qwen3-32b-q4": { downloads: "9.2M / mo", author: "unsloth", quants: 12, best: "Q4_K_M" },
  "qwen3-14b-q4": { downloads: "6.4M / mo", author: "bartowski", quants: 11, best: "Q4_K_M" },
  "qwen3-8b-q8": { downloads: "11.3M / mo", author: "Qwen", quants: 10, best: "Q8_0" },
  "qwen3-8b-q4": { downloads: "14.1M / mo", author: "Qwen", quants: 13, best: "Q4_K_M" },
  "qwen3-4b-q4": { downloads: "5.1M / mo", author: "Qwen", quants: 9, best: "Q4_K_M" },
  "deepseek-v3-671b-a37b-q4": { downloads: "3.4M / mo", author: "unsloth", quants: 11, best: "UD-IQ1_S" },
  "deepseek-r1-70b-q4": { downloads: "8.7M / mo", author: "unsloth", quants: 14, best: "Q4_K_M" },
  "llama-3.3-70b-q4": { downloads: "12.6M / mo", author: "bartowski", quants: 16, best: "Q4_K_M" },
  "llama3-8b-q4": { downloads: "9.8M / mo", author: "bartowski", quants: 12, best: "Q4_K_M" },
  "llama-3.2-3b-q4": { downloads: "7.9M / mo", author: "bartowski", quants: 10, best: "Q8_0" },
  "mistral-large-123b-q4": { downloads: "2.8M / mo", author: "mistralai", quants: 10, best: "MXFP4" },
  "mistral-nemo-12b-q4": { downloads: "5.7M / mo", author: "mistralai", quants: 12, best: "Q4_K_M" },
  "gemma3-27b-q4": { downloads: "6.9M / mo", author: "google", quants: 12, best: "Q4_K_M" },
  "gemma-3-27b-q4": { downloads: "6.9M / mo", author: "google", quants: 12, best: "Q4_K_M" },
  "phi-4-14b-q4": { downloads: "4.2M / mo", author: "microsoft", quants: 10, best: "Q4_K_M" },
  "smollm2-135m-q4": { downloads: "3.1M / mo", author: "HuggingFaceTB", quants: 8, best: "Q4_K_M" },
};

export function prerenderAppModelsHtml(
  picks: Array<Record<string, unknown>>,
  models: Array<Record<string, unknown>>,
  totalCapacityBytes = 64 * 1024 ** 3,
): { picksHtml: string; rowsHtml: string } {
  const describeRes = (plan: Record<string, unknown>) => {
    const modeObj = plan["mode"] as Record<string, unknown> | undefined;
    const kind = String(modeObj?.["kind"] ?? plan["residency_mode"] ?? "whole_in_device").toLowerCase();
    const vram = Number(plan["vram_bytes"] ?? 0);
    const ram = Number(plan["host_ram_bytes"] ?? 0);
    const ssd = Number(plan["ssd_streamed_bytes"] ?? 0);
    const totalFootprint = Math.max(1, vram + ram + ssd);
    if (kind === "unfit" || kind.includes("ssd")) {
      const pct = kind === "unfit" ? 32 : Math.min(82, Math.max(24, Math.round(((vram + ram) / totalFootprint) * 100)));
      return { label: "Streams from SSD", pct, dashed: kind === "unfit", footprintBytes: totalFootprint };
    }
    if (kind.includes("device_plus_host_ram")) {
      const ratio = Math.min(94, Math.max(45, Math.round((totalFootprint / totalCapacityBytes) * 100)));
      return { label: "VRAM + Host RAM", pct: ratio, dashed: ratio > 82, footprintBytes: totalFootprint };
    }
    const usagePct = Math.round((totalFootprint / totalCapacityBytes) * 100);
    if (usagePct > 84) {
      return { label: "Fits in memory", pct: Math.min(78, usagePct), dashed: true, footprintBytes: totalFootprint };
    }
    return { label: "Fits in memory", pct: 100, dashed: false, footprintBytes: totalFootprint };
  };

  const picksHtml = picks
    .slice(0, 3)
    .map((rec, idx) => {
      const spec = (rec["spec"] as Record<string, unknown> | undefined) ?? {};
      const plan = (rec["plan"] as Record<string, unknown> | undefined) ?? {};
      const id = String(spec["id"] ?? plan["model_id"] ?? `model-${idx}`);
      const title = String(spec["display_name"] ?? id).replace(/\s*\([^)]*GGUF\)\s*/i, "").trim();
      const prec = String(spec["precision"] ?? "q4_k_m").toUpperCase();
      const bits = prec.includes("8") ? "8-bit" : prec.includes("6") ? "6-bit" : prec.includes("16") ? "16-bit" : "4-bit";
      const speed = Math.max(1, Math.round(Number(plan["estimated_decode_tok_per_sec"] ?? 25)));
      const specMethod = String(plan["speculative_method"] ?? "").toLowerCase();
      const specBadge = specMethod.includes("flash")
        ? "DFlash 2"
        : specMethod.includes("mtp")
          ? "MTP"
          : specMethod.includes("lookup") || specMethod.includes("ngram")
            ? "PromptLookup"
            : "";
      const res = describeRes(plan);

      return `<div class="pick-card" data-pick-id="${escapeHtml(id)}">
        <div>
          <div class="pick-top">
            <div class="pick-ident">
              <div class="model-logo">${ssrFamilyLogoSvg(String(spec["family"] ?? id))}</div>
              <div style="min-width:0">
                <div class="pick-name">${escapeHtml(title)}</div>
                <div class="pick-quant"><strong>${escapeHtml(bits)}</strong> ${escapeHtml(prec)}</div>
              </div>
            </div>
            <span class="rank-badge">${idx + 1}</span>
          </div>
        </div>
        <div>
          <div class="pick-mid">
            <span class="pick-speed">Est. ${speed} tok/s</span>
            ${specBadge ? `<span class="spec-pill">&#9889; ${escapeHtml(specBadge)}</span>` : ""}
          </div>
          <div class="residency-track${res.dashed ? " dashed-tail" : ""}">
            <div class="residency-fill" style="width:${res.pct}%"></div>
          </div>
          <div class="pick-foot">
            <span class="pick-fit-label">${escapeHtml(res.label)}</span>
            <span class="pick-size-label">${escapeHtml(ssrFormatGB(res.footprintBytes))}</span>
          </div>
        </div>
      </div>`;
    })
    .join("");

  const rowsHtml = models
    .map((entry) => {
      const spec = (entry["spec"] as Record<string, unknown> | undefined) ?? entry;
      const plan = (entry["plan"] as Record<string, unknown> | undefined) ?? {};
      const id = String(spec["id"] ?? entry["id"] ?? "model");
      const loc = (spec["location"] as Record<string, unknown> | undefined) ?? {};
      const locKind = String(loc["kind"] ?? "").toLowerCase();
      const provider = String(spec["provider"] ?? entry["provider"] ?? "").toLowerCase();
      const awsBadge =
        locKind === "aws_sagemaker" || provider.includes("sagemaker")
          ? "☁️ AWS SageMaker"
          : locKind === "aws_bedrock" || provider.includes("bedrock") || provider === "aws"
            ? "☁️ AWS Bedrock"
            : "";
      const repoId = String(loc["repo_id"] ?? id);
      const meta = SSR_HF_META[id] ?? {
        downloads: awsBadge ? "AWS Managed" : "1.4M / mo",
        author: awsBadge ? (awsBadge.includes("SageMaker") ? "aws-sagemaker" : "aws-bedrock") : repoId.split("/")[0] || "Qwen",
        quants: awsBadge ? 1 : 10,
        best: String(spec["precision"] ?? (awsBadge ? "BF16" : "Q4_K_M")).toUpperCase(),
      };
      const title = String(spec["display_name"] ?? id).replace(/\s*\([^)]*GGUF\)\s*/i, "").trim();
      const weightFallback = Math.max(80_000_000, Number(spec["params_millions"] ?? 7000) * 580_000);
      const res = awsBadge
        ? { label: awsBadge, pct: 100, dashed: false, footprintBytes: 0 }
        : describeRes(plan);
      const footprint =
        Number(plan["vram_bytes"] ?? 0) +
          Number(plan["host_ram_bytes"] ?? 0) +
          Number(plan["ssd_streamed_bytes"] ?? 0) || weightFallback;
      const tokS = Number(plan["estimated_decode_tok_per_sec"] ?? 0);
      const speedStr = awsBadge && tokS <= 0
        ? "Cloud API"
        : tokS > 0 ? `Est. ${Math.max(1, Math.round(tokS))} tok/s` : "Est. 4 tok/s";
      const badgeHtml = awsBadge ? `<span class="aws-cloud-badge">${escapeHtml(awsBadge)}</span>` : "";

      return `<div class="hf-row-card" data-row-id="${escapeHtml(id)}">
        <div class="hf-row-main">
          <div class="hf-row-ident">
            <div class="model-logo">${ssrFamilyLogoSvg(String(spec["family"] ?? id))}</div>
            <div style="min-width:0">
              <div class="hf-row-title">${escapeHtml(title)}${badgeHtml}</div>
              <div class="hf-row-sub">
                <span>${awsBadge ? "&#9729;" : "&darr;"} ${escapeHtml(meta.downloads)}</span>
                <span>&middot;</span>
                ${awsBadge ? `<span style="color:var(--app-muted)">${escapeHtml(meta.author)}</span>` : `<a href="https://huggingface.co/${escapeHtml(repoId)}" target="_blank" rel="noopener noreferrer" data-ext-link="1" style="color:var(--app-muted)">${escapeHtml(meta.author)} &nearr;</a>`}
                <span>&middot;</span>
                <span>${awsBadge ? escapeHtml(id) : `${meta.quants} quants`}</span>
              </div>
            </div>
          </div>
          <div class="hf-metric-col">
            <div class="hf-metric-val">${escapeHtml(speedStr)}</div>
            <div class="hf-metric-sub">${escapeHtml(res.label)}</div>
          </div>
          <div class="hf-metric-col hf-size-col">
            <div class="hf-metric-val">${awsBadge ? "Managed" : escapeHtml(ssrFormatGB(footprint))}</div>
            <div class="hf-metric-sub">Best: ${escapeHtml(meta.best)}</div>
          </div>
          <div class="hf-chevron">
            <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><polyline points="6 9 12 15 18 9"/></svg>
          </div>
        </div>
      </div>`;
    })
    .join("");

  return { picksHtml, rowsHtml };
}

export function renderYggdrylAppIndexHtml(params: {
  version: string;
  repoUrl: string;
  cliCommandCount: number;
  initialCatalogJson?: string;
  prerenderedPicksHtml?: string;
  prerenderedRowsHtml?: string;
}): string {
  const harnesses = [
    { name: "Claude Code", id: "claude-code", desc: "Anthropic terminal coding agent via local /v1 & /mcp" },
    { name: "Cursor", id: "cursor", desc: "AI code editor connected to Yggdryl OpenAI /v1 + MCP tools" },
    { name: "OpenCode", id: "opencode", desc: "Terminal coding harness with zero-config local model sync" },
    { name: "Codex CLI", id: "codex", desc: "OpenAI Codex terminal agent routed to local Yggdryl /v1" },
    { name: "Cline", id: "cline", desc: "VS Code autonomous coding agent with Yggdryl MCP lakehouse tools" },
    { name: "Continue", id: "continue", desc: "IDE autocomplete & chat backed by Yggdryl 3-Tier Engine" },
  ];

  const harnessCardsHtml = harnesses
    .map(
      (h) => `<div class="app-panel">
        <h3>${escapeHtml(h.name)}</h3>
        <p>${escapeHtml(h.desc)}</p>
        <div class="cli-strip">
          <code>yggdryl connections connect ${escapeHtml(h.id)}</code>
          <button type="button" class="ygg-btn" data-copy-text="yggdryl connections connect ${escapeHtml(h.id)}">Copy</button>
        </div>
      </div>`,
    )
    .join("\n");

  const safeInlineCatalogScript = params.initialCatalogJson
    ? `<script>window.__YGGDRYL_INITIAL_CATALOG__ = ${params.initialCatalogJson.replace(/<\//g, "<\\/")};</script>\n  `
    : "";

  return `<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>Yggdryl — 3-Tier AI Inference, UUIDv7 Agents &amp; Universal Data Platform</title>
  <meta name="description" content="Yggdryl: 3-Tier Local AI Model Explorer & Placement Engine, Crash-Proof MemoryLedger, UUIDv7 @A2A Agents, and Universal 9-Format Arrow/Parquet/DuckDB/Iceberg v3 Data Platform." />
  <link rel="icon" type="image/svg+xml" href="./assets/favicon.svg" />
  <link rel="stylesheet" href="./assets/app-workbench.css" />
</head>
<body>
  <div id="ygg-app" class="ygg-app">
    <!-- Persistent Left Sidebar Rail -->
    <aside class="ygg-rail" aria-label="Yggdryl Navigation">
      <div>
        <div class="rail-top-toggle">
          <button type="button" id="rail-collapse-btn" class="rail-collapse-btn" title="Collapse Sidebar" aria-label="Collapse Sidebar">
            <svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8"><rect x="3" y="4" width="18" height="16" rx="2"/><line x1="9" y1="4" x2="9" y2="20"/></svg>
          </button>
        </div>

        <a class="rail-brand" href="./index.html">
          <svg viewBox="0 0 64 64" fill="none">
            <rect x="6" y="8" width="52" height="38" rx="8" stroke="#e2e8f0" stroke-width="4" fill="#0f172a"/>
            <path d="M32 16V30M32 30L22 21M32 30L42 21M25 38H39" stroke="#38bdf8" stroke-width="4" stroke-linecap="round" stroke-linejoin="round"/>
            <path d="M22 54H42M32 46V54" stroke="#e2e8f0" stroke-width="4" stroke-linecap="round"/>
          </svg>
          <span class="rail-brand-text">Yggdryl</span>
        </a>

        <nav class="rail-nav">
          <button type="button" class="rail-item active" data-view="models">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><path d="M21 16V8a2 2 0 0 0-1-1.73l-7-4a2 2 0 0 0-2 0l-7 4A2 2 0 0 0 3 8v8a2 2 0 0 0 1 1.73l7 4a2 2 0 0 0 2 0l7-4A2 2 0 0 0 21 16z"/><polyline points="3.27 6.96 12 12.01 20.73 6.96"/><line x1="12" y1="22.08" x2="12" y2="12"/></svg>
            <span class="rail-label">Models</span>
          </button>

          <button type="button" class="rail-item" data-view="connections">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><path d="M12 22v-5"/><path d="M9 8V2"/><path d="M15 8V2"/><path d="M18 8v5a4 4 0 0 1-4 4h-4a4 4 0 0 1-4-4V8Z"/></svg>
            <span class="rail-label">Connections</span>
          </button>

          <button type="button" class="rail-item" data-view="chat">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><path d="M21 15a2 2 0 0 1-2 2H7l-4 4V5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2z"/></svg>
            <span class="rail-label">Chat</span>
          </button>

          <button type="button" class="rail-item" data-view="data">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><ellipse cx="12" cy="5" rx="9" ry="3"/><path d="M21 12c0 1.66-4 3-9 3s-9-1.34-9-3"/><path d="M3 5v14c0 1.66 4 3 9 3s9-1.34 9-3V5"/></svg>
            <span class="rail-label">Data &amp; SQL</span>
          </button>

          <button type="button" class="rail-item" data-view="engine">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><rect x="4" y="4" width="16" height="16" rx="2"/><rect x="9" y="9" width="6" height="6"/><line x1="9" y1="1" x2="9" y2="4"/><line x1="15" y1="1" x2="15" y2="4"/><line x1="9" y1="20" x2="9" y2="23"/><line x1="15" y1="20" x2="15" y2="23"/><line x1="20" y1="9" x2="23" y2="9"/><line x1="20" y1="14" x2="23" y2="14"/><line x1="1" y1="9" x2="4" y2="9"/><line x1="1" y1="14" x2="4" y2="14"/></svg>
            <span class="rail-label">Engine &amp; Ledger</span>
          </button>
        </nav>
      </div>

      <div class="rail-footer">
        <a class="rail-docs-link" href="./getting-started.html" title="Read Full 12-Chapter Yggdryl Documentation">
          <svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><path d="M2 3h6a4 4 0 0 1 4 4v14a3 3 0 0 0-3-3H2z"/><path d="M22 3h-6a4 4 0 0 0-4 4v14a3 3 0 0 1 3-3h7z"/></svg>
          <span class="rail-label">Docs &nearr;</span>
        </a>
        <button type="button" id="rail-gear-btn" class="rail-gear-btn" title="Configure Simulated 3-Tier Machine Profile" aria-label="Hardware Settings">
          <svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="3"/><path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 0 1 0 2.83 2 2 0 0 1-2.83 0l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 0 1-2 2 2 2 0 0 1-2-2v-.09A1.65 1.65 0 0 0 9 19.4a1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 0 1-2.83 0 2 2 0 0 1 0-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 0 1-2-2 2 2 0 0 1 2-2h.09A1.65 1.65 0 0 0 4.6 9a1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 0 1 0-2.83 2 2 0 0 1 2.83 0l.06.06a1.65 1.65 0 0 0 1.82.33H9a1.65 1.65 0 0 0 1-1.51V3a2 2 0 0 1 2-2 2 2 0 0 1 2 2v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 0 1 2.83 0 2 2 0 0 1 0 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82V9a1.65 1.65 0 0 0 1.51 1H21a2 2 0 0 1 2 2 2 2 0 0 1-2 2h-.09a1.65 1.65 0 0 0-1.51 1z"/></svg>
        </button>
      </div>
    </aside>

    <!-- Scrollable Main Workspace -->
    <main class="ygg-viewport">
      <!-- ================================================================= -->
      <!-- VIEW 1: MODELS (Default Active View)                              -->
      <!-- ================================================================= -->
      <section id="view-models" class="ygg-view active">
        <div class="view-header-row">
          <h1 class="view-title">Models</h1>
          <div class="seg-toggle" role="tablist">
            <button type="button" class="seg-btn" data-subtab="yours">Your models</button>
            <button type="button" class="seg-btn active" data-subtab="explore"><span>🤗</span><span>Explore</span></button>
          </div>
        </div>

        <div class="machine-strip">
          <span class="machine-item">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8"><rect x="2" y="3" width="20" height="14" rx="2"/><line x1="8" y1="21" x2="16" y2="21"/><line x1="12" y1="17" x2="12" y2="21"/></svg>
            <span>Your machine:</span>
            <strong id="mach-name">16-inch MacBook Pro</strong>
            <span id="mach-chip">Apple M4 Max</span>
          </span>
          <span class="machine-item">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8"><rect x="3" y="7" width="18" height="10" rx="2"/><line x1="7" y1="11" x2="7" y2="13"/><line x1="12" y1="11" x2="12" y2="13"/><line x1="17" y1="11" x2="17" y2="13"/></svg>
            <strong id="mach-mem">64 GB</strong>
            <span>memory</span>
          </span>
          <span class="machine-item">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8"><rect x="3" y="4" width="18" height="16" rx="2"/><line x1="3" y1="10" x2="21" y2="10"/><circle cx="7" cy="7" r="1"/><circle cx="7" cy="15" r="1"/></svg>
            <strong id="mach-disk">378 GB</strong>
            <span>free disk</span>
          </span>
          <button type="button" id="machine-switch-btn" class="machine-switch-btn">Switch machine &#9662;</button>
          <span id="wasm-live-badge" class="wasm-live-badge loading">
            <span class="wasm-dot-sm"></span>
            <span id="wasm-live-text">Hydrating WASM...</span>
          </span>
        </div>

        <!-- 1-Click Cross-Platform CLI Install & Portal Navigation Bar -->
        <div class="quick-install-bar">
          <div class="quick-install-left">
            <div class="install-os-toggle" role="tablist" aria-label="Install OS">
              <button type="button" class="install-os-btn active" data-install-os="unix">macOS / Linux</button>
              <button type="button" class="install-os-btn" data-install-os="win">Windows</button>
            </div>
            <code id="quick-install-code" class="quick-install-code">curl -fsSL https://platob.github.io/yggdryl/install.sh | sh</code>
          </div>
          <div class="quick-install-actions">
            <button type="button" id="quick-install-copy" class="ygg-btn ygg-btn-primary" data-copy-text="curl -fsSL https://platob.github.io/yggdryl/install.sh | sh">Copy Install</button>
            <a class="ygg-btn" href="./playground.html">5-Lab WASM Bench &nearr;</a>
            <a class="ygg-btn" href="./docs-home.html">12-Chapter Docs &nearr;</a>
          </div>
        </div>

        <!-- Explore Sub-Pane -->
        <div id="models-explore-pane">
          <div class="search-bar-row">
            <div class="hf-search-box">
              <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><circle cx="11" cy="11" r="8"/><line x1="21" y1="21" x2="16.65" y2="16.65"/></svg>
              <input id="hf-search-input" class="hf-search-input" type="search" placeholder="Search Hugging Face for any model, quant, or finetune — or paste a link" autocomplete="off" />
            </div>

            <div class="families-dropdown-wrap">
              <button type="button" id="families-btn" class="families-btn">
                <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><circle cx="12" cy="12" r="10"/><line x1="12" y1="16" x2="12" y2="12"/><line x1="12" y1="8" x2="12.01" y2="8"/></svg>
                <span id="families-btn-label">Supported families</span>
                <span>&#9662;</span>
              </button>
              <div id="families-popover" class="families-popover">
                <button type="button" class="fam-option active" data-family="all"><span>All architectures</span><span>16+</span></button>
                <button type="button" class="fam-option" data-family="qwen"><span>Qwen3 / Qwen3.5 (Dense &amp; MoE)</span><span>GGUF</span></button>
                <button type="button" class="fam-option" data-family="deep"><span>DeepSeek V3 / R1</span><span>MoE</span></button>
                <button type="button" class="fam-option" data-family="llama"><span>Llama 3.2 / 3.3 / 4</span><span>GGUF</span></button>
                <button type="button" class="fam-option" data-family="mistral"><span>Mistral / Devstral</span><span>GGUF</span></button>
                <button type="button" class="fam-option" data-family="gemma"><span>Gemma 3</span><span>GGUF</span></button>
                <button type="button" class="fam-option" data-family="phi"><span>Phi-4 &amp; SmolLM2</span><span>Edge</span></button>
              </div>
            </div>
          </div>

          <!-- Top 3 Yggdryl Picks -->
          <div class="sec-heading-row">
            <h2 class="sec-heading"><span class="star-cyan">&#9733;</span><span>Yggdryl Picks</span></h2>
          </div>
          <div id="picks-grid" class="picks-grid">${params.prerenderedPicksHtml ?? ""}</div>
          <div id="pick-drawer" class="pick-drawer"></div>

          <!-- Popular on Hugging Face -->
          <div class="sec-heading-row" style="margin-top:26px">
            <h2 class="sec-heading"><span>🤗</span><span>Popular on Hugging Face</span></h2>
            <div class="filter-pills">
              <button type="button" class="filter-pill active" data-tag-filter="popular">Popular</button>
              <button type="button" class="filter-pill" data-tag-filter="moe">Sparse MoE</button>
              <button type="button" class="filter-pill" data-tag-filter="reasoning">Reasoning</button>
              <button type="button" class="filter-pill" data-tag-filter="finetunes">Finetunes</button>
              <button type="button" class="filter-pill" data-tag-filter="aws">&#9729;&#65039; AWS Bedrock &amp; SageMaker</button>
              <button type="button" id="sort-models-btn" class="sort-icon-btn" title="Cycle Sort Order">&#8645; Rank</button>
            </div>
          </div>
          <div id="hf-models-list" class="hf-list">${params.prerenderedRowsHtml ?? ""}</div>
        </div>

        <!-- Your Models Sub-Pane -->
        <div id="models-yours-pane" style="display:none">
          <div class="app-panel" style="margin-bottom:18px">
            <h3>Zero-Copy Local .gguf / .safetensors Header Inspector (Rust WASM)</h3>
            <p>Select any local <code>.gguf</code> or <code>.safetensors</code> file — Yggdryl parses only the leading 2 MiB header slice in your browser without uploading a single byte.</p>
            <input id="header-file-input" class="app-input" type="file" accept=".gguf,.safetensors" />
            <pre id="header-inspect-out" class="app-pre">Waiting for local .gguf or .safetensors file...</pre>
          </div>
          <h2 class="sec-heading" style="margin-bottom:12px">Recommended Local Runtime Targets</h2>
          <div id="yours-models-list"></div>
        </div>
      </section>

      <!-- ================================================================= -->
      <!-- VIEW 2: CONNECTIONS & MCP                                         -->
      <!-- ================================================================= -->
      <section id="view-connections" class="ygg-view">
        <div class="view-header-row">
          <h1 class="view-title">Connections</h1>
          <a class="ygg-btn" href="./api-openai-mcp.html">OpenAI /v1 &amp; MCP Docs &nearr;</a>
        </div>
        <p style="color:var(--app-muted);margin:0 0 18px">
          Connect your local coding harnesses to Yggdryl's OpenAI-compatible <code>http://127.0.0.1:41117/v1</code> and 12-tool Model Context Protocol <code>/mcp</code> server in one command.
        </p>
        <div class="panel-grid">
          ${harnessCardsHtml}
        </div>
      </section>

      <!-- ================================================================= -->
      <!-- VIEW 3: CHAT & @A2A UUIDv7 AGENTS                                 -->
      <!-- ================================================================= -->
      <section id="view-chat" class="ygg-view">
        <div class="view-header-row">
          <h1 class="view-title">Chat &amp; @A2A Agents</h1>
          <a class="ygg-btn" href="./agents-and-a2a.html">UUIDv7 Agent Docs &nearr;</a>
        </div>
        <p style="color:var(--app-muted);margin:0 0 16px">
          Preview recursive <code>@A2A</code> <code>MoeRouter</code> specialist delegation in-browser, or connect to a running local <code>yggdryl serve</code> daemon for live streaming inference.
        </p>
        <div class="panel-grid">
          <div class="app-panel">
            <h3>Prompt &amp; Specialist Router</h3>
            <label class="app-label" for="chat-endpoint-input">Optional Local Daemon URL (<code>yggdryl serve</code>)</label>
            <input id="chat-endpoint-input" class="app-input" type="text" placeholder="http://127.0.0.1:41117 (leave empty for browser @A2A router preview)" />
            <label class="app-label" for="chat-prompt-input">Message</label>
            <textarea id="chat-prompt-input" class="app-textarea" placeholder="Design an Apache Iceberg v3 merge-by pipeline with roaring deletion vectors..."></textarea>
            <div style="margin-top:10px;display:flex;gap:8px">
              <button type="button" id="chat-send-btn" class="ygg-btn ygg-btn-primary">Route &amp; Send</button>
            </div>
          </div>
          <div class="app-panel">
            <h3>@A2A Session Transcript</h3>
            <pre id="chat-log" class="app-pre">Ready. Type a prompt to test @A2A specialist routing &amp; RFC 9562 UUIDv7 frame generation.</pre>
          </div>
        </div>
      </section>

      <!-- ================================================================= -->
      <!-- VIEW 4: UNIVERSAL DATA I/O, DUCKDB SQL & APACHE ICEBERG v3        -->
      <!-- ================================================================= -->
      <section id="view-data" class="ygg-view">
        <div class="view-header-row">
          <h1 class="view-title">Universal Data I/O &amp; SQL</h1>
          <div style="display:flex;gap:8px">
            <a class="ygg-btn" href="./universal-data-io.html">6 WriteModes Guide &nearr;</a>
            <a class="ygg-btn" href="./playground.html">Full 5-Lab WASM Bench &nearr;</a>
          </div>
        </div>
        <p style="color:var(--app-muted);margin:0 0 16px">
          Execute real Apache Arrow 60 / Parquet / Avro / Gzip-JSONL writes (<code>overwrite</code>, <code>merge_by</code>, <code>append_by</code>, <code>overwrite_range</code>, <code>error_if_exists</code>), vectorized SQL, and <code>mem://</code> Apache Iceberg v3 live in your browser via <code>yggdryl_wasm.wasm.gz</code>.
        </p>
        <div class="panel-grid">
          <div class="app-panel">
            <h3>9-Format Table I/O &amp; BySelector (In-Browser WASM)</h3>
            <label class="app-label" for="app-io-file">Virtual File Name</label>
            <input id="app-io-file" class="app-input" type="text" value="events.parquet" />
            <div style="display:grid;grid-template-columns:1fr 1fr;gap:8px">
              <div>
                <label class="app-label" for="app-io-mode">WriteMode</label>
                <select id="app-io-mode" class="app-select">
                  <option value="overwrite">overwrite</option>
                  <option value="merge_by" selected>merge_by (upsert)</option>
                  <option value="append_by">append_by</option>
                  <option value="overwrite_range">overwrite_range</option>
                  <option value="append">append</option>
                  <option value="error_if_exists">error_if_exists</option>
                </select>
              </div>
              <div>
                <label class="app-label" for="app-io-by">--by Key Columns</label>
                <input id="app-io-by" class="app-input" type="text" value="id" />
              </div>
            </div>
            <label class="app-label" for="app-io-rows">JSON Rows</label>
            <textarea id="app-io-rows" class="app-textarea">[{"id":1,"region":"eu","v":120},{"id":2,"region":"us","v":45}]</textarea>
            <div style="margin-top:10px;display:flex;flex-wrap:wrap;gap:8px">
              <button type="button" id="app-io-demo-btn" class="ygg-btn ygg-btn-primary">Run MergeBy Demo</button>
              <button type="button" id="app-io-write-btn" class="ygg-btn">Write &amp; Read</button>
              <button type="button" id="app-io-dl-btn" class="ygg-btn">Download Binary</button>
            </div>
            <pre id="app-io-out" class="app-pre">Click "Run MergeBy Demo" to execute Parquet Overwrite -> Partial MergeBy -> AppendBy in Rust WASM.</pre>
          </div>

          <div class="app-panel">
            <h3>Vectorized SQL &amp; Apache Iceberg v3 (<code>mem://</code>)</h3>
            <label class="app-label" for="app-sql-query">SQL Query</label>
            <input id="app-sql-query" class="app-input" type="text" value="SELECT region, SUM(v) AS total FROM t WHERE v >= 15 GROUP BY region ORDER BY total DESC" />
            <label class="app-label" for="app-sql-rows">Dataset Rows (Committed to Iceberg v3 + DeletionVector <code>v &lt; 15</code>)</label>
            <textarea id="app-sql-rows" class="app-textarea">[{"id":1,"region":"EU","v":25},{"id":2,"region":"EU","v":55},{"id":3,"region":"US","v":10},{"id":4,"region":"APAC","v":70}]</textarea>
            <div style="margin-top:10px">
              <button type="button" id="app-sql-ice-btn" class="ygg-btn ygg-btn-primary">Execute SQL &amp; Iceberg v3 DeletionVector</button>
            </div>
            <pre id="app-sql-out" class="app-pre">Click "Execute SQL &amp; Iceberg v3 DeletionVector" to run live in WebAssembly.</pre>
          </div>
        </div>
      </section>

      <!-- ================================================================= -->
      <!-- VIEW 5: 3-TIER ENGINE & CRASH-PROOF MEMORYLEDGER                  -->
      <!-- ================================================================= -->
      <section id="view-engine" class="ygg-view">
        <div class="view-header-row">
          <h1 class="view-title">Engine &amp; MemoryLedger</h1>
          <div style="display:flex;gap:8px">
            <a class="ygg-btn" href="./engine-and-memory-ledger.html">MemoryLedger Architecture &nearr;</a>
            <a class="ygg-btn" href="./cli-reference.html">All ${params.cliCommandCount || 29} CLI Commands &nearr;</a>
          </div>
        </div>
        <p style="color:var(--app-muted);margin:0 0 16px">
          Single-authority <code>Committed</code> vs <code>Reclaimable Cache</code> reservation accounting across <code>DeviceVram</code>, <code>HostRam</code>, and <code>VolumeSsd</code>.
        </p>
        <div id="engine-tier-cards" class="panel-grid" style="margin-bottom:16px"></div>
        <div class="app-panel">
          <h3>7-Step Transactional Model Admission Simulator</h3>
          <div style="display:flex;flex-wrap:wrap;gap:8px;align-items:center;margin-top:8px">
            <input id="engine-model-id" class="app-input" style="max-width:260px" type="text" value="qwen3-8b-q4" />
            <button type="button" id="engine-admit-btn" class="ygg-btn ygg-btn-primary">Admit Model into Ledger</button>
            <button type="button" id="engine-flex-btn" class="ygg-btn">Flex / Reclaim Idle Cache</button>
          </div>
          <pre id="engine-ledger-out" class="app-pre">Loading MemoryLedger state from yggdryl_wasm.wasm.gz...</pre>
        </div>
      </section>
    </main>
  </div>

  <!-- Hardware Profile Modal -->
  <div id="hw-modal" class="modal-backdrop" role="dialog" aria-modal="true" aria-label="Configure Machine Profile">
    <div class="modal-card">
      <h2>3-Tier Machine Profile</h2>
      <p style="color:var(--app-muted);font-size:13px;margin:0 0 14px">
        Select a hardware topology to recompute all model throughput estimates, residency bars, and context negotiations live via <code>@yggdryl/wasm</code>:
      </p>
      <label class="app-label" for="modal-preset-select">Hardware Preset</label>
      <select id="modal-preset-select" class="app-select"></select>
      <div style="display:flex;justify-content:flex-end;gap:10px;margin-top:18px">
        <button type="button" id="hw-modal-close" class="ygg-btn">Cancel</button>
        <button type="button" id="modal-apply-btn" class="ygg-btn ygg-btn-primary">Apply &amp; Recompute</button>
      </div>
    </div>
  </div>

  ${safeInlineCatalogScript}<script type="module" src="./assets/app-workbench.js"></script>
</body>
</html>
`;
}

