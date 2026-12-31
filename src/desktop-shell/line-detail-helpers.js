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
    const price = Number.isFinite(s.price_at_signal) ? s.price_at_signal.toLocaleString("fr-FR", { maximumFractionDigits: Math.abs(s.price_at_signal) < 1 ? 4 : 2 }) : "?";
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
