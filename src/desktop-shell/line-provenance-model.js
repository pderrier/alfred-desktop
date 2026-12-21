/**
 * Per-line provenance — view model of the `line_provenance` object the Rust
 * backend stores on every recommendation (`src-tauri/src/line_provenance.rs`).
 *
 * The backend records which data blocks the model actually received for the
 * line (state ok / partial / absent) and the web searches it ran. This module
 * only maps that record onto the UI's provenance language — it never
 * recomputes or guesses a state. A recommendation persisted before v0.5.0 has
 * no record: every pictogram then reads « non enregistré ».
 *
 * Pure module (no DOM, relative imports only) — unit-tested in
 * test/line-provenance-model.test.js, which also pins the Rust ↔ JS contract
 * fixture test/fixtures/line-provenance-contract.json.
 */

/** Block keys of `line_provenance.blocks` (mirror of Rust `BLOCK_KEYS`). */
export const PROVENANCE_BLOCK_KEYS = Object.freeze([
  "price", "fundamentals", "technical", "news", "memory", "insights", "sector",
]);

/** Pictogram states. `unknown` = no provenance recorded for this line. */
export const COVERAGE_STATES = Object.freeze(["ok", "part", "ko", "unknown"]);

const STATE_FROM_RECORD = { ok: "ok", partial: "part", absent: "ko" };

export const COVERAGE_STATE_LABELS = Object.freeze({
  ok: "OK",
  part: "partiel",
  ko: "absent",
  unknown: "non enregistré",
});

/**
 * The five per-line coverage pictograms, in display order. `block` is the
 * provenance block they read; `icon` is the inline SVG body (16×16 viewBox).
 */
export const COVERAGE_KINDS = Object.freeze([
  {
    kind: "cours",
    block: "price",
    label: "Cours",
    icon: '<path d="M2 12l4-4 3 2 5-6"/><path d="M10 4h4v4"/>',
  },
  {
    kind: "fond",
    block: "fundamentals",
    label: "Fondamentaux",
    icon: '<path d="M2 14h12"/><path d="M4 14V8M8 14V4M12 14V10"/>',
  },
  {
    kind: "tech",
    block: "technical",
    label: "Technique",
    icon: '<path d="M5 2v12M11 4v10"/><rect x="3.5" y="5" width="3" height="5" rx=".5"/><rect x="9.5" y="7" width="3" height="4" rx=".5"/>',
  },
  {
    kind: "news",
    block: "news",
    label: "News",
    icon: '<rect x="2" y="3" width="12" height="10" rx="1.5"/><path d="M5 6h6M5 9h6M5 11.5h3"/>',
  },
  {
    kind: "mem",
    block: "memory",
    label: "Mémoire de ligne",
    icon: '<path d="M2.5 8a5.5 5.5 0 1 0 1.6-3.9"/><path d="M2 2.5v2.5h2.5"/><path d="M8 5v3l2 1.5"/>',
  },
]);

/** Labels of the two extra blocks shown in the line detail only. */
export const EXTRA_BLOCK_LABELS = Object.freeze({
  insights: "Analyses partagées",
  sector: "Secteur et positionnement",
});

function text(value) {
  return typeof value === "string" ? value.trim() : "";
}

function nonNegativeInt(value) {
  return Number.isInteger(value) && value >= 0 ? value : 0;
}

function normalizeBlock(raw) {
  const block = raw && typeof raw === "object" ? raw : {};
  return {
    state: STATE_FROM_RECORD[text(block.state)] || "ko",
    source: text(block.source) || null,
    asOf: text(block.as_of) || null,
    count: Number.isInteger(block.count) ? block.count : null,
    samples: Number.isInteger(block.samples) ? block.samples : null,
  };
}

/**
 * Normalize the raw `line_provenance` record of a recommendation.
 * @returns {{recorded: boolean, contextLoaded: boolean, receivedAt: string|null,
 *   blocks: Record<string, {state: string, source: string|null, asOf: string|null,
 *   count: number|null, samples: number|null}>,
 *   webSearches: {count: number, queries: string[], sources: {url: string, title: string|null}[]}}}
 */
export function normalizeLineProvenance(raw) {
  const recorded = Boolean(raw && typeof raw === "object" && raw.blocks && typeof raw.blocks === "object");
  const blocks = {};
  for (const key of PROVENANCE_BLOCK_KEYS) {
    blocks[key] = recorded
      ? normalizeBlock(raw.blocks[key])
      : { state: "unknown", source: null, asOf: null, count: null, samples: null };
  }
  const web = recorded && raw.web_searches && typeof raw.web_searches === "object" ? raw.web_searches : {};
  const queries = Array.isArray(web.queries) ? web.queries.map(text).filter(Boolean) : [];
  const sources = Array.isArray(web.sources)
    ? web.sources
        .map((s) => ({ url: text(s?.url), title: text(s?.title) || null }))
        .filter((s) => /^https?:\/\//i.test(s.url))
    : [];
  return {
    recorded,
    contextLoaded: recorded && raw.context_loaded === true,
    receivedAt: recorded ? text(raw.received_at) || null : null,
    blocks,
    webSearches: { count: nonNegativeInt(web.count), queries, sources },
  };
}

/**
 * The five coverage pictograms of a line: one per data type, coloured by the
 * state the backend recorded. Tooltip « <type> : OK|partiel|absent ».
 */
export function coveragePictograms(provenance) {
  const p = provenance && provenance.blocks ? provenance : normalizeLineProvenance(null);
  return COVERAGE_KINDS.map(({ kind, block, label }) => {
    const state = p.blocks[block]?.state || "unknown";
    return { kind, label, state, tooltip: `${label} : ${COVERAGE_STATE_LABELS[state]}` };
  });
}

/** Short phrase for the web-search line of the detail panel, or "". */
export function describeWebSearches(provenance) {
  const web = provenance?.webSearches;
  if (!provenance?.recorded || !web) return "";
  const sources = web.sources.length;
  if (sources > 0) {
    return `${sources} source${sources > 1 ? "s" : ""} trouvée${sources > 1 ? "s" : ""} par l'IA sur le web, en plus des news fournies par Alfred`;
  }
  if (web.count > 0) {
    return `${web.count} recherche${web.count > 1 ? "s" : ""} web lancée${web.count > 1 ? "s" : ""} par l'IA, en plus des news fournies par Alfred`;
  }
  return "Aucune recherche web de l'IA pour cette ligne : elle s'appuie sur les données Alfred.";
}

function escapeAttr(value) {
  return String(value ?? "")
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;");
}

/** HTML of one coverage pictogram (`size`: "md" | "sm"). */
export function coverageIconHtml(pictogram, size = "md") {
  const def = COVERAGE_KINDS.find((k) => k.kind === pictogram.kind);
  if (!def) return "";
  const tip = escapeAttr(pictogram.tooltip);
  return `<span class="ico ${pictogram.state}${size === "sm" ? " sm" : ""}" title="${tip}" role="img" aria-label="${tip}"><svg viewBox="0 0 16 16" aria-hidden="true">${def.icon}</svg></span>`;
}

/** HTML of the five pictograms of a line. */
export function coverageDotsHtml(provenance, size = "md") {
  return `<span class="dots">${coveragePictograms(provenance).map((p) => coverageIconHtml(p, size)).join("")}</span>`;
}
