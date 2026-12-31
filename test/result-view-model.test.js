import test from "node:test";
import assert from "node:assert/strict";
import {
  eur,
  money,
  signedEur,
  pct,
  toneOf,
  splitSynthesis,
  buildPlanFacts,
  earliestHistoryDate,
  buildBasedOnBadges,
  orderPositions,
  positionFigures,
  isPriceUnavailable,
  buildLineKpis,
  buildLineFacts,
  previousSignals,
  lineActionText,
  UNCONVERTED_QUOTE_FIELD,
  UNCONVERTED_QUOTE_LABEL,
  unconvertedQuoteLabel,
  SPOT_DIVERGENCE_FIELD,
  SPOT_DIVERGENCE_LABEL,
  spotDivergenceText,
  snapshotRowFigures,
} from "../src/desktop-shell/result-view-model.js";
import { buildAllocation, buildReportViewModel } from "../src/desktop-shell/report-view-model.js";
import { normalizeLineProvenance } from "../src/desktop-shell/line-provenance-model.js";
import { readFileSync } from "node:fs";

const fixture = JSON.parse(readFileSync(new URL("./fixtures/line-provenance-contract.json", import.meta.url), "utf8"));

test("number formatting (FR, signed, tones)", () => {
  assert.equal(eur(5201.35, 0), "5 201 €");
  assert.equal(eur(20.5), "20,50 €");
  assert.equal(signedEur(295.61), "+295,61 €");
  assert.equal(signedEur(-12), "−12,00 €");
  assert.equal(pct(26.78), "+26,8 %");
  assert.equal(pct(-4), "−4 %");
  assert.equal(pct(null), "—");
  assert.equal(toneOf(1), "pos");
  assert.equal(toneOf(-1), "neg");
  assert.equal(toneOf(0), "");
});

test("synthesis split keeps paragraphs: lead, one shown, rest behind « Lire la suite »", () => {
  const s = splitSynthesis("Lead para.\n\nSecond para.\n\nThird.\n\nFourth.");
  assert.deepEqual(s, { lead: "Lead para.", shown: ["Second para."], more: ["Third.", "Fourth."] });
  const one = splitSynthesis("Un. Deux. Trois. Quatre. Cinq.");
  assert.equal(one.lead, "Un. Deux.");
  assert.deepEqual(one.shown, ["Trois. Quatre."]);
  assert.deepEqual(one.more, ["Cinq."]);
  assert.deepEqual(splitSynthesis(""), { lead: "", shown: [], more: [] });
});

test("plan facts: value, gain, change since previous run (or cash)", () => {
  const facts = buildPlanFacts({ value: 5000, gain: 300.5, previousRun: { valueDelta: 1200, prevDate: "2026-07-22T10:00:00Z" } });
  assert.deepEqual(facts.map((f) => [f.label, f.value, f.tone, f.data]), [
    ["Valeur", "5 000 €", "", true],
    ["Plus-value", "+300,50 €", "pos", true],
    ["Depuis le 22 juillet", "+1 200 €", "pos", false],
  ]);
  assert.equal(buildPlanFacts({ value: 1, gain: 0, cash: 250 })[2].label, "Liquidités");
  assert.equal(buildPlanFacts({ value: 1, gain: 0 }).length, 2);
});

test("« S'appuie sur » badges", () => {
  const recs = [
    { signal: "CONSERVER", lineMemory: { signal_history: [{ date: "2026-05-27" }, { date: "2026-07-22" }] } },
    { signal: "ALLEGEMENT", lineMemory: { signal_history: [] } },
    { signal: "COLLECTED", lineMemory: {} },
  ];
  assert.equal(earliestHistoryDate(recs), "2026-05-27");
  const badges = buildBasedOnBadges({ recommendations: recs, cash: 0 }, { portfolio: { liquidites_known: false }, cross_account_context: { other_accounts: [{}, {}] } });
  assert.deepEqual(badges.map((b) => [b.ok, b.label]), [
    [true, "2 lignes analysées"],
    [true, "historique depuis mai 2026"],
    [false, "liquidités"],
    [true, "contexte de 2 autres comptes"],
  ]);
  const first = buildBasedOnBadges({ recommendations: [], cash: 100 }, {});
  assert.deepEqual(first.map((b) => [b.ok, b.label]), [[false, "0 ligne analysée"], [false, "historique"], [true, "liquidités"]]);
});

