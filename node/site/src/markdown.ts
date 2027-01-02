/**
 * Lightweight, zero-dependency GitHub-Flavored Markdown (GFM) compiler for Yggdryl Docs.
 *
 * Supports headings with deterministic slug IDs & extracted TOC, GFM pipe tables,
 * GitHub alerts (`> [!NOTE]`, `> [!TIP]`, `> [!IMPORTANT]`, `> [!WARNING]`, `> [!CAUTION]`),
 * fenced code blocks with copy buttons & token highlighting, Mermaid diagram cards,
 * nested lists, blockquotes, inline formatting, and automatic `.md` -> `.html` link mapping.
 */

export interface TocEntry {
  level: number;
  id: string;
  text: string;
}

export interface RenderedMarkdown {
  title: string;
  html: string;
  plainText: string;
  toc: TocEntry[];
}

export function escapeHtml(raw: string): string {
  return raw
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;")
    .replace(/'/g, "&#39;");
}

export function slugifyHeading(text: string): string {
  const clean = text
    .replace(/`([^`]+)`/g, "$1")
    .replace(/\[([^\]]+)\]\([^)]+\)/g, "$1")
    .replace(/<[^>]+>/g, "")
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, "-")
    .replace(/^-+|-+$/g, "");
  return clean || "section";
}

function highlightCodeTokens(code: string, lang: string): string {
  const escaped = escapeHtml(code);
  const lower = lang.toLowerCase();
  if (lower === "text" || lower === "plain" || !lower) {
    return escaped;
  }

  return escaped
    .split("\n")
    .map((line) => {
      if ((lower === "bash" || lower === "sh" || lower === "powershell" || lower === "yaml") && /^\s*#/.test(line)) {
        return `<span class="tok-comment">${line}</span>`;
      }
      if ((lower === "typescript" || lower === "ts" || lower === "javascript" || lower === "js" || lower === "rust") && /^\s*\/\//.test(line)) {
        return `<span class="tok-comment">${line}</span>`;
      }
      if (lower === "sql" && /^\s*--/.test(line)) {
        return `<span class="tok-comment">${line}</span>`;
      }

      let out = line.replace(
        /(&quot;[^&]*?&quot;|&#39;[^&]*?&#39;)/g,
        '<span class="tok-str">$1</span>',
      );

      if (lower === "sql") {
        out = out.replace(
          /\b(SELECT|FROM|WHERE|GROUP|BY|ORDER|LEFT|RIGHT|INNER|JOIN|ON|AS|COUNT|SUM|AVG|MIN|MAX|IN|AND|OR|NOT|DESC|ASC|LIMIT|CASE|WHEN|THEN|ELSE|END|UPPER|LOWER|COALESCE)\b/g,
          '<span class="tok-kw">$1</span>',
        );
      } else if (lower === "typescript" || lower === "ts" || lower === "javascript" || lower === "js") {
        out = out.replace(
          /\b(import|from|export|const|let|var|async|await|function|return|new|class|interface|type|if|else|for|of|true|false|null)\b/g,
          '<span class="tok-kw">$1</span>',
        );
      } else if (lower === "rust" || lower === "rs") {
        out = out.replace(
          /\b(pub|fn|async|await|let|mut|struct|enum|trait|impl|for|match|use|mod|return|Self|Result|Ok|Err|Some|None)\b/g,
          '<span class="tok-kw">$1</span>',
        );
      } else if (lower === "bash" || lower === "sh" || lower === "powershell") {
        out = out.replace(
          /^(\s*)(yggdryl|npm|node|cargo|rustup|curl|git)\b/,
          '$1<span class="tok-cmd">$2</span>',
        );
      }
      return out;
    })
    .join("\n");
}

function renderMermaidDiagramCard(source: string): string {
  const lines = source
    .split("\n")
    .map((l) => l.trim())
    .filter((l) => l && !l.startsWith("flowchart") && !l.startsWith("graph") && !l.startsWith("subgraph") && l !== "end");

  const edges: Array<{ from: string; edge: string; to: string }> = [];
  const labelMap = new Map<string, string>();

  const registerNode = (token: string): string => {
    const trimmed = token.trim();
    const match = /^([A-Za-z0-9_]+)(?:\["([^"]+)"\]|\[([^\]]+)\])?$/.exec(trimmed);
    if (match) {
      const id = match[1]!;
      const label = match[2] ?? match[3];
      if (label) labelMap.set(id, label);
      return id;
    }
    return trimmed;
  };

  for (const line of lines) {
    const arrowMatch = /^(.+?)\s*-->(?:\|"?([^"|]+)"?\|)?\s*(.+)$/.exec(line);
    if (arrowMatch) {
      const fromId = registerNode(arrowMatch[1]!);
      const edgeLabel = arrowMatch[2]?.trim() ?? "";
      const toId = registerNode(arrowMatch[3]!);
      edges.push({ from: fromId, edge: edgeLabel, to: toId });
    } else {
      registerNode(line);
    }
  }

  if (edges.length === 0) {
    return `<div class="diagram-card"><div class="diagram-header">Architecture Diagram</div><pre class="mermaid-raw"><code>${escapeHtml(source)}</code></pre></div>`;
  }

  const stepsHtml = edges
    .map((e) => {
      const fromLabel = escapeHtml(labelMap.get(e.from) ?? e.from);
      const toLabel = escapeHtml(labelMap.get(e.to) ?? e.to);
      const badge = e.edge ? `<span class="diag-edge-label">${escapeHtml(e.edge)}</span>` : "";
      return `<div class="diag-flow-row">
        <div class="diag-node">${fromLabel}</div>
        <div class="diag-arrow">${badge}<span>&rarr;</span></div>
        <div class="diag-node diag-node-target">${toLabel}</div>
      </div>`;
    })
    .join("\n");

  return `<div class="diagram-card" role="figure" aria-label="Architecture Flow Diagram">
    <div class="diagram-header">
      <span class="diagram-badge">Architecture Flow</span>
    </div>
    <div class="diagram-grid">${stepsHtml}</div>
  </div>`;
}

export function renderInlineMarkdown(
  text: string,
  linkMapper?: (href: string) => string,
): string {
  const codeSpans: string[] = [];
  let working = text.replace(/`([^`]+)`/g, (_m, code: string) => {
    const idx = codeSpans.length;
    codeSpans.push(`<code>${escapeHtml(code)}</code>`);
    return `\u0000CODE${idx}\u0000`;
  });

  working = escapeHtml(working);

  // Links: [label](href)
  working = working.replace(/\[([^\]]+)\]\(([^)]+)\)/g, (_m, label: string, rawHref: string) => {
    const unescapedHref = rawHref.replace(/&amp;/g, "&");
    const mapped = linkMapper ? linkMapper(unescapedHref) : unescapedHref;
    const isExternal = /^https?:\/\//i.test(mapped);
    const attrs = isExternal ? ' target="_blank" rel="noopener noreferrer"' : "";
    return `<a href="${escapeHtml(mapped)}"${attrs}>${label}</a>`;
  });

  // Bold & italic
  working = working.replace(/\*\*([^*]+)\*\*/g, "<strong>$1</strong>");
  working = working.replace(/(^|[^*])\*([^*]+)\*(?!\*)/g, "$1<em>$2</em>");

  // Restore inline code spans
  working = working.replace(/\u0000CODE(\d+)\u0000/g, (_m, idxStr: string) => {
    return codeSpans[Number(idxStr)] ?? "";
  });

  return working;
}

