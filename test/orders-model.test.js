import test from "node:test";
import assert from "node:assert/strict";
import {
  MAILTO_MAX_LENGTH,
  formatEuro,
  formatPrice,
  detectCondition,
  buildOrderRows,
  defaultSelection,
  selectedRows,
  orderHeadline,
  orderAmountLine,
  orderSentence,
  longDate,
  validityDate,
  buildOrdersEmail,
  parseRecipients,
  buildMailtoUrl,
  buildOrdersCsv,
  ordersTotalsNote,
} from "../src/desktop-shell/orders-model.js";

// Fictional actions with the shapes real runs produce.
const ACTIONS = [
  { priority: "2", action: "ALLEGEMENT", ticker: "BBB", nom: "Beta Industrie", orderType: "LIMIT", quantity: 5, priceLimit: 50, estimatedAmountEur: null,
    rationale: "Vendre 5 titres à cours limité de 50,00 € minimum. Conserver 15 titres." },
  { priority: "1", action: "ALLEGEMENT", ticker: "AAA", nom: "Alpha Logiciels", orderType: "LIMIT", quantity: 3, priceLimit: 30.5, estimatedAmountEur: 91.5,
    rationale: "Proposer à la vente 3 titres à cours limité de 30,50 €." },
  { priority: "3", action: "ACHAT", ticker: "CCC", nom: "Gamma Services", orderType: "LIMIT", quantity: 2, priceLimit: 120, estimatedAmountEur: null,
    rationale: "Après stabilisation autour de 120 € et une croissance supérieure à 5 %, acheter 2 titres à 120 €." },
  { priority: "4", action: "RENFORCEMENT", ticker: "DDD", nom: "Delta", orderType: "MARKET", quantity: null, priceLimit: null, estimatedAmountEur: null,
    rationale: "Renforcer légèrement." },
];
const RECS = [
  { ticker: "AAA", reanalyseAfter: "2026-12-28" },
  { ticker: "BBB", reanalyseAfter: "2027-01-05" },
];

test("euro formatting uses plain spaces (mail / CSV safe)", () => {
  assert.equal(formatEuro(1234.5), "1 234,50 €");
  assert.equal(formatEuro(NaN), "—");
});

test("condition detection: leading conditional clause only", () => {
  assert.equal(detectCondition(ACTIONS[2].rationale), "Après stabilisation autour de 120 € et une croissance supérieure à 5 %");
  assert.equal(detectCondition("Si le cours repasse 10 €, vendre 2 titres."), "Si le cours repasse 10 €");
  assert.equal(detectCondition("Vendre 5 titres si possible."), "");
  assert.equal(detectCondition(""), "");
});

test("rows: priority order, side, amount, condition, validity", () => {
  const rows = buildOrderRows(ACTIONS, RECS);
  assert.deepEqual(rows.map((r) => r.ticker), ["AAA", "BBB", "CCC", "DDD"]);
  const [a, b, c, d] = rows;
  assert.equal(a.side, "Vente");
  assert.equal(a.amount, 91.5);
  assert.equal(a.amountKind, "brut");
  assert.equal(a.validUntil, "2026-12-28");
  assert.equal(b.amount, 250); // quantity × limit when the amount is missing
  assert.equal(c.side, "Achat");
  assert.equal(c.amountKind, "max");
  assert.ok(c.condition);
  assert.equal(d.orderType, "MARKET");
  assert.equal(d.amount, null);
  assert.equal(orderHeadline(a), "Vente 3 × 30,50 €");
  assert.equal(orderAmountLine(a), "limite · 91,50 € brut");
  assert.equal(orderHeadline(d), "Achat au marché");
  assert.equal(orderAmountLine(d), "au marché");
});

test("a price under a cent reaches the screen, the e-mail and the CSV", () => {
  const [row] = buildOrderRows([{ priority: "1", action: "VENTE", ticker: "TINY", nom: "Tiny", orderType: "LIMIT", quantity: 400, priceLimit: 0.2417, rationale: "Vendre." }]);
  assert.equal(formatPrice(30.5), "30,50 €");
  assert.equal(orderHeadline(row), "Vente 400 × 0,2417 €");
  assert.equal(row.amount, 96.68);
  assert.match(orderSentence(row), /cours limité 0,2417 € minimum, soit 96,68 € brut/);
  assert.match(buildOrdersCsv([row]), /;Limite;0,2417;96,68;/);
});

test("a limit order without a price is never shown as a market order", () => {
  const [row] = buildOrderRows([{ priority: "1", action: "VENTE", ticker: "AAA", nom: "Alpha", orderType: "LIMIT", quantity: 3, priceLimit: null, rationale: "Vendre à cours limité." }]);
  assert.equal(orderHeadline(row), "Vente 3");
  assert.equal(orderAmountLine(row), "prix limite à préciser");
  assert.match(orderSentence(row), /ordre à cours limité, prix limite à préciser/);
  assert.match(buildOrdersCsv([row]), /;Limite \(prix à préciser\);;;/);
  const all = [orderHeadline(row), orderAmountLine(row), orderSentence(row), buildOrdersCsv([row])].join();
  assert.doesNotMatch(all, /au marché/i);
});