test("positions: held by value desc, watchlist last; row figures", () => {
  const recs = [
    { ticker: "W", type: "watchlist", details: { position: { valorisation: 999 } } },
    { ticker: "S", details: { position: { valorisation: 100, plus_moins_value_pct: -2.5 } } },
    { ticker: "B", details: { position: { valorisation: 700, plus_moins_value_pct: 12 } } },
  ];
  assert.deepEqual(orderPositions(recs).map((r) => r.ticker), ["B", "S", "W"]);
  assert.deepEqual(positionFigures(recs[1]), { value: "100 €", pv: "−2,5 %", tone: "neg" });
  assert.deepEqual(positionFigures({}), { value: "—", pv: "—", tone: "" });
  // no-price sentinel on a real holding; watchlist (0 shares) unaffected
  assert.deepEqual(positionFigures({ details: { position: { quantite: 4, prix_actuel: 0, valorisation: 0, plus_moins_value_pct: -100 } } }), { value: "—", pv: "cours indisponible", tone: "" });
  assert.equal(isPriceUnavailable({ quantite: 0, prix_actuel: 0 }), false);
  assert.equal(isPriceUnavailable({ quantite: 2, prix_actuel: 12 }), false);
});

test("unconverted foreign line: labelled, never valued at 0 nor weighted", () => {
  // The marker field is the Rust one (`UNCONVERTED_QUOTE_FIELD`).
  const rust = readFileSync(new URL("../src-tauri/src/services/native_collection_helpers.rs", import.meta.url), "utf8");
  const match = rust.match(/const UNCONVERTED_QUOTE_FIELD: &str = "([a-z_]+)";/);
  assert.ok(match, "UNCONVERTED_QUOTE_FIELD not found in native_collection_helpers.rs");
  assert.equal(UNCONVERTED_QUOTE_FIELD, match[1]);
  assert.equal(UNCONVERTED_QUOTE_LABEL, "Cours en devise étrangère, non converti");

  const position = { quantite: 10, prix_actuel: 0, valorisation: 0, plus_moins_value_pct: 0, [UNCONVERTED_QUOTE_FIELD]: "USD" };
  assert.equal(unconvertedQuoteLabel(position), UNCONVERTED_QUOTE_LABEL);
  assert.equal(unconvertedQuoteLabel({ quantite: 10, prix_actuel: 0 }), "", "a plain missing price is not this case");
  assert.equal(unconvertedQuoteLabel(null), "");
  // Result view row
  assert.deepEqual(positionFigures({ details: { position } }), { value: "—", pv: UNCONVERTED_QUOTE_LABEL, tone: "" });
  // Line detail KPIs: the USD quote is shown, the EUR value and gain are not.
  const kpis = buildLineKpis({ details: { position, market: { prix_actuel: 182.3, currency: "USD" } } });
  assert.deepEqual(kpis.map((k) => k.value), ["10", "182,30 USD", "—", "—"]);
  // Allocation bar: out of the weights.
  const run = {
    portfolio: {
      valeur_totale: 1000, liquidites: 0,
      positions: [{ ticker: "EUX", valeur_actuelle: 1000 }, { ticker: "USX", valeur_actuelle: 0, [UNCONVERTED_QUOTE_FIELD]: "USD" }],
    },
  };
  assert.deepEqual(buildAllocation(run, []).map((a) => [a.ticker, a.weight]), [["EUX", 100]]);
});

test("report view keeps the quote currency and the Finary / market price gap", () => {
  const rust = readFileSync(new URL("../src-tauri/src/services/finary_valuation.rs", import.meta.url), "utf8");
  assert.equal(SPOT_DIVERGENCE_FIELD, rust.match(/const SPOT_DIVERGENCE_FIELD: &str = "([a-z_]+)";/)?.[1]);

  const gap = { prix_finary_eur: 3, prix_marche_eur: 1.125, ratio_finary_sur_marche: 2.67 };
  const rec = { ticker: "QRX", signal: "CONSERVER", run_id: "r1" };
  const run = {
    run_id: "r1", status: "completed",
    portfolio: { valeur_totale: 120, positions: [{ ticker: "QRX", quantite: 40, prix_actuel: 3, prix_revient: 5, valeur_actuelle: 120, plus_moins_value_pct: -40, [SPOT_DIVERGENCE_FIELD]: gap }] },
    market: { QRX: { prix_actuel: 1.25, currency: "USD" } },
    composed_payload: { recommandations: [rec] },
  };
  const line = buildReportViewModel({ snapshot: { latest_run: run } }).recommendations.find((r) => r.ticker === "QRX");
  assert.deepEqual(buildLineKpis(line).map((k) => k.value), ["40", "1,25 USD", "120 €", "−40 %"]);
  assert.equal(buildLineFacts(line, null)[0].value, "1,25 USD");
  const text = spotDivergenceText(line.details.position);
  assert.equal(SPOT_DIVERGENCE_LABEL, "Écart de cours à vérifier");
  assert.equal(text, "Finary compte l'action à 3,00 €, mais le marché la cote 1,13 € une fois convertie en euros. "
    + "La valeur et la plus-value de cette ligne viennent de Finary : vérifie-les avant de décider.");
  assert.equal(spotDivergenceText({ prix_actuel: 3 }), "");
  assert.equal(spotDivergenceText(null), "");
});

