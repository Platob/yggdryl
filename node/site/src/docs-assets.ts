/**
 * Static CSS and client-side ES module scripts emitted into `doc/assets/`
 * for the Yggdryl GitHub Pages Documentation & Interactive Browser WASM Portal.
 */

export const DOCS_STYLES_CSS = `:root {
  --bg: #090d16;
  --bg-elev: #0e1525;
  --bg-card: #131c2e;
  --bg-code: #0b111e;
  --bg-input: #0b101d;
  --border: #1f2d47;
  --border-hi: #38bdf8;
  --text: #e6eefc;
  --text-soft: #c5d4ee;
  --muted: #8ca1c5;
  --cyan: #38bdf8;
  --emerald: #34d399;
  --amber: #fbbf24;
  --rose: #fb7185;
  --violet: #a78bfa;
  --mono: "JetBrains Mono", "Cascadia Code", "Fira Code", ui-monospace, SFMono-Regular, Consolas, monospace;
  --sans: Inter, -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
  --shadow: 0 12px 32px rgba(0, 0, 0, 0.36);
}
html[data-theme="light"] {
  --bg: #f8fafc;
  --bg-elev: #ffffff;
  --bg-card: #f1f5f9;
  --bg-code: #0f172a;
  --bg-input: #ffffff;
  --border: #cbd5e1;
  --border-hi: #0284c7;
  --text: #0f172a;
  --text-soft: #1e293b;
  --muted: #475569;
  --cyan: #0284c7;
  --emerald: #059669;
  --amber: #d97706;
  --rose: #e11d48;
  --violet: #7c3aed;
  --shadow: 0 10px 28px rgba(15, 23, 42, 0.08);
}
* { box-sizing: border-box; }
html, body {
  margin: 0;
  padding: 0;
  background: var(--bg);
  color: var(--text);
  font-family: var(--sans);
  font-size: 15px;
  line-height: 1.65;
  scroll-behavior: smooth;
}
a { color: var(--cyan); text-decoration: none; }
a:hover { text-decoration: underline; }

/* Top Navigation Bar */
.doc-topbar {
  position: sticky;
  top: 0;
  z-index: 60;
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 14px;
  padding: 11px 22px;
  background: rgba(9, 13, 22, 0.9);
  backdrop-filter: blur(12px);
  border-bottom: 1px solid var(--border);
}
html[data-theme="light"] .doc-topbar {
  background: rgba(255, 255, 255, 0.92);
}
.brand-link {
  display: inline-flex;
  align-items: center;
  gap: 10px;
  color: var(--text);
  font-weight: 700;
  font-size: 16px;
  letter-spacing: 0.01em;
}
.brand-link:hover { text-decoration: none; }
.brand-link img { width: 28px; height: 28px; }
.brand-badge {
  font-family: var(--mono);
  font-size: 11px;
  font-weight: 600;
  padding: 2px 7px;
  border-radius: 999px;
  background: rgba(56, 189, 248, 0.14);
  color: var(--cyan);
  border: 1px solid rgba(56, 189, 248, 0.35);
}
.topbar-nav {
  display: flex;
  align-items: center;
  flex-wrap: wrap;
  gap: 10px;
}
.top-link {
  color: var(--muted);
  font-size: 13.5px;
  font-weight: 600;
  padding: 6px 10px;
  border-radius: 7px;
  transition: all 0.14s ease;
}
.top-link:hover, .top-link.active {
  color: var(--text);
  background: rgba(56, 189, 248, 0.11);
  text-decoration: none;
}
.top-link.cta-wasm {
  color: #06121d;
  background: linear-gradient(135deg, #38bdf8, #34d399);
  font-weight: 700;
}
.top-link.cta-wasm:hover {
  filter: brightness(1.06);
}
.search-trigger {
  display: inline-flex;
  align-items: center;
  gap: 10px;
  background: var(--bg-input);
  color: var(--muted);
  border: 1px solid var(--border);
  border-radius: 8px;
  padding: 6px 12px;
  font-size: 13px;
  cursor: pointer;
  min-width: 200px;
  justify-content: space-between;
}
.search-trigger:hover { border-color: var(--border-hi); color: var(--text); }
.kbd {
  font-family: var(--mono);
  font-size: 11px;
  padding: 1px 6px;
  border-radius: 5px;
  border: 1px solid var(--border);
  background: var(--bg-card);
}
.icon-btn {
  background: var(--bg-card);
  color: var(--text);
  border: 1px solid var(--border);
  border-radius: 8px;
  padding: 6px 10px;
  font-size: 12px;
  font-weight: 600;
  cursor: pointer;
}
.icon-btn:hover { border-color: var(--border-hi); }
.menu-toggle { display: none; }

/* 3-Column Shell */
.doc-shell {
  max-width: 1480px;
  margin: 0 auto;
  display: grid;
  grid-template-columns: 278px minmax(0, 1fr) 240px;
  gap: 28px;
  padding: 24px 22px 64px;
}
.doc-shell.wide-shell {
  grid-template-columns: 260px minmax(0, 1fr);
}
.doc-sidebar {
  position: sticky;
  top: 72px;
  align-self: start;
  max-height: calc(100vh - 92px);
  overflow-y: auto;
  padding-right: 8px;
}
.nav-group-title {
  font-size: 11px;
  font-weight: 700;
  text-transform: uppercase;
  letter-spacing: 0.08em;
  color: var(--muted);
  margin: 16px 0 6px;
  padding: 0 10px;
}
.nav-group-title:first-child { margin-top: 0; }
.side-link {
  display: flex;
  align-items: center;
  gap: 8px;
  padding: 7px 10px;
  border-radius: 8px;
  color: var(--text-soft);
  font-size: 13.5px;
  margin-bottom: 2px;
  border-left: 2px solid transparent;
}
.side-link:hover {
  background: rgba(56, 189, 248, 0.08);
  color: var(--text);
  text-decoration: none;
}
.side-link.active {
  background: rgba(56, 189, 248, 0.14);
  color: var(--cyan);
  font-weight: 600;
  border-left-color: var(--cyan);
}
.side-num {
  font-family: var(--mono);
  font-size: 11px;
  color: var(--muted);
  min-width: 20px;
}

/* Main Article Content */
.doc-main {
  min-width: 0;
  max-width: 900px;
}
.wide-shell .doc-main {
  max-width: none;
}
.doc-breadcrumbs {
  display: flex;
  align-items: center;
  justify-content: space-between;
  flex-wrap: wrap;
  gap: 8px;
  font-size: 12.5px;
  color: var(--muted);
  margin-bottom: 14px;
}
.doc-article h1 {
  font-size: 30px;
  line-height: 1.22;
  margin: 0 0 16px;
  letter-spacing: -0.015em;
}
.doc-article h2 {
  font-size: 21px;
  line-height: 1.3;
  margin: 34px 0 12px;
  padding-bottom: 7px;
  border-bottom: 1px solid var(--border);
}
.doc-article h3 {
  font-size: 17px;
  margin: 24px 0 8px;
  color: var(--text);
}
.doc-article h4 {
  font-size: 15px;
  margin: 18px 0 6px;
}
.heading-anchor {
  opacity: 0;
  margin-left: 8px;
  font-size: 0.85em;
  color: var(--muted);
  transition: opacity 0.14s;
}
h1:hover .heading-anchor,
h2:hover .heading-anchor,
h3:hover .heading-anchor,
h4:hover .heading-anchor { opacity: 1; }
.doc-article p {
  margin: 0 0 14px;
  color: var(--text-soft);
}
.doc-list {
  margin: 0 0 16px;
  padding-left: 22px;
  color: var(--text-soft);
}
.doc-list li { margin-bottom: 6px; }
.doc-divider {
  border: 0;
  border-top: 1px solid var(--border);
  margin: 28px 0;
}
p code, li code, td code, th code {
  font-family: var(--mono);
  font-size: 0.88em;
  background: var(--bg-card);
  border: 1px solid var(--border);
  padding: 1px 6px;
  border-radius: 5px;
  color: var(--cyan);
}

/* Code Blocks */
.code-block {
  margin: 16px 0 20px;
  border-radius: 10px;
  border: 1px solid var(--border);
  background: var(--bg-code);
  overflow: hidden;
}
.code-header {
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding: 6px 12px;
  background: rgba(255, 255, 255, 0.03);
  border-bottom: 1px solid rgba(255, 255, 255, 0.08);
}
.code-lang {
  font-family: var(--mono);
  font-size: 11px;
  text-transform: uppercase;
  letter-spacing: 0.06em;
  color: #93c5fd;
}
.copy-btn {
  background: rgba(56, 189, 248, 0.12);
  color: #e2e8f0;
  border: 1px solid rgba(56, 189, 248, 0.3);
  border-radius: 6px;
  padding: 2px 9px;
  font-size: 11.5px;
  font-family: var(--mono);
  cursor: pointer;
}
.copy-btn:hover { background: rgba(56, 189, 248, 0.25); }
.code-block pre {
  margin: 0;
  padding: 14px 16px;
  overflow-x: auto;
  font-family: var(--mono);
  font-size: 13px;
  line-height: 1.55;
  color: #e2e8f0;
}
.tok-comment { color: #64748b; font-style: italic; }
.tok-str { color: #6ee7b7; }
.tok-kw { color: #7dd3fc; font-weight: 600; }
.tok-cmd { color: #fbbf24; font-weight: 600; }

/* Architecture Flow Diagram Cards */
.diagram-card {
  margin: 18px 0 22px;
  padding: 16px;
  border-radius: 12px;
  background: var(--bg-card);
  border: 1px solid var(--border);
}
.diagram-header {
  display: flex;
  align-items: center;
  justify-content: space-between;
  margin-bottom: 12px;
}
.diagram-badge {
  font-family: var(--mono);
  font-size: 11px;
  text-transform: uppercase;
  letter-spacing: 0.06em;
  color: var(--emerald);
  background: rgba(52, 211, 153, 0.12);
  border: 1px solid rgba(52, 211, 153, 0.32);
  padding: 2px 8px;
  border-radius: 999px;
}
.diagram-grid {
  display: flex;
  flex-direction: column;
  gap: 8px;
}
.diag-flow-row {
  display: grid;
  grid-template-columns: minmax(140px, 1fr) auto minmax(140px, 1fr);
  align-items: center;
  gap: 10px;
}
.diag-node {
  padding: 8px 12px;
  border-radius: 8px;
  background: var(--bg-elev);
  border: 1px solid var(--border);
  font-family: var(--mono);
  font-size: 12.5px;
  color: var(--text);
}
.diag-node-target {
  border-color: rgba(56, 189, 248, 0.4);
}
.diag-arrow {
  display: inline-flex;
  flex-direction: column;
  align-items: center;
  color: var(--cyan);
  font-weight: 700;
  padding: 0 4px;
}
.diag-edge-label {
  font-family: var(--mono);
  font-size: 10.5px;
  font-weight: 500;
  color: var(--amber);
  white-space: nowrap;
}

/* Alerts */
.doc-alert {
  margin: 16px 0 20px;
  padding: 13px 16px;
  border-radius: 10px;
  border-left: 4px solid var(--cyan);
  background: var(--bg-card);
}
.doc-alert-title {
  font-family: var(--mono);
  font-size: 11.5px;
  font-weight: 700;
  letter-spacing: 0.06em;
  margin-bottom: 4px;
  color: var(--cyan);
}
.doc-alert-tip { border-left-color: var(--emerald); }
.doc-alert-tip .doc-alert-title { color: var(--emerald); }
.doc-alert-important { border-left-color: var(--violet); }
.doc-alert-important .doc-alert-title { color: var(--violet); }
.doc-alert-warning, .doc-alert-caution { border-left-color: var(--amber); }
.doc-alert-warning .doc-alert-title, .doc-alert-caution .doc-alert-title { color: var(--amber); }

/* Tables */
.table-wrap {
  margin: 16px 0 22px;
  overflow-x: auto;
  border-radius: 10px;
  border: 1px solid var(--border);
}
.doc-table {
  width: 100%;
  border-collapse: collapse;
  font-size: 13.5px;
}
.doc-table th {
  background: var(--bg-card);
  color: var(--text);
  font-weight: 600;
  padding: 9px 12px;
  border-bottom: 1px solid var(--border);
}
.doc-table td {
  padding: 8px 12px;
  border-bottom: 1px solid var(--border);
  color: var(--text-soft);
  vertical-align: top;
}
.doc-table tr:last-child td { border-bottom: 0; }
.doc-table tbody tr:hover { background: rgba(56, 189, 248, 0.04); }

/* Right Sticky TOC */
.doc-toc {
  position: sticky;
  top: 72px;
  align-self: start;
  max-height: calc(100vh - 92px);
  overflow-y: auto;
  font-size: 12.5px;
  border-left: 1px solid var(--border);
  padding-left: 14px;
}
.toc-title {
  font-size: 11px;
  font-weight: 700;
  text-transform: uppercase;
  letter-spacing: 0.08em;
  color: var(--muted);
  margin-bottom: 8px;
}
.toc-link {
  display: block;
  color: var(--muted);
  padding: 4px 0;
  line-height: 1.4;
}
.toc-link.toc-h3 { padding-left: 12px; font-size: 12px; }
.toc-link:hover, .toc-link.active {
  color: var(--cyan);
  text-decoration: none;
}

/* Prev / Next Pager */
.doc-pager {
  display: grid;
  grid-template-columns: repeat(2, minmax(0, 1fr));
  gap: 14px;
  margin-top: 40px;
  padding-top: 22px;
  border-top: 1px solid var(--border);
}
.pager-card {
  display: block;
  padding: 14px 16px;
  border-radius: 10px;
  border: 1px solid var(--border);
  background: var(--bg-card);
  transition: border-color 0.14s;
}
.pager-card:hover {
  border-color: var(--border-hi);
  text-decoration: none;
}
.pager-card.next { text-align: right; }
.pager-dir {
  font-size: 11px;
  text-transform: uppercase;
  letter-spacing: 0.06em;
  color: var(--muted);
}
.pager-title {
  font-size: 14.5px;
  font-weight: 600;
  color: var(--cyan);
  margin-top: 3px;
}

/* Landing Hero & Feature Cards */
.hero-banner {
  padding: 28px;
  border-radius: 16px;
  background: radial-gradient(circle at top right, rgba(56, 189, 248, 0.16), transparent 55%),
              radial-gradient(circle at bottom left, rgba(52, 211, 153, 0.12), transparent 50%),
              var(--bg-card);
  border: 1px solid var(--border);
  margin-bottom: 26px;
}
.hero-banner h1 {
  font-size: 34px;
  margin: 8px 0 12px;
}
.hero-lead {
  font-size: 16px;
  color: var(--text-soft);
  max-width: 780px;
  margin-bottom: 20px;
}
.hero-actions {
  display: flex;
  flex-wrap: wrap;
  gap: 12px;
}
.btn {
  display: inline-flex;
  align-items: center;
  gap: 8px;
  padding: 9px 16px;
  border-radius: 9px;
  font-size: 13.5px;
  font-weight: 600;
  border: 1px solid var(--border);
  background: var(--bg-elev);
  color: var(--text);
  cursor: pointer;
}
.btn:hover { border-color: var(--border-hi); text-decoration: none; }
.btn-primary {
  background: linear-gradient(135deg, #38bdf8, #34d399);
  color: #05131f;
  border-color: transparent;
  font-weight: 700;
}
.card-grid {
  display: grid;
  grid-template-columns: repeat(auto-fill, minmax(265px, 1fr));
  gap: 14px;
  margin: 18px 0 28px;
}
.feature-card {
  display: block;
  padding: 16px;
  border-radius: 12px;
  background: var(--bg-card);
  border: 1px solid var(--border);
  transition: transform 0.14s ease, border-color 0.14s ease;
}
.feature-card:hover {
  transform: translateY(-2px);
  border-color: var(--border-hi);
  text-decoration: none;
}
.feature-card h3 {
  margin: 6px 0 6px;
  font-size: 15.5px;
  color: var(--text);
}
.feature-card p {
  margin: 0;
  font-size: 13px;
  color: var(--muted);
}

/* Search Modal */
.search-backdrop {
  display: none;
  position: fixed;
  inset: 0;
  z-index: 100;
  background: rgba(3, 7, 18, 0.75);
  backdrop-filter: blur(4px);
  padding: 8vh 16px 16px;
}
.search-backdrop.open { display: block; }
.search-modal {
  max-width: 680px;
  margin: 0 auto;
  background: var(--bg-elev);
  border: 1px solid var(--border-hi);
  border-radius: 14px;
  box-shadow: var(--shadow);
  overflow: hidden;
}
.search-input-row {
  display: flex;
  align-items: center;
  padding: 12px 16px;
  border-bottom: 1px solid var(--border);
  gap: 10px;
}
.search-input {
  flex: 1;
  background: transparent;
  border: 0;
  outline: none;
  color: var(--text);
  font-size: 15px;
  font-family: var(--sans);
}
.search-results {
  max-height: 58vh;
  overflow-y: auto;
  padding: 8px;
}
.search-hit {
  display: block;
  padding: 10px 12px;
  border-radius: 8px;
  margin-bottom: 4px;
}
.search-hit:hover {
  background: rgba(56, 189, 248, 0.12);
  text-decoration: none;
}
.search-hit-title {
  font-weight: 600;
  font-size: 14px;
  color: var(--cyan);
}
.search-hit-snippet {
  font-size: 12.5px;
  color: var(--muted);
  margin-top: 2px;
}

/* Interactive Browser WASM Playground */
.wasm-status-bar {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  padding: 14px 18px;
  border-radius: 12px;
  background: var(--bg-card);
  border: 1px solid var(--border);
  margin-bottom: 18px;
}
.status-pill {
  display: inline-flex;
  align-items: center;
  gap: 8px;
  padding: 4px 12px;
  border-radius: 999px;
  font-family: var(--mono);
  font-size: 12px;
  background: var(--bg-elev);
  border: 1px solid var(--border);
}
.status-dot {
  width: 9px;
  height: 9px;
  border-radius: 50%;
  background: var(--amber);
}
.status-dot.ready { background: var(--emerald); }
.lab-tabs {
  display: flex;
  flex-wrap: wrap;
  gap: 8px;
  margin-bottom: 18px;
}
.lab-tab {
  padding: 8px 14px;
  border-radius: 9px;
  border: 1px solid var(--border);
  background: var(--bg-card);
  color: var(--muted);
  font-weight: 600;
  font-size: 13px;
  cursor: pointer;
}
.lab-tab.active {
  color: var(--cyan);
  border-color: var(--cyan);
  background: rgba(56, 189, 248, 0.14);
}
.lab-panel { display: none; }
.lab-panel.active { display: block; }
.lab-grid {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(340px, 1fr));
  gap: 16px;
}
.lab-card {
  padding: 16px;
  border-radius: 12px;
  background: var(--bg-card);
  border: 1px solid var(--border);
}
.lab-card h3 { margin: 0 0 10px; font-size: 16px; }
.field-label {
  display: block;
  font-size: 12px;
  font-weight: 600;
  color: var(--muted);
  margin: 10px 0 4px;
}
.lab-input, .lab-select, .lab-textarea {
  width: 100%;
  padding: 8px 10px;
  border-radius: 8px;
  border: 1px solid var(--border);
  background: var(--bg-input);
  color: var(--text);
  font-family: var(--mono);
  font-size: 12.5px;
}
.lab-textarea { min-height: 112px; resize: vertical; }
.lab-actions {
  display: flex;
  flex-wrap: wrap;
  gap: 8px;
  margin-top: 12px;
}
.lab-output {
  margin-top: 12px;
  padding: 12px;
  border-radius: 8px;
  background: var(--bg-code);
  border: 1px solid var(--border);
  color: #e2e8f0;
  font-family: var(--mono);
  font-size: 12px;
  max-height: 420px;
  overflow: auto;
  white-space: pre-wrap;
}

.doc-footer {
  margin-top: 44px;
  padding-top: 18px;
  border-top: 1px solid var(--border);
  font-size: 12.5px;
  color: var(--muted);
  display: flex;
  flex-wrap: wrap;
  justify-content: space-between;
  gap: 10px;
}

@media (max-width: 1160px) {
  .doc-shell { grid-template-columns: 250px minmax(0, 1fr); }
  .doc-toc { display: none; }
}
@media (max-width: 840px) {
  .menu-toggle { display: inline-flex; }
  .doc-shell, .doc-shell.wide-shell { grid-template-columns: minmax(0, 1fr); }
  .doc-sidebar {
    display: none;
    position: fixed;
    top: 56px;
    left: 0;
    right: 0;
    bottom: 0;
    z-index: 55;
    background: var(--bg-elev);
    padding: 18px 22px;
    max-height: none;
  }
  .doc-sidebar.open { display: block; }
  .diag-flow-row { grid-template-columns: 1fr; text-align: center; }
  .doc-pager { grid-template-columns: 1fr; }
}
`;