test("selection: unconditional rows ticked by default; ignored rows excluded", () => {
  const rows = buildOrderRows(ACTIONS, RECS);
  const picked = defaultSelection(rows);
  assert.deepEqual(picked, { AAA: true, BBB: true, CCC: false, DDD: true });
  assert.deepEqual(selectedRows(rows, picked, { BBB: true }).map((r) => r.ticker), ["AAA", "DDD"]);
});

test("e-mail: subject, one bullet per order, validity, disclaimer, never « envoyé »", () => {
  const rows = selectedRows(buildOrderRows(ACTIONS, RECS), { AAA: true, BBB: true, CCC: true });
  const { subject, body } = buildOrdersEmail({ rows, account: "PEA Exemple", runDate: "2026-12-21T09:38:00Z" });
  assert.equal(subject, "Ordres à passer — PEA Exemple — 3 ordres");
  assert.match(body, /^Bonjour,\n\nVoici les ordres à passer sur PEA Exemple, issus de l'analyse Alfred du 21 décembre :/);
  assert.match(body, /• VENTE 3 Alpha Logiciels \(AAA\) — ordre à cours limité 30,50 € minimum, soit 91,50 € brut/);
  assert.match(body, /• ACHAT 2 Gamma Services \(CCC\) — ordre à cours limité 120,00 € maximum, soit 240,00 € maximum — sous condition : Après stabilisation/);
  assert.match(body, /Validité conseillée : jusqu'au 28 décembre\./);
  assert.match(body, /générées par une IA et ne constituent pas un conseil en investissement/);
  assert.doesNotMatch(body, /envoyé/);
  const single = buildOrdersEmail({ rows: rows.slice(0, 1), account: "", runDate: "" });
  assert.match(single.subject, /— 1 ordre$/);
  assert.doesNotMatch(single.body, /issus de l'analyse/);
  const noQty = orderSentence(buildOrderRows([ACTIONS[3]])[0]);
  assert.match(noQty, /^• ACHAT \(quantité à préciser\) Delta \(DDD\) — ordre au marché$/);
});

test("dates", () => {
  assert.equal(longDate("2026-08-01"), "1 août");
  assert.equal(longDate("x"), "");
  assert.equal(validityDate([{ validUntil: "2027-01-05" }, { validUntil: "" }, { validUntil: "2026-12-28" }]), "2026-12-28");
  assert.equal(validityDate([]), "");
});

test("mailto: recipients, RFC 6068 encoding with CRLF, too-long fallback", () => {
  assert.deepEqual(parseRecipients("moi@exemple.fr; pas-un-mail , courtier@banque.example"), ["moi@exemple.fr", "courtier@banque.example"]);
  const { url, tooLong } = buildMailtoUrl({ to: "moi@exemple.fr", subject: "Ordres & co", body: "Ligne 1\nLigne 2" });
  assert.equal(url, "mailto:moi@exemple.fr?subject=Ordres%20%26%20co&body=Ligne%201%0D%0ALigne%202");
  assert.equal(tooLong, false);
  const long = buildMailtoUrl({ to: "", subject: "s", body: "x".repeat(MAILTO_MAX_LENGTH) });
  assert.equal(long.tooLong, true);
  assert.match(long.url, /^mailto:\?subject=s&body=/);
});

test("CSV: header, decimal comma, quoting, CRLF", () => {
  const rows = buildOrderRows(ACTIONS, RECS).slice(0, 3);
  const csv = buildOrdersCsv(rows);
  const lines = csv.split("\r\n");
  assert.equal(lines[0], "Priorité;Sens;Quantité;Valeur;Ticker;Type d'ordre;Limite (€);Montant estimé (€);Condition;Valide jusqu'au;Signal;Motif");
  assert.equal(lines[1], "1;Vente;3;Alpha Logiciels;AAA;Limite;30,5;91,5;;2026-12-28;Allègement;Proposer à la vente 3 titres à cours limité de 30,50 €.");
  assert.match(lines[3], /^3;Achat;2;Gamma Services;CCC;Limite;120;240;Après stabilisation/);
  assert.equal(lines.at(-1), "");
  assert.match(buildOrdersCsv([{ ...rows[0], reason: 'Dit "oui"; puis non' }]), /"Dit ""oui""; puis non"/);
});

test("totals note", () => {
  const rows = buildOrderRows(ACTIONS, RECS);
  assert.equal(ordersTotalsNote(rows), "Ventes 341,50 € · achats 240,00 € max");
  assert.equal(ordersTotalsNote(rows.filter((r) => r.side === "Achat")), "Achats 240,00 € max");
  assert.equal(ordersTotalsNote([]), "");
});
