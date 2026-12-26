/**
 * Line detail — pure rendering helpers (venue hint, sector chip, target-weight
 * chip) and the chat context of a position. Moved from the former line modal
 * (app-line-modal.js) when the side panel replaced it in v0.5.0.
 *
 * No DOM, relative imports only — unit-tested in test/venue-hint.test.js,
 * test/line-modal-weight-chip.test.js and test/build-position-context.test.js.
 */
import { sectorLabel } from "./sector-allocation.js";
import { longDate } from "./orders-model.js";
import { signalLabel } from "./signal-view.js";

function escapeHtml(text) {
  return String(text ?? "")
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;");
}

/**
 * Mapping from Yahoo exchange suffix to human-readable venue label.
 * Module-level constant so it can be reused by both the renderer and the
 * test fixtures without duplication. Add new suffixes as we encounter them
 * in production — unknown suffixes degrade gracefully to "as-is" rendering.
 */
const YAHOO_VENUE_BY_SUFFIX = {
  ".PA": "Paris",
  ".AS": "Amsterdam",
  ".DE": "Frankfurt",
  ".L":  "London",
  ".MI": "Milan",
  ".MC": "Madrid",
  ".BR": "Brussels",
  ".LS": "Lisbon",
  ".SW": "Swiss",
  ".HE": "Helsinki",
  ".ST": "Stockholm",
  ".CO": "Copenhagen",
  ".OL": "Oslo",
  ".VI": "Vienna",
  ".T":  "Tokyo",
  ".HK": "Hong Kong",
  ".SA": "São Paulo",
  ".AX": "Sydney",
  ".NS": "Mumbai",
  ".SS": "Shanghai",
  ".SZ": "Shenzhen"
};

/**
 * Resolve the human-readable venue name for a Yahoo-suffixed symbol.
 *
 * - "STMPA.PA"  → "Paris"
 * - "7203.T"    → "Tokyo"
 * - "AAPL"      → ""   (no suffix, bare US ticker)
 * - "FOO.XX"    → ""   (unknown suffix — caller falls back to "symbol as-is")
 *
 * Pure function, exported for unit tests.
 *
 * @param {string|null|undefined} symbol
 * @returns {string} venue name or empty string when unknown/absent
 */
export function venueLabelFromSymbol(symbol) {
  const s = String(symbol || "").trim();
  if (!s) return "";
  const dot = s.lastIndexOf(".");
  if (dot < 0 || dot === s.length - 1) return "";
  const suffix = s.slice(dot); // includes the dot, e.g. ".PA"
  return YAHOO_VENUE_BY_SUFFIX[suffix] || "";
}

/**
 * Render the "symbol · venue" hint shown next to the line title when the
 * resolved canonical Yahoo symbol differs from the bare ticker. Returns "":
 *   - when `resolvedSymbol` is null/empty/whitespace
 *   - when `resolvedSymbol` equals the bare `ticker` (no useful extra info)
 *
 * Backward compat: when this returns "", `renderCollectionDetail` skips the
 * hint entirely and the modal layout is byte-identical to the pre-v0.3
 * rendering — preserves the snapshot UI contract.
 *
 * Pure function, exported for unit tests.
 *
 * @param {string|null|undefined} resolvedSymbol canonical symbol from /api/resolve
 * @param {string|null|undefined} ticker raw broker ticker
 * @returns {string} HTML snippet or empty string
 */
export function renderVenueHint(resolvedSymbol, ticker) {
  const resolved = String(resolvedSymbol || "").trim();
  const bare = String(ticker || "").trim();
  if (!resolved) return "";
  if (resolved.toUpperCase() === bare.toUpperCase()) return "";
  const venue = venueLabelFromSymbol(resolved);
  // When the suffix is unknown, still show "resolved" but no venue tail —
  // the canonical symbol itself is the useful signal (it differs from the
  // broker ticker), so silence here would hide that information.
  const tail = venue ? ` · ${escapeHtml(venue)}` : "";
  return `<span class="collection-venue-hint" title="Canonical Yahoo symbol resolved from ISIN">${escapeHtml(resolved)}${tail}</span>`;
}

/**
 * Render the GICS sector chip for the line-modal. Returns "" when no slug is
 * available — degraded state shows nothing (per home-widget convention :
 * sections cached silently rather than placeholder copy). P1-57.
 */
export function renderSectorChip(sectorSlug) {
  const slug = String(sectorSlug || "").trim();
  if (!slug) return "";
  const label = sectorLabel(slug);
  return `<span class="chip chip-sector" title="GICS sector classification">${escapeHtml(label)}</span>`;
}

/**
 * P1-61 — render the target-weight delta chip for the line-modal.
 *
 * Inputs:
 *   - `targetWeightPct` — LLM-supplied allocation target (0-100) or null
 *                        (CONSERVER / SURVEILLANCE recos pass null).
 *   - `currentWeightPct` — Rust-computed actual portfolio weight, expected on
 *                          any reco that flowed through `enrich_recommendations_with_weight`.
 *   - `weightDeltaPct` — Rust-computed `target - current`. Absent when target is null.
 *
 * Returns "" when:
 *   - `targetWeightPct` is null (LLM passed on allocation intent), OR
 *   - both `targetWeightPct` AND `currentWeightPct` are missing (legacy run).
 *
 * Otherwise renders `+3.2 pp` (positive green), `-1.5 pp` (negative red), or
 * `0.0 pp` (neutral grey) with a tooltip carrying `cible 8 % · actuel 4.8 %`.
 *
 * Voice : FR-tutoiement, `pp` suffix (percent-point, the dimension of the delta).
 */
