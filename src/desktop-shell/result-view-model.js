/**
 * Result view model — pure helpers of « Résultat »: synthesis split (lead +
 * « Lire la suite »), key facts, « S'appuie sur » badges, the positions list
 * and the line detail (KPIs, tabs).
 *
 * Inputs are the normalized report model (report-view-model.js) and the raw
 * run state. No DOM, relative imports only — unit-tested in
 * test/result-view-model.test.js.
 */

import { isKnownSignal } from "./signal-view.js";
import { longDate } from "./orders-model.js";

const nf0 = new Intl.NumberFormat("fr-FR", { maximumFractionDigits: 0 });
const nf2 = new Intl.NumberFormat("fr-FR", { minimumFractionDigits: 2, maximumFractionDigits: 2 });
const nf4 = new Intl.NumberFormat("fr-FR", { minimumFractionDigits: 2, maximumFractionDigits: 4 });

const plainSpaces = (s) => s.replace(/[  ]/g, " ");

/** « 5 201 € » / « 20,85 € » (digits: 0 or 2). */
export function eur(value, digits = 2) {
  if (!Number.isFinite(value)) return "—";
  return `${plainSpaces((digits === 0 ? nf0 : nf2).format(value))} €`;
}

/** A share price in its quote currency; four decimals under one unit. */
export function sharePrice(value, currency) {
  const code = String(currency || "").trim();
  if (!Number.isFinite(value) || value === 0 || Math.abs(value) >= 1) return money(value, code);
  return `${plainSpaces(nf4.format(value))} ${!code || code === "EUR" ? "€" : code}`;
}

/**
 * An amount in its quote currency: « 273,95 DKK », « 1 234,50 GBp ».
 * EUR (or no stated currency) renders as `eur()`.
 */
export function money(value, currency, digits = 2) {
  const code = String(currency || "").trim();
  if (!code || code === "EUR") return eur(value, digits);
  if (!Number.isFinite(value)) return "—";
  return `${plainSpaces((digits === 0 ? nf0 : nf2).format(value))} ${code}`;
}

/** « +295,61 € » with an explicit sign. */
export function signedEur(value, digits = 2) {
  if (!Number.isFinite(value)) return "—";
  return `${value > 0 ? "+" : value < 0 ? "−" : ""}${eur(Math.abs(value), digits)}`;
}

/** « +26,8 % ». */
export function pct(value) {
  if (!Number.isFinite(value)) return "—";
  const s = plainSpaces(new Intl.NumberFormat("fr-FR", { maximumFractionDigits: 1 }).format(Math.abs(value)));
  return `${value > 0 ? "+" : value < 0 ? "−" : ""}${s} %`;
}

/** pos | neg | "" tone of a signed value. */
export function toneOf(value) {
  if (!Number.isFinite(value) || value === 0) return "";
  return value > 0 ? "pos" : "neg";
}

// ── Synthesis ────────────────────────────────────────────────────────────

