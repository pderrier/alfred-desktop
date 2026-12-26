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
} from "../src/desktop-shell/result-view-model.js";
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
