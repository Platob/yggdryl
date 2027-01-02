(() => {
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
    const terms = q.split(/\s+/).filter(Boolean);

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