export const DOCS_APP_JS = `(() => {
  // 1. Theme toggle
  const savedTheme = localStorage.getItem("yggdryl-docs-theme");
  if (savedTheme === "light" || savedTheme === "dark") {
    document.documentElement.setAttribute("data-theme", savedTheme);
  }
  const themeBtn = document.getElementById("theme-toggle");
  if (themeBtn) {
    const syncLabel = () => {
      const cur = document.documentElement.getAttribute("data-theme") || "dark";
      themeBtn.textContent = cur === "light" ? "Dark" : "Light";
    };
    syncLabel();
    themeBtn.addEventListener("click", () => {
      const cur = document.documentElement.getAttribute("data-theme") || "dark";
      const next = cur === "light" ? "dark" : "light";
      document.documentElement.setAttribute("data-theme", next);
      localStorage.setItem("yggdryl-docs-theme", next);
      syncLabel();
    });
  }

  // 2. Mobile drawer toggle
  const menuBtn = document.getElementById("menu-toggle");
  const sidebar = document.getElementById("doc-sidebar");
  if (menuBtn && sidebar) {
    menuBtn.addEventListener("click", () => {
      sidebar.classList.toggle("open");
    });
  }

  // 3. 1-Click Copy on code blocks
  document.querySelectorAll("[data-copy-code]").forEach((btn) => {
    btn.addEventListener("click", async () => {
      const block = btn.closest(".code-block");
      const codeEl = block ? block.querySelector("pre code") : null;
      if (!codeEl) return;
      try {
        await navigator.clipboard.writeText(codeEl.textContent || "");
        const prev = btn.textContent;
        btn.textContent = "Copied!";
        setTimeout(() => { btn.textContent = prev || "Copy"; }, 1400);
      } catch {
        btn.textContent = "Failed";
      }
    });
  });

  // 4. Right TOC Scroll-Spy
  const tocLinks = Array.from(document.querySelectorAll(".toc-link"));
  if (tocLinks.length > 0 && "IntersectionObserver" in window) {
    const map = new Map();
    tocLinks.forEach((a) => {
      const id = (a.getAttribute("href") || "").replace(/^#/, "");
      if (id) map.set(id, a);
    });
    const observer = new IntersectionObserver(
      (entries) => {
        for (const entry of entries) {
          if (entry.isIntersecting) {
            tocLinks.forEach((l) => l.classList.remove("active"));
            const link = map.get(entry.target.id);
            if (link) link.classList.add("active");
            break;
          }
        }
      },
      { rootMargin: "0px 0px -72% 0px", threshold: 0.1 }
    );
    map.forEach((_link, id) => {
      const el = document.getElementById(id);
      if (el) observer.observe(el);
    });
  }

  // 5. Instant Client-Side Full-Text Search (Ctrl+K or /)
  const backdrop = document.getElementById("search-backdrop");
  const openBtn = document.getElementById("search-open");
  const closeBtn = document.getElementById("search-close");
  const input = document.getElementById("search-input");
  const resultsEl = document.getElementById("search-results");
  let searchIndex = Array.isArray(window.__YGGDRYL_SEARCH_INDEX__)
    ? window.__YGGDRYL_SEARCH_INDEX__
    : null;

  async function ensureIndex() {
    if (searchIndex) return searchIndex;
    try {
      const resp = await fetch("./assets/search-index.json");
      if (resp.ok) {
        searchIndex = await resp.json();
      }
    } catch {
      searchIndex = [];
    }
    return searchIndex || [];
  }

  function escapeHtml(s) {
    return String(s)
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;")
      .replace(/"/g, "&quot;");
  }

  async function renderSearch(query) {
    if (!resultsEl) return;
    const docs = await ensureIndex();
    const q = (query || "").trim().toLowerCase();
    const terms = q.split(/\\s+/).filter(Boolean);

    const scored = docs
      .map((item) => {
        if (terms.length === 0) return { item, score: 1 };
        const titleLower = (item.title || "").toLowerCase();
        const summaryLower = (item.summary || "").toLowerCase();
        const textLower = (item.text || "").toLowerCase();
        let score = 0;
        for (const t of terms) {
          if (titleLower.includes(t)) score += 12;
          if (summaryLower.includes(t)) score += 6;
          if (textLower.includes(t)) score += 2;
        }
        return { item, score };
      })
      .filter((x) => x.score > 0)
      .sort((a, b) => b.score - a.score)
      .slice(0, 12);

    if (scored.length === 0) {
      resultsEl.innerHTML = '<div style="padding:14px;color:var(--muted)">No matching documentation sections found.</div>';
      return;
    }

    resultsEl.innerHTML = scored
      .map(({ item }) => {
        let snippet = item.summary || (item.text || "").slice(0, 150);
        if (terms.length > 0 && item.text) {
          const pos = item.text.toLowerCase().indexOf(terms[0]);
          if (pos >= 0) {
            const start = Math.max(0, pos - 45);
            snippet = (start > 0 ? "..." : "") + item.text.slice(start, start + 150) + "...";
          }
        }
        return '<a class="search-hit" href="' + escapeHtml(item.href) + '">' +
          '<div class="search-hit-title">' + escapeHtml(item.title) + '</div>' +
          '<div class="search-hit-snippet">' + escapeHtml(snippet) + '</div>' +
        '</a>';
      })
      .join("");
  }

  function openSearch() {
    if (!backdrop) return;
    backdrop.classList.add("open");
    renderSearch(input ? input.value : "");
    if (input) setTimeout(() => input.focus(), 20);
  }

  function closeSearch() {
    if (!backdrop) return;
    backdrop.classList.remove("open");
  }

  if (openBtn) openBtn.addEventListener("click", openSearch);
  if (closeBtn) closeBtn.addEventListener("click", closeSearch);
  if (backdrop) {
    backdrop.addEventListener("click", (e) => {
      if (e.target === backdrop) closeSearch();
    });
  }
  if (input) {
    input.addEventListener("input", () => renderSearch(input.value));
  }
  document.addEventListener("keydown", (e) => {
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "k") {
      e.preventDefault();
      openSearch();
    } else if (e.key === "/" && document.activeElement && !["INPUT", "TEXTAREA", "SELECT"].includes(document.activeElement.tagName)) {
      e.preventDefault();
      openSearch();
    } else if (e.key === "Escape") {
      closeSearch();
    }
  });
})();
`;

export const DOCS_PLAYGROUND_JS = `import {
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
      "[Pre-Rendered @yggdryl/wasm Build Snapshot — Load WASM Engine for Custom Interactive Runs]\\n\\n" +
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
        ioOut.textContent = "[Verified @yggdryl/wasm Build Trace]\\n" + pretty(liveCatalog.dataIoTrace);
      }
      const iceOut = document.getElementById("ice-output");
      if (iceOut && liveCatalog.icebergTrace) {
        iceOut.textContent = "[Verified @yggdryl/wasm Iceberg v3 Trace]\\n" + pretty(liveCatalog.icebergTrace);
      }
      const mcpOut = document.getElementById("uri-output");
      if (mcpOut && liveCatalog.uriExamples) {
        mcpOut.textContent = "[Verified @yggdryl/wasm URI & MCP Snapshot]\\n" + pretty({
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
    .join("\\n");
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
`;