export function renderWeightDeltaChip(targetWeightPct, currentWeightPct, weightDeltaPct) {
  const targetNum = Number.isFinite(targetWeightPct) ? targetWeightPct : null;
  const currentNum = Number.isFinite(currentWeightPct) ? currentWeightPct : null;
  if (targetNum === null) return "";
  // Prefer the Rust-supplied delta (which has the same rounding as the
  // current/target it was computed from). Fall back to a JS computation
  // only when the field was dropped en route — keeps the chip visible
  // when a legacy payload omits `weight_delta_pct` but carries the others.
  let delta = Number.isFinite(weightDeltaPct)
    ? weightDeltaPct
    : (currentNum !== null ? Math.round((targetNum - currentNum) * 10) / 10 : null);
  if (delta === null) return "";
  // Coerce -0 to 0 so the formatted string never reads "-0.0 pp".
  if (Object.is(delta, -0)) delta = 0;
  let tone;
  if (delta > 0) tone = "positive";
  else if (delta < 0) tone = "negative";
  else tone = "neutral";
  const sign = delta > 0 ? "+" : "";
  const label = `${sign}${delta.toFixed(1)} pp`;
  const tooltipParts = [`cible ${targetNum.toFixed(1)} %`];
  if (currentNum !== null) tooltipParts.push(`actuel ${currentNum.toFixed(1)} %`);
  const tooltip = tooltipParts.join(" · ");
  return `<span class="chip chip-weight chip-weight-${tone}" title="${escapeHtml(tooltip)}">${escapeHtml(label)}</span>`;
}

// ── Signal accuracy scorecard (Historique tab) ───────────────────

const ACCURACY_LABELS = { correct: "juste", incorrect: "à revoir", pending: "en attente", neutral: "neutre" };

/**
 * Signal accuracy of a line, from `get_signal_scorecard_local`. « Dérive du
 * cours » = (cours actuel − cours au signal) / cours au signal — not a return.
 * Returns "" when there is nothing scored yet.
 */
export function renderSignalScorecardHtml(data) {
  if (!data || !Array.isArray(data.signals) || data.signals.length === 0) return "";
  const pct = Number.isFinite(data.overall_accuracy_pct) ? Math.max(0, Math.min(100, data.overall_accuracy_pct)) : 0;
  const scored = Number.isFinite(data.scored_count) ? data.scored_count : 0;
  const correct = Number.isFinite(data.correct_count) ? data.correct_count : 0;
  const trend = { improving: "en progrès", declining: "en recul" }[data.trend] || "stable";
  const rows = data.signals.slice(0, 8).map((s) => {
    const accuracy = ACCURACY_LABELS[s.accuracy] ? s.accuracy : "neutral";
    let verdict = s.kind === "watch" && accuracy === "neutral" ? "surveillance" : ACCURACY_LABELS[accuracy];
    let tip = "";
    if (accuracy === "pending") {
      const days = Number.isFinite(s.pending_days_remaining) ? s.pending_days_remaining : null;
      tip = days ? `Évaluation possible dans ${days} jour${days > 1 ? "s" : ""}` : "En attente : laisse le marché jouer";
    }
    if (s.flag === "watch_missed_drop") {
      verdict = "baisse manquée";
      tip = "Surveillance non suivie d'action sur une baisse marquée";
    }
    if (s.flag === "currency_mismatch") {
      verdict = "non comparable";
      tip = "Cours au signal et cours actuel dans des devises différentes";
    }
    const price = Number.isFinite(s.price_at_signal) ? s.price_at_signal.toLocaleString("fr-FR", { maximumFractionDigits: 2 }) : "?";
    const drift = Number.isFinite(s.return_pct) ? `${s.return_pct >= 0 ? "+" : "−"}${Math.abs(s.return_pct).toLocaleString("fr-FR", { maximumFractionDigits: 1 })} %` : "—";
    const stale = s.stale === true ? ' <span title="Cours antérieur réutilisé : la mise à jour du cours a échoué">(ancien)</span>' : "";
    return `<tr${tip ? ` title="${escapeHtml(tip)}"` : ""}><td>${escapeHtml(longDate(s.date) || s.date || "")}</td><td>${escapeHtml(signalLabel(s.signal))}</td><td>${price}${stale}</td><td>${drift}</td><td>${escapeHtml(verdict)}</td></tr>`;
  });
  return `<div class="scorecard">
    <p>${pct} % de signaux justes (${correct}/${scored} évalués) · ${trend}</p>
    <div class="bar"><div style="width:${pct}%"></div></div>
    <table><thead><tr><th>Date</th><th>Signal</th><th>Cours</th><th title="(cours actuel − cours au signal) / cours au signal — pas un rendement">Dérive</th><th>Verdict</th></tr></thead><tbody>${rows.join("")}</tbody></table>
  </div>`;
}