test("a line with an unknown cost shows its value and no gain", () => {
  const position = { quantite: 40, prix_actuel: 3, prix_revient: null, valorisation: 120, plus_moins_value_pct: null };
  assert.deepEqual(positionFigures({ details: { position } }), { value: "120 €", pv: "—", tone: "" });
  assert.deepEqual(buildLineKpis({ details: { position } }).map((k) => k.value), ["40", "3,00 €", "120 €", "—"]);
  // Account view, straight from the snapshot row.
  const row = { quantite: 40, prix_actuel: 3, valeur_actuelle: 120, plus_moins_value_pct: null };
  assert.deepEqual(snapshotRowFigures(row), { value: "120 €", pv: "—", tone: "" });
  assert.deepEqual(snapshotRowFigures({ ...row, plus_moins_value_pct: -40 }), { value: "120 €", pv: "−40 %", tone: "neg" });
});

test("line KPIs prefer the collected price, derive value when missing", () => {
  const kpis = buildLineKpis({ details: { position: { quantite: 12, prix_actuel: 20, plus_moins_value_pct: 5 }, market: { prix_actuel: 21 } } });
  assert.deepEqual(kpis.map((k) => k.value), ["12", "21,00 €", "252 €", "+5 %"]);
  assert.equal(kpis[1].data, true);
});

test("line KPIs: a foreign-currency quote keeps its currency and never values the EUR line", () => {
  // EUR line (Finary) on a Copenhagen listing quoted in DKK.
  const kpis = buildLineKpis({
    details: {
      position: { quantite: 20, prix_actuel: 36.7, plus_moins_value_pct: -8.25 },
      market: { prix_actuel: 273.95, currency: "DKK" },
    },
  });
  assert.deepEqual(kpis.map((k) => k.value), ["20", "273,95 DKK", "734 €", "−8,3 %"]);
  // EUR quote unchanged (regression).
  const eurKpis = buildLineKpis({ details: { position: { quantite: 2, prix_actuel: 20 }, market: { prix_actuel: 21, currency: "EUR" } } });
  assert.deepEqual(eurKpis.map((k) => k.value).slice(1, 3), ["21,00 €", "42 €"]);
  assert.equal(money(1234.5, "GBp"), "1 234,50 GBp");
  assert.equal(money(12, null), "12,00 €");
});

test("Données tab: facts with ◧ source + date, missing ones flagged", () => {
  const rec = {
    details: {
      market: { prix_actuel: 20.85, pe_ratio: 24.45, revenue_growth: -4, profit_margin: null },
      technicalSnapshot: { samples: 250, indicators: { rsi_14: 63.57 } },
      news: [{}, {}],
    },
    lineMemory: { signal_history: [] },
  };
  const facts = buildLineFacts(rec, normalizeLineProvenance(fixture));
  const byLabel = Object.fromEntries(facts.map((f) => [f.label, f]));
  assert.equal(byLabel.Cours.value, "20,85 €");
  assert.match(byLabel.Cours.source, /^◧ Cours · boursorama · \d\d\/12 \d\d:\d\d$/);
  assert.equal(byLabel["Marge nette"].missing, true);
  assert.equal(byLabel["Marge nette"].value, "absente");
  assert.equal(byLabel["Historique de cours"].value, "250 séances");
  assert.equal(byLabel["RSI (14 j)"].value, "63,6");
  assert.equal(byLabel["Articles de presse"].value, "2 articles");
  assert.equal(byLabel["Mémoire de ligne"].missing, true);
});

test("history + action text", () => {
  const rec = { action: "Vendre 3 titres.", lineMemory: { signal_history: [{ date: "2026-07-22", signal: "CONSERVER", conviction: "moderee" }, { date: "2026-05-01", recommendation: "ACHAT" }, { date: "2026-06-01" }] } };
  assert.deepEqual(previousSignals(rec), [
    { date: "2026-05-01", signal: "ACHAT", conviction: "" },
    { date: "2026-07-22", signal: "CONSERVER", conviction: "moderee" },
  ]);
  assert.equal(lineActionText(rec), "Vendre 3 titres.");
  assert.equal(lineActionText({ action: "N/A" }), "");
});
