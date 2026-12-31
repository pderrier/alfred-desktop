/**
 * Proposed orders — pure view model of « Actions proposées »: order rows from
 * the run's actions, selection, the e-mail draft (subject, body, mailto URL)
 * and the CSV export.
 *
 * Alfred never sends mail and never places orders: the draft is copied or
 * handed to the user's mail app, the CSV is written to the exports folder.
 *
 * No DOM, relative imports only — unit-tested in test/orders-model.test.js.
 */

import { signalLabel, signalTone } from "./signal-view.js";

/** Longest mailto URL handed to the mail app; above it the draft is copied. */
export const MAILTO_MAX_LENGTH = 1800;

const nf2 = new Intl.NumberFormat("fr-FR", { minimumFractionDigits: 2, maximumFractionDigits: 2 });

/** « 1 234,50 € » (narrow no-break spaces normalised to plain spaces for mail/CSV). */
export function formatEuro(value) {
  if (!Number.isFinite(value)) return "—";
  return `${nf2.format(value).replace(/[  ]/g, " ")} €`;
}

const nf4 = new Intl.NumberFormat("fr-FR", { minimumFractionDigits: 2, maximumFractionDigits: 4 });

/** A share price: « 30,50 € », « 0,2417 € » (a cent is a lot on a small share). */
export function formatPrice(value) {
  if (!Number.isFinite(value)) return "—";
  return `${nf4.format(value).replace(/[\u00a0\u202f]/g, " ")} €`;
}

/** A limit order whose price Alfred could not state: never a market order. */
const UNPRICED_LIMIT = "prix limite à préciser";

function isUnpricedLimit(row) {
  return row.orderType === "LIMIT" && !row.limit;
}

function finitePositive(value) {
  return typeof value === "number" && Number.isFinite(value) && value > 0 ? value : null;
}

const CONDITION_START = /^(apr[eè]s|si|sous r[eé]serve|uniquement si|seulement si|[àa] condition|en cas de|d[eè]s que|lorsque|quand)\b/i;

/**
 * Leading condition of an order rationale (« Après stabilisation vers 195 €…,
 * acheter 1 titre »), or "" for an unconditional order. Presentational: the
 * synthesis schema has no structured condition field.
 */
export function detectCondition(rationale) {
  const text = String(rationale || "").trim();
  if (!CONDITION_START.test(text)) return "";
  const comma = text.indexOf(",");
  const clause = comma > 0 ? text.slice(0, comma) : text.split(/[.;]/)[0];
  return clause.trim();
}

/**
 * Order rows of « Actions proposées », ordered by priority.
 * @param {object[]} actionsNow normalized actions (report-view-model `actionsNow`)
 * @param {object[]} recommendations normalized recommendations (for reanalyse dates)
 */
export function buildOrderRows(actionsNow, recommendations = []) {
  const recByTicker = new Map(
    (Array.isArray(recommendations) ? recommendations : []).map((r) => [String(r.ticker || "").toUpperCase(), r]),
  );
  return (Array.isArray(actionsNow) ? actionsNow : [])
    .map((a, index) => {
      const ticker = String(a.ticker || "").toUpperCase();
      const tone = signalTone(a.action);
      const side = tone === "buy" ? "Achat" : "Vente";
      const quantity = finitePositive(a.quantity);
      const limit = finitePositive(a.priceLimit);
      const amount = finitePositive(a.estimatedAmountEur) ?? (quantity && limit ? Math.round(quantity * limit * 100) / 100 : null);
      const condition = detectCondition(a.rationale);
      const priority = Number.parseInt(a.priority, 10);
      return {
        id: ticker || `action-${index + 1}`,
        priority: Number.isFinite(priority) ? priority : index + 1,
        ticker,
        name: a.nom || ticker,
        signal: a.action,
        signalLabel: signalLabel(a.action),
        side,
        orderType: limit ? "LIMIT" : String(a.orderType || "MARKET").toUpperCase(),
        quantity,
        limit,
        amount,
        amountKind: side === "Achat" ? "max" : "brut",
        condition,
        reason: String(a.rationale || "").trim(),
        validUntil: recByTicker.get(ticker)?.reanalyseAfter || "",
      };
    })
    .sort((a, b) => a.priority - b.priority);
}

/** Rows ticked by default: every unconditional order. */
export function defaultSelection(rows) {
  return Object.fromEntries(rows.map((r) => [r.id, !r.condition]));
}

/** Rows that end up in the e-mail / CSV: ticked and not ignored. */
export function selectedRows(rows, picked = {}, skipped = {}) {
  return rows.filter((r) => picked[r.id] && !skipped[r.id]);
}

/** « Vente 4 × 20,85 € » headline of an order row. */
export function orderHeadline(row) {
  const qty = row.quantity ? `${row.quantity} × ` : "";
  if (row.limit) return `${row.side} ${qty}${formatPrice(row.limit)}`;
  return `${row.side}${row.quantity ? ` ${row.quantity}` : ""}${isUnpricedLimit(row) ? "" : " au marché"}`;
}

/** « limite · 83,40 € brut » sub-line of an order row ("" when unknown). */
export function orderAmountLine(row) {
  const kind = isUnpricedLimit(row) ? UNPRICED_LIMIT : row.orderType === "LIMIT" ? "limite" : "au marché";
  return row.amount ? `${kind} · ${formatEuro(row.amount)} ${row.amountKind}` : kind;
}