// ── Position chat context ────────────────────────────────────────

export function buildPositionContext(rec) {
  const ticker = rec?.ticker || "N/A";
  const name = rec?.name || "";
  const signal = rec?.signal || "N/A";
  const conviction = rec?.conviction || "N/A";
  const summary = rec?.summary || "";
  const details = rec?.details || {};
  const memory = rec?.lineMemory || {};
  const analysis = details.analysis || {};
  const position = details.position || {};
  const market = details.market || {};
  const news = details.news || [];

  const sections = [];
  sections.push(`Position: ${ticker}${name ? ` (${name})` : ""}`);
  sections.push(`Signal: ${signal} | Conviction: ${conviction}`);
  if (summary) sections.push(`Recommendation: ${summary}`);

  // Position metrics
  const posMetrics = [];
  if (position.quantite != null) posMetrics.push(`Qty: ${position.quantite}`);
  if (position.poids_pct != null) posMetrics.push(`Weight: ${position.poids_pct}%`);
  if (position.prix_actuel != null) posMetrics.push(`Price: ${position.prix_actuel}`);
  if (position.plus_moins_value_pct != null) posMetrics.push(`P/L: ${position.plus_moins_value_pct}%`);
  if (posMetrics.length > 0) sections.push(`Position: ${posMetrics.join(", ")}`);

  // Market data
  const mktMetrics = [];
  if (market.prix_actuel != null) mktMetrics.push(`Price: ${market.prix_actuel}`);
  if (market.pe_ratio != null) mktMetrics.push(`P/E: ${market.pe_ratio}`);
  if (market.revenue_growth != null) mktMetrics.push(`Rev Growth: ${market.revenue_growth}%`);
  if (market.profit_margin != null) mktMetrics.push(`Margin: ${market.profit_margin}%`);
  if (market.debt_to_equity != null) mktMetrics.push(`D/E: ${market.debt_to_equity}`);
  if (mktMetrics.length > 0) sections.push(`Market: ${mktMetrics.join(", ")}`);

  // Analysis
  if (analysis.analyse_technique) sections.push(`Technical: ${analysis.analyse_technique}`);
  if (analysis.analyse_fondamentale) sections.push(`Fundamental: ${analysis.analyse_fondamentale}`);
  if (analysis.analyse_sentiment) sections.push(`Sentiment: ${analysis.analyse_sentiment}`);
  if (analysis.deep_news_summary) sections.push(`News analysis: ${analysis.deep_news_summary}`);

  // Key reasons, risks, catalysts
  const reasons = analysis.raisons_principales || [];
  if (reasons.length > 0) sections.push(`Key reasons: ${reasons.slice(0, 5).join("; ")}`);
  const risks = analysis.risques || [];
  if (risks.length > 0) sections.push(`Risks: ${risks.slice(0, 5).join("; ")}`);
  const catalysts = analysis.catalyseurs || [];
  if (catalysts.length > 0) sections.push(`Catalysts: ${catalysts.slice(0, 5).join("; ")}`);

  // News headlines (concise)
  if (news.length > 0) {
    const headlines = news.slice(0, 5).map((a) => a.title || "Untitled").join("; ");
    sections.push(`Recent news: ${headlines}`);
  }

  // Line memory — V2 fields
  if (memory.memory_narrative) sections.push(`Memory narrative: ${memory.memory_narrative}`);
  const sigHistory = memory.signal_history || [];
  if (sigHistory.length > 0) {
    const recent = sigHistory.slice(-3).map((entry) => {
      const date = entry.date || "?";
      const sig = entry.signal || entry.recommendation || "?";
      const conv = entry.conviction || "?";
      const price = entry.price_at_signal != null ? ` @ ${entry.price_at_signal}` : "";
      return `[${date}] ${sig} (${conv})${price}`;
    });
    sections.push(`Signal history: ${recent.join(", ")}`);
  }
  const priceTracking = memory.price_tracking;
  if (priceTracking?.return_since_signal_pct != null) {
    sections.push(`Return since signal: ${priceTracking.return_since_signal_pct}%`);
  }
  const newsThemes = memory.news_themes || [];
  if (newsThemes.length > 0) sections.push(`Active themes: ${newsThemes.slice(0, 5).join(", ")}`);
  if (memory.trend) sections.push(`Trend: ${memory.trend}`);

  return `The user is inspecting their ${ticker}${name ? ` (${name})` : ""} position. Here is the full analysis context:\n\n${sections.join("\n")}\n\nYou are a portfolio analysis assistant. Answer questions about this position based on the context above. This is a read-only discussion — you cannot change recommendations or portfolio state. Be concise and specific. Only answer questions related to the portfolio, positions, and financial analysis. Politely decline any off-topic requests.

Important: this is a chat flow. If useful context is still missing (latest report snapshot, line-memory history, deep-news memory, or related portfolio context), fetch it with available MCP/CLI tools before answering instead of asking the user to paste it. Mention briefly when you used a tool.`;
}