function sentences(text) {
  return String(text || "").match(/[^.!?…]+(?:[.!?…]+["»”)]?|$)\s*/g)?.map((s) => s.trim()).filter(Boolean) || [];
}

/**
 * Split the plan synthesis into a lead, the paragraph shown under it, and the
 * remainder behind « Lire la suite ». Paragraphs are kept as written; a
 * single-block synthesis is cut on sentences.
 */
export function splitSynthesis(text) {
  const raw = String(text || "").trim();
  if (!raw) return { lead: "", shown: [], more: [] };
  let paragraphs = raw.split(/\n\s*\n/).map((p) => p.replace(/\s*\n\s*/g, " ").trim()).filter(Boolean);
  if (paragraphs.length === 1) {
    const s = sentences(paragraphs[0]);
    paragraphs = [];
    for (let i = 0; i < s.length; i += 2) paragraphs.push(s.slice(i, i + 2).join(" "));
  }
  const [lead, ...rest] = paragraphs;
  return { lead, shown: rest.slice(0, 1), more: rest.slice(1) };
}

// ── Key facts + « S'appuie sur » ─────────────────────────────────────────

/** Three key figures of the plan synthesis. */
export function buildPlanFacts(model) {
  const facts = [
    { label: "Valeur", data: true, value: eur(model?.value, 0), tone: "" },
    { label: "Plus-value", data: true, value: signedEur(model?.gain), tone: toneOf(model?.gain) },
  ];
  const prev = model?.previousRun;
  if (prev && Number.isFinite(prev.valueDelta)) {
    const since = longDate(prev.prevDate);
    facts.push({ label: since ? `Depuis le ${since}` : "Depuis la dernière analyse", data: false, value: signedEur(prev.valueDelta, 0), tone: toneOf(prev.valueDelta) });
  } else if (Number.isFinite(model?.cash) && model.cash > 0) {
    facts.push({ label: "Liquidités", data: true, value: eur(model.cash, 0), tone: "" });
  }
  return facts;
}

const MONTHS_SHORT = ["janvier", "février", "mars", "avril", "mai", "juin", "juillet", "août", "septembre", "octobre", "novembre", "décembre"];

/** Earliest signal-history date across the lines (ISO), "" when none. */
export function earliestHistoryDate(recommendations) {
  const dates = [];
  for (const rec of Array.isArray(recommendations) ? recommendations : []) {
    for (const h of rec?.lineMemory?.signal_history || []) {
      const d = String(h?.date || "").slice(0, 10);
      if (/^\d{4}-\d{2}-\d{2}$/.test(d)) dates.push(d);
    }
  }
  return dates.sort()[0] || "";
}

/**
 * « S'appuie sur » badges of the plan synthesis: what the synthesis could
 * rely on. `ok: false` badges render struck through.
 */
export function buildBasedOnBadges(model, latestRun) {
  const recs = Array.isArray(model?.recommendations) ? model.recommendations : [];
  const analysed = recs.filter((r) => isKnownSignal(r.signal)).length;
  const badges = [{ ok: analysed > 0, label: `${analysed} ligne${analysed > 1 ? "s" : ""} analysée${analysed > 1 ? "s" : ""}` }];
  const since = earliestHistoryDate(recs);
  if (since) {
    const month = MONTHS_SHORT[Number(since.slice(5, 7)) - 1];
    badges.push({ ok: true, label: `historique depuis ${month} ${since.slice(0, 4)}` });
  } else {
    badges.push({ ok: false, label: "historique", hint: "Première analyse de ces lignes" });
  }
  const cashKnown = latestRun?.portfolio?.liquidites_known === true || (Number.isFinite(model?.cash) && model.cash > 0);
  badges.push(cashKnown
    ? { ok: true, label: "liquidités" }
    : { ok: false, label: "liquidités", hint: "Aucun compte espèces rattaché : rattache-le dans les réglages" });
  const others = Array.isArray(latestRun?.cross_account_context?.other_accounts) ? latestRun.cross_account_context.other_accounts.length : 0;
  if (others > 0) badges.push({ ok: true, label: `contexte de ${others} autre${others > 1 ? "s" : ""} compte${others > 1 ? "s" : ""}` });
  return badges;
}

// ── Positions + line detail ──────────────────────────────────────────────

/** Held positions first (by value desc), watchlist lines after. */
export function orderPositions(recommendations) {
  const recs = Array.isArray(recommendations) ? recommendations.slice() : [];
  const value = (r) => Number(r?.details?.position?.valorisation) || 0;
  const isWatch = (r) => String(r?.type || "").toLowerCase() === "watchlist";
  return recs.sort((a, b) => Number(isWatch(a)) - Number(isWatch(b)) || value(b) - value(a));
}

/**
 * No-price sentinel: every market provider failed, so the row carries
 * `prix_actuel = 0` on a real holding — show « — », never « 0 € / −100 % ».
 * Watchlist lines legitimately hold 0 shares and are not concerned.
 */
export function isPriceUnavailable(position) {
  if (!position || typeof position !== "object") return false;
  const qty = Number(position.quantite);
  if (!Number.isFinite(qty) || qty <= 0) return false;
  const price = Number(position.prix_actuel);
  return !Number.isFinite(price) || price === 0;
}

/**
 * Marker of a held line left without an EUR price because its only quote is
 * in another currency (CSV foreign holding, no FX conversion) — mirror of
 * Rust `native_collection_helpers::UNCONVERTED_QUOTE_FIELD`. Such a line is
 * out of the totals and weights; it shows this label, never « 0 € ».
 */
export const UNCONVERTED_QUOTE_FIELD = "cours_devise_non_convertie";
export const UNCONVERTED_QUOTE_LABEL = "Cours en devise étrangère, non converti";

/** The label of an unconverted foreign line ("" otherwise). */
export function unconvertedQuoteLabel(position) {
  const currency = position && typeof position === "object" ? String(position[UNCONVERTED_QUOTE_FIELD] || "").trim() : "";
  return currency ? UNCONVERTED_QUOTE_LABEL : "";
}

/**
 * Gap between the Finary price valuing the line and its market spot (both in
 * EUR), recorded at collection — mirror of Rust
 * `finary_valuation::SPOT_DIVERGENCE_FIELD`.
 */
export const SPOT_DIVERGENCE_FIELD = "ecart_cours_marche";
export const SPOT_DIVERGENCE_LABEL = "Écart de cours à vérifier";

/** One sentence with both EUR prices ("" when the line does not diverge). */
export function spotDivergenceText(position) {
  const gap = position?.[SPOT_DIVERGENCE_FIELD];
  if (!Number.isFinite(gap?.prix_finary_eur) || !Number.isFinite(gap?.prix_marche_eur)) return "";
  return `Finary compte l'action à ${sharePrice(gap.prix_finary_eur)}, mais le marché la cote ${sharePrice(gap.prix_marche_eur)} une fois convertie en euros. La valeur et la plus-value de cette ligne viennent de Finary : vérifie-les avant de décider.`;
}

/** « analyse du 5 déc. » on a card kept from an earlier run, else "". */
export function keptAnalysisMark(rec) {
  if (!rec?.check || !rec.fullAnalysisDate) return "";
  const day = new Date(`${rec.fullAnalysisDate.slice(0, 10)}T12:00:00`);
  return `analyse du ${day.toLocaleDateString("fr-FR", { day: "numeric", month: "short" })}`;
}

/** Row figures of a position (value, unrealised %). */
export function positionFigures(rec) {
  const pos = rec?.details?.position || {};
  const unconverted = unconvertedQuoteLabel(pos);
  if (unconverted) return { value: "—", pv: unconverted, tone: "" };
  if (isPriceUnavailable(pos)) return { value: "—", pv: "cours indisponible", tone: "" };
  const value = Number.isFinite(pos.valorisation) ? pos.valorisation : null;
  const pv = Number.isFinite(pos.plus_moins_value_pct) ? pos.plus_moins_value_pct : null;
  return { value: value === null ? "—" : eur(value, 0), pv: pct(pv), tone: toneOf(pv) };
}

/** Same figures for a raw snapshot row (account never analysed). */
export function snapshotRowFigures(row) {
  return positionFigures({ details: { position: { ...row, valorisation: row?.valeur_actuelle ?? row?.valorisation } } });
}

/** Four KPIs of the line detail header. */
export function buildLineKpis(rec) {
  const pos = rec?.details?.position || {};
  const market = rec?.details?.market || {};
  // The quote may be in the listing's currency (DKK, GBp…) while every
  // position value is EUR: show the quote with its currency, and value the
  // line from an EUR price only.
  const hasQuote = Number.isFinite(market.prix_actuel);
  const quoteCurrency = String(market.currency || "").trim() || "EUR";
  const price = hasQuote ? market.prix_actuel : pos.prix_actuel;
  const priceCurrency = hasQuote ? quoteCurrency : "EUR";
  const eurPrice = hasQuote && quoteCurrency === "EUR" ? market.prix_actuel : pos.prix_actuel;
  const qty = Number.isFinite(pos.quantite) ? pos.quantite : null;
  // An unconverted foreign line has no EUR value nor gain (labelled by the
  // detail header, see `unconvertedQuoteLabel`).
  const unconverted = Boolean(unconvertedQuoteLabel(pos));
  const value = unconverted ? null
    : Number.isFinite(pos.valorisation) ? pos.valorisation : (qty !== null && Number.isFinite(eurPrice) ? qty * eurPrice : null);
  const pv = !unconverted && Number.isFinite(pos.plus_moins_value_pct) ? pos.plus_moins_value_pct : null;
  return [
    { label: "Titres", data: false, value: qty === null ? "—" : plainSpaces(new Intl.NumberFormat("fr-FR").format(qty)) },
    { label: "Cours", data: true, value: sharePrice(price, priceCurrency) },
    { label: "Valeur", data: false, value: eur(value, 0) },
    { label: "Plus-value", data: false, value: pct(pv), tone: toneOf(pv) },
  ];
}

const FACT_SOURCE = {
  price: "Cours",
  fundamentals: "Fondamentaux",
  technical: "Technique",
  news: "News",
  memory: "Mémoire",
};

function shortStamp(iso) {
  const d = new Date(iso);
  if (!iso || !Number.isFinite(d.getTime())) return "";
  const p = (n) => String(n).padStart(2, "0");
  return `${p(d.getDate())}/${p(d.getMonth() + 1)} ${p(d.getHours())}:${p(d.getMinutes())}`;
}

function sourceLine(kind, block, extra = "") {
  const parts = [`◧ ${FACT_SOURCE[kind]}`];
  if (block?.source) parts.push(block.source);
  if (extra) parts.push(extra);
  const stamp = shortStamp(block?.asOf);
  if (stamp) parts.push(stamp);
  return parts.join(" · ");
}

/**
 * « Données » tab: each fact Alfred collected for the line with its source
 * and date; missing facts are listed dimmed (`missing: true`).
 */
export function buildLineFacts(rec, provenance) {
  const market = rec?.details?.market || {};
  const technical = rec?.details?.technicalSnapshot || null;
  const blocks = provenance?.blocks || {};
  const num = (v) => Number.isFinite(v);
  const fmt = (v, digits = 2) => plainSpaces(new Intl.NumberFormat("fr-FR", { maximumFractionDigits: digits }).format(v));
  const facts = [
    { label: "Cours", value: num(market.prix_actuel) ? sharePrice(market.prix_actuel, market.currency) : "absent", source: sourceLine("price", blocks.price), missing: !num(market.prix_actuel) },
    { label: "PER", value: num(market.pe_ratio) ? fmt(market.pe_ratio) : "absent", source: sourceLine("fundamentals", blocks.fundamentals), missing: !num(market.pe_ratio) },
    { label: "Croissance des ventes", value: num(market.revenue_growth) ? pct(market.revenue_growth) : "absente", source: sourceLine("fundamentals", blocks.fundamentals), missing: !num(market.revenue_growth) },
    { label: "Marge nette", value: num(market.profit_margin) ? pct(market.profit_margin) : "absente", source: sourceLine("fundamentals", blocks.fundamentals), missing: !num(market.profit_margin) },
    { label: "Dette / capitaux propres", value: num(market.debt_to_equity) ? fmt(market.debt_to_equity) : "absente", source: sourceLine("fundamentals", blocks.fundamentals), missing: !num(market.debt_to_equity) },
  ];
  const samples = num(technical?.samples) ? technical.samples : blocks.technical?.samples;
  facts.push({ label: "Historique de cours", value: num(samples) && samples > 0 ? `${samples} séances` : "absent", source: sourceLine("technical", blocks.technical), missing: !(num(samples) && samples > 0) });
  const ind = technical?.indicators || {};
  if (num(ind.rsi_14)) facts.push({ label: "RSI (14 j)", value: fmt(ind.rsi_14, 1), source: sourceLine("technical", blocks.technical), missing: false });
  if (num(ind.current_vs_sma_200_pct)) facts.push({ label: "Écart à la moyenne 200 j", value: pct(ind.current_vs_sma_200_pct), source: sourceLine("technical", blocks.technical), missing: false });
  const news = Array.isArray(rec?.details?.news) ? rec.details.news.length : 0;
  facts.push({ label: "Articles de presse", value: news > 0 ? `${news} article${news > 1 ? "s" : ""}` : "aucun", source: sourceLine("news", blocks.news), missing: news === 0 });
  const history = Array.isArray(rec?.lineMemory?.signal_history) ? rec.lineMemory.signal_history.length : 0;
  facts.push({ label: "Mémoire de ligne", value: history > 0 ? `${history} analyse${history > 1 ? "s" : ""}` : "aucune", source: "◧ Tes analyses précédentes, en local", missing: history === 0 });
  return facts;
}

/** Previous signals of the line, oldest first: [{date, signal, conviction}]. */
export function previousSignals(rec) {
  return (Array.isArray(rec?.lineMemory?.signal_history) ? rec.lineMemory.signal_history : [])
    .map((h) => ({
      date: String(h?.date || "").slice(0, 10),
      signal: String(h?.signal || h?.recommendation || ""),
      conviction: String(h?.conviction || ""),
    }))
    .filter((h) => h.signal)
    .sort((a, b) => a.date.localeCompare(b.date));
}

/** Concrete action sentence of a line (« Vendre 4 titres… »), "" for none. */
export function lineActionText(rec) {
  const action = String(rec?.action || "").trim();
  return action && action !== "N/A" ? action : "";
}