/** One e-mail bullet per order. */
export function orderSentence(row) {
  const qty = row.quantity ? String(row.quantity) : "(quantité à préciser)";
  const head = `• ${row.side.toUpperCase()} ${qty} ${row.name}${row.ticker && row.ticker !== row.name ? ` (${row.ticker})` : ""}`;
  const price = row.limit
    ? `ordre à cours limité ${formatPrice(row.limit)} ${row.side === "Vente" ? "minimum" : "maximum"}`
    : isUnpricedLimit(row) ? `ordre à cours limité, ${UNPRICED_LIMIT}` : "ordre au marché";
  const amount = row.amount ? `, soit ${formatEuro(row.amount)}${row.side === "Vente" ? " brut" : " maximum"}` : "";
  const condition = row.condition ? ` — sous condition : ${row.condition}` : "";
  return `${head} — ${price}${amount}${condition}`;
}

const MONTHS = ["janvier", "février", "mars", "avril", "mai", "juin", "juillet", "août", "septembre", "octobre", "novembre", "décembre"];

/** « 28 décembre » from an ISO date (local calendar day), "" when invalid. */
export function longDate(iso) {
  const m = /^(\d{4})-(\d{2})-(\d{2})/.exec(String(iso || ""));
  if (!m) return "";
  const month = MONTHS[Number(m[2]) - 1];
  return month ? `${Number(m[3])} ${month}` : "";
}

/** Earliest « à revoir le » date among the rows (ISO), "" when none. */
export function validityDate(rows) {
  const dates = rows.map((r) => r.validUntil).filter((d) => /^\d{4}-\d{2}-\d{2}/.test(d)).sort();
  return dates[0] || "";
}

/**
 * E-mail draft of the selected orders.
 * @param {{rows: object[], account: string, runDate: string}} input
 * @returns {{subject: string, body: string}}
 */
export function buildOrdersEmail({ rows, account, runDate }) {
  const n = rows.length;
  const accountLabel = String(account || "").trim() || "mon compte";
  const subject = `Ordres à passer — ${accountLabel} — ${n} ordre${n > 1 ? "s" : ""}`;
  const runDay = longDate(runDate);
  const validity = longDate(validityDate(rows));
  const lines = [
    "Bonjour,",
    "",
    `Voici les ordres à passer sur ${accountLabel}${runDay ? `, issus de l'analyse Alfred du ${runDay}` : ""} :`,
    "",
    ...rows.map(orderSentence),
    "",
  ];
  if (validity) lines.push(`Validité conseillée : jusqu'au ${validity}.`);
  lines.push("Ces propositions sont générées par une IA et ne constituent pas un conseil en investissement.");
  lines.push("", "— préparé avec Alfred");
  return { subject, body: lines.join("\n") };
}

/** Valid-looking recipients of a « À » field (comma / semicolon separated). */
export function parseRecipients(to) {
  return String(to || "")
    .split(/[,;]/)
    .map((s) => s.trim())
    .filter((s) => /^[^\s@]+@[^\s@]+\.[^\s@]+$/.test(s));
}

/**
 * `mailto:` URL of a draft (RFC 6068: line breaks as %0D%0A). `tooLong` when
 * the URL exceeds what mail apps reliably accept — the UI then copies instead.
 */
export function buildMailtoUrl({ to, subject, body }) {
  const enc = (s) => encodeURIComponent(s);
  const address = parseRecipients(to).map((a) => enc(a).replace(/%40/g, "@")).join(",");
  const crlfBody = String(body || "").replace(/\r?\n/g, "\r\n");
  const url = `mailto:${address}?subject=${enc(subject || "")}&body=${enc(crlfBody)}`;
  return { url, tooLong: url.length > MAILTO_MAX_LENGTH };
}

const CSV_HEADER = ["Priorité", "Sens", "Quantité", "Valeur", "Ticker", "Type d'ordre", "Limite (€)", "Montant estimé (€)", "Condition", "Valide jusqu'au", "Signal", "Motif"];

function csvField(value) {
  const s = value === null || value === undefined ? "" : String(value);
  return /[";\r\n]/.test(s) ? `"${s.replace(/"/g, '""')}"` : s;
}

function csvNumber(value) {
  return Number.isFinite(value) ? String(value).replace(".", ",") : "";
}

/** CSV of the selected orders (« ; » separator, decimal comma, CRLF). */
export function buildOrdersCsv(rows) {
  const lines = [CSV_HEADER, ...rows.map((r) => [
    r.priority,
    r.side,
    r.quantity ?? "",
    r.name,
    r.ticker,
    isUnpricedLimit(r) ? "Limite (prix à préciser)" : r.orderType === "LIMIT" ? "Limite" : "Au marché",
    csvNumber(r.limit),
    csvNumber(r.amount),
    r.condition,
    r.validUntil,
    r.signalLabel,
    r.reason,
  ])];
  return lines.map((cols) => cols.map(csvField).join(";")).join("\r\n") + "\r\n";
}

/** Footer note of the actions panel: sell total · buy max. */
export function ordersTotalsNote(rows) {
  const sum = (side) => rows.filter((r) => r.side === side && r.amount).reduce((s, r) => s + r.amount, 0);
  const sells = sum("Vente");
  const buys = sum("Achat");
  return [sells ? `Ventes ${formatEuro(sells)}` : "", buys ? `achats ${formatEuro(buys)} max` : ""]
    .filter(Boolean)
    .join(" · ")
    .replace(/^achats/, "Achats");
}
