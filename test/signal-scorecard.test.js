/** renderSignalScorecardHtml (line detail « Historique » tab) — FR, no emoji. */
import test from "node:test";
import assert from "node:assert/strict";
import { renderSignalScorecardHtml } from "../src/desktop-shell/line-detail-helpers.js";

test("empty or missing data renders nothing", () => {
  assert.equal(renderSignalScorecardHtml(null), "");
  assert.equal(renderSignalScorecardHtml({ signals: [] }), "");
});

test("summary, verdicts, pending tooltip, missed-drop flag, stale marker", () => {
  const html = renderSignalScorecardHtml({
    overall_accuracy_pct: 67, scored_count: 3, correct_count: 2, trend: "improving",
    signals: [
      { date: "2026-07-01", signal: "ACHAT", accuracy: "correct", price_at_signal: 10, return_pct: 12.5 },
      { date: "2026-08-01", signal: "VENTE", accuracy: "incorrect", price_at_signal: 11.2, return_pct: -3, stale: true },
      { date: "2026-09-01", signal: "CONSERVER", accuracy: "pending", pending_days_remaining: 4 },
      { date: "2026-10-01", signal: "SURVEILLANCE", accuracy: "neutral", kind: "watch", flag: "watch_missed_drop" },
      { date: "2026-11-01", signal: "SURVEILLANCE", accuracy: "neutral", kind: "watch", signal_note: "<x>" },
    ],
  });
  assert.match(html, /67 % de signaux justes \(2\/3 évalués\) · en progrès/);
  assert.match(html, /<td>1 juillet<\/td><td>Achat<\/td>/);
  assert.match(html, /<td>\+12,5 %<\/td><td>juste<\/td>/);
  assert.match(html, /<td>−3 %<\/td><td>à revoir<\/td>/);
  assert.match(html, /\(ancien\)/);
  assert.match(html, /title="Évaluation possible dans 4 jours"/);
  assert.match(html, /baisse manquée/);
  assert.match(html, /<td>surveillance<\/td>/);
  assert.doesNotMatch(html, /[\u{1F300}-\u{1FAFF}✅❌➖]/u);
});

test("a signal priced in another currency than today's price is shown as not comparable", () => {
  const html = renderSignalScorecardHtml({
    overall_accuracy_pct: 0, scored_count: 0, correct_count: 0,
    signals: [{ date: "2026-12-01", signal: "CONSERVER", accuracy: "neutral", price_at_signal: 269.25, return_pct: null, flag: "currency_mismatch" }],
  });
  assert.match(html, /<td>—<\/td><td>non comparable<\/td>/);
  assert.match(html, /title="Cours au signal et cours actuel dans des devises différentes"/);
});