function splitTableCells(rowLine: string): string[] {
  const trimmed = rowLine.trim().replace(/^\|/, "").replace(/\|$/, "");
  const cells: string[] = [];
  let cur = "";
  let inCode = false;
  for (let i = 0; i < trimmed.length; i++) {
    const ch = trimmed[i]!;
    if (ch === "`") {
      inCode = !inCode;
      cur += ch;
    } else if (ch === "\\" && i + 1 < trimmed.length && trimmed[i + 1] === "|") {
      cur += "|";
      i++;
    } else if (ch === "|" && !inCode) {
      cells.push(cur.trim());
      cur = "";
    } else {
      cur += ch;
    }
  }
  cells.push(cur.trim());
  return cells;
}

export function compileMarkdownToHtml(
  markdown: string,
  options?: {
    linkMapper?: (href: string) => string;
  },
): RenderedMarkdown {
  const lines = markdown.replace(/\r\n/g, "\n").split("\n");
  const toc: TocEntry[] = [];
  const slugCounts = new Map<string, number>();
  const htmlBlocks: string[] = [];
  const plainParts: string[] = [];
  let pageTitle = "Yggdryl Documentation";

  let i = 0;
  while (i < lines.length) {
    const line = lines[i]!;

    // Blank line
    if (!line.trim()) {
      i++;
      continue;
    }

    // Raw HTML block passthrough (e.g. injected live interactive widgets / tables)
    if (line.trim().startsWith("<div ") || line.trim().startsWith("<section ")) {
      const rawBlock: string[] = [line];
      i++;
      while (i < lines.length && lines[i]!.trim() !== "<!-- /YGGDRYL_RAW_BLOCK -->") {
        if (!lines[i]!.trim() && rawBlock[rawBlock.length - 1]?.trim().endsWith("</div>")) {
          break;
        }
        rawBlock.push(lines[i]!);
        i++;
      }
      if (i < lines.length && lines[i]!.trim() === "<!-- /YGGDRYL_RAW_BLOCK -->") {
        i++;
      }
      htmlBlocks.push(rawBlock.join("\n"));
      continue;
    }

    // HTML comments
    if (line.trim().startsWith("<!--") && line.trim().endsWith("-->")) {
      i++;
      continue;
    }

    // Horizontal rule
    if (/^\s*---+\s*$/.test(line)) {
      htmlBlocks.push('<hr class="doc-divider" />');
      i++;
      continue;
    }

    // Fenced code block
    const fenceMatch = /^```([A-Za-z0-9_+-]*)\s*$/.exec(line.trim());
    if (fenceMatch) {
      const lang = fenceMatch[1] || "text";
      const codeLines: string[] = [];
      i++;
      while (i < lines.length && !/^```\s*$/.test(lines[i]!.trim())) {
        codeLines.push(lines[i]!);
        i++;
      }
      if (i < lines.length) i++;
      const rawCode = codeLines.join("\n");
      plainParts.push(rawCode);

      if (lang.toLowerCase() === "mermaid") {
        htmlBlocks.push(renderMermaidDiagramCard(rawCode));
      } else {
        const highlighted = highlightCodeTokens(rawCode, lang);
        htmlBlocks.push(
          `<div class="code-block" data-lang="${escapeHtml(lang)}">
            <div class="code-header">
              <span class="code-lang">${escapeHtml(lang)}</span>
              <button type="button" class="copy-btn" data-copy-code="1">Copy</button>
            </div>
            <pre><code>${highlighted}</code></pre>
          </div>`,
        );
      }
      continue;
    }

    // Heading
    const headingMatch = /^(#{1,4})\s+(.+)$/.exec(line);
    if (headingMatch) {
      const level = headingMatch[1]!.length;
      const rawHeading = headingMatch[2]!.trim();
      const plainHeading = rawHeading
        .replace(/`([^`]+)`/g, "$1")
        .replace(/\[([^\]]+)\]\([^)]+\)/g, "$1");
      if (level === 1 && pageTitle === "Yggdryl Documentation") {
        pageTitle = plainHeading;
      }

      const baseSlug = slugifyHeading(rawHeading);
      const seen = slugCounts.get(baseSlug) ?? 0;
      slugCounts.set(baseSlug, seen + 1);
      const id = seen === 0 ? baseSlug : `${baseSlug}-${seen}`;

      if (level >= 2 && level <= 3) {
        toc.push({ level, id, text: plainHeading });
      }
      plainParts.push(plainHeading);
      const rendered = renderInlineMarkdown(rawHeading, options?.linkMapper);
      htmlBlocks.push(
        `<h${level} id="${escapeHtml(id)}">${rendered}<a class="heading-anchor" href="#${escapeHtml(id)}" aria-label="Permalink">#</a></h${level}>`,
      );
      i++;
      continue;
    }

    // Blockquote or GitHub Alert (`> [!NOTE]`, `> [!TIP]`, etc.)
    if (line.trim().startsWith(">")) {
      const quoteLines: string[] = [];
      while (i < lines.length && lines[i]!.trim().startsWith(">")) {
        quoteLines.push(lines[i]!.trim().replace(/^>\s?/, ""));
        i++;
      }
      const alertMatch = /^\[!(NOTE|TIP|IMPORTANT|WARNING|CAUTION)\]\s*(.*)$/i.exec(
        quoteLines[0] ?? "",
      );
      if (alertMatch) {
        const kind = alertMatch[1]!.toLowerCase();
        const firstRest = alertMatch[2]?.trim();
        const bodyLines = firstRest ? [firstRest, ...quoteLines.slice(1)] : quoteLines.slice(1);
        const bodyText = bodyLines.join(" ");
        plainParts.push(bodyText);
        htmlBlocks.push(
          `<aside class="doc-alert doc-alert-${kind}">
            <div class="doc-alert-title">${kind.toUpperCase()}</div>
            <div class="doc-alert-body">${renderInlineMarkdown(bodyText, options?.linkMapper)}</div>
          </aside>`,
        );
      } else {
        const bodyText = quoteLines.join(" ");
        plainParts.push(bodyText);
        htmlBlocks.push(
          `<blockquote class="doc-quote">${renderInlineMarkdown(bodyText, options?.linkMapper)}</blockquote>`,
        );
      }
      continue;
    }

    // GFM Pipe Table
    if (
      line.includes("|") &&
      i + 1 < lines.length &&
      /^\s*\|?[\s:-]+\|[\s|:-]*$/.test(lines[i + 1]!)
    ) {
      const headers = splitTableCells(line);
      const alignCells = splitTableCells(lines[i + 1]!);
      const aligns = alignCells.map((c) => {
        if (c.startsWith(":") && c.endsWith(":")) return "center";
        if (c.endsWith(":")) return "right";
        return "left";
      });
      i += 2;
      const bodyRows: string[][] = [];
      while (i < lines.length && lines[i]!.trim().includes("|") && lines[i]!.trim() !== "") {
        bodyRows.push(splitTableCells(lines[i]!));
        i++;
      }

      const thHtml = headers
        .map((h, idx) => {
          plainParts.push(h);
          const align = aligns[idx] ?? "left";
          return `<th style="text-align:${align}">${renderInlineMarkdown(h, options?.linkMapper)}</th>`;
        })
        .join("");

      const trHtml = bodyRows
        .map((row) => {
          const tds = headers
            .map((_h, idx) => {
              const cell = row[idx] ?? "";
              plainParts.push(cell);
              const align = aligns[idx] ?? "left";
              return `<td style="text-align:${align}">${renderInlineMarkdown(cell, options?.linkMapper)}</td>`;
            })
            .join("");
          return `<tr>${tds}</tr>`;
        })
        .join("\n");

      htmlBlocks.push(
        `<div class="table-wrap"><table class="doc-table"><thead><tr>${thHtml}</tr></thead><tbody>${trHtml}</tbody></table></div>`,
      );
      continue;
    }

    // Unordered or ordered list
    const ulMatch = /^(\s*)([-*+])\s+(.+)$/.exec(line);
    const olMatch = /^(\s*)(\d+)\.\s+(.+)$/.exec(line);
    if (ulMatch || olMatch) {
      const isOrdered = Boolean(olMatch);
      const tag = isOrdered ? "ol" : "ul";
      const items: string[] = [];
      while (i < lines.length) {
        const cur = lines[i]!;
        const m = isOrdered
          ? /^(\s*)\d+\.\s+(.+)$/.exec(cur)
          : /^(\s*)[-*+]\s+(.+)$/.exec(cur);
        if (!m) break;
        const itemParts = [m[2]!.trim()];
        i++;
        // Consume indented continuation lines (e.g. nested text or inline code)
        while (
          i < lines.length &&
          lines[i]!.trim() !== "" &&
          /^\s{2,}/.test(lines[i]!) &&
          !/^\s*([-*+]|\d+\.)\s+/.test(lines[i]!) &&
          !lines[i]!.trim().startsWith("```")
        ) {
          itemParts.push(lines[i]!.trim());
          i++;
        }
        const combined = itemParts.join(" ");
        plainParts.push(combined);
        items.push(`<li>${renderInlineMarkdown(combined, options?.linkMapper)}</li>`);
      }
      htmlBlocks.push(`<${tag} class="doc-list">${items.join("\n")}</${tag}>`);
      continue;
    }

    // Paragraph
    const paraLines: string[] = [];
    while (
      i < lines.length &&
      lines[i]!.trim() !== "" &&
      !/^(#{1,4})\s+/.test(lines[i]!) &&
      !lines[i]!.trim().startsWith("```") &&
      !lines[i]!.trim().startsWith(">") &&
      !/^\s*---+\s*$/.test(lines[i]!) &&
      !/^\s*([-*+]|\d+\.)\s+/.test(lines[i]!) &&
      !(
        lines[i]!.includes("|") &&
        i + 1 < lines.length &&
        /^\s*\|?[\s:-]+\|[\s|:-]*$/.test(lines[i + 1]!)
      )
    ) {
      paraLines.push(lines[i]!.trim());
      i++;
    }
    const paraText = paraLines.join(" ");
    if (paraText) {
      plainParts.push(paraText);
      htmlBlocks.push(`<p>${renderInlineMarkdown(paraText, options?.linkMapper)}</p>`);
    } else {
      i++;
    }
  }

  return {
    title: pageTitle,
    html: htmlBlocks.join("\n"),
    plainText: plainParts
      .join(" ")
      .replace(/[`*_#[\]()]/g, " ")
      .replace(/\s+/g, " ")
      .trim(),
    toc,
  };
}
