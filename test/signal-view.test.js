import test from "node:test";
import assert from "node:assert/strict";
import {
  signalKey, isKnownSignal, signalLabel, signalTone, convictionLabel, signalChipHtml, countSignals,
  toggleSignalFilter, filterBySignal, signalFilterBarHtml,
} from "../src/desktop-shell/signal-view.js";
import { describeAccountStatus, relativeWhen } from "../src/desktop-shell/sidebar-model.js";

test("signal keys, labels and chip tones (spec §5)", () => {
  assert.equal(signalKey(" allègement "), "ALLEGEMENT");
  assert.equal(signalKey("achat fort"), "ACHAT_FORT");
  assert.deepEqual(
    ["CONSERVER", "ALLEGEMENT", "SURVEILLANCE", "RENFORCEMENT", "ACHAT", "VENTE"].map(signalTone),
    ["hold", "trim", "watch", "buy", "buy", "sell"],
  );
  assert.equal(signalLabel("ALLEGEMENT"), "Allègement");
  assert.equal(signalLabel("COLLECTED"), "Collected");
  assert.equal(isKnownSignal("COLLECTED"), false);
  assert.equal(isKnownSignal("surveiller"), true);
  assert.equal(convictionLabel("moderee"), "modérée");
  assert.equal(convictionLabel("Dégradée"), "dégradée");
  assert.equal(convictionLabel("??"), "");
});

test("chip HTML and per-signal counts", () => {
  assert.equal(signalChipHtml("VENTE", "forte"), '<span class="chip ai sig-sell">Vente · forte</span>');
  assert.equal(signalChipHtml(""), "");
  const counts = countSignals([{ signal: "CONSERVER" }, { signal: "ACHAT" }, { signal: "CONSERVER" }, { signal: "COLLECTED" }]);
  assert.deepEqual(counts.map((c) => [c.label, c.count]), [["Achat", 1], ["Conserver", 2]]);
});

test("sidebar status line", () => {
  const now = Date.parse("2026-12-21T12:00:00Z");
  assert.equal(relativeWhen("2026-12-21T09:00:00Z", now), "il y a 3 h");
  assert.equal(relativeWhen("2026-12-21T11:59:40Z", now), "à l'instant");
  assert.equal(relativeWhen("2026-12-21T11:15:00Z", now), "il y a 45 min");
  assert.match(relativeWhen("2026-07-22T10:00:00Z", now), /^le 22 juil\.$/);
  assert.match(relativeWhen("2025-07-22T10:00:00Z", now), /^le 22 juil\. 2025$/);
  assert.deepEqual(describeAccountStatus({ runs: [] }), { kind: "never", text: "Jamais analysé" });
  const runs = [{ run_id: "r2", status: "running", updated_at: "2026-12-21T11:00:00Z" }, { run_id: "r1", status: "completed", updated_at: "2026-12-21T09:00:00Z" }];
  assert.deepEqual(describeAccountStatus({ runs }, { activeRunId: "r2", progress: { done: 7, total: 14 }, now }), { kind: "live", text: "Analyse en cours · 7/14", pct: 50 });
  // a stale « running » entry that is not the active run is skipped
  assert.deepEqual(describeAccountStatus({ runs }, { now }), { kind: "done", text: "Analysé il y a 3 h" });
  assert.equal(describeAccountStatus({ runs: [{ run_id: "x", status: "failed", updated_at: "2026-12-21T11:00:00Z" }] }, { now }).kind, "failed");
});

test("signal filter: click a chip to filter, click it again or « Toutes » to clear", () => {
  assert.equal(toggleSignalFilter(null, "ENTRER"), "ENTRER");
  assert.equal(toggleSignalFilter(null, "achat sur repli"), "ACHAT_SUR_REPLI", "canonical key");
  assert.equal(toggleSignalFilter("ENTRER", "ENTRER"), null, "second click clears");
  assert.equal(toggleSignalFilter("ENTRER", "VENTE"), "VENTE", "another chip switches");
  assert.equal(toggleSignalFilter("ENTRER", ""), null, "« Toutes » clears");
  assert.equal(toggleSignalFilter("ENTRER", "BOGUS"), null, "unknown signal never filters everything out");
});

test("signal filter applies to positions and order rows alike", () => {
  const items = [{ ticker: "A", signal: "Entrer" }, { ticker: "B", signal: "CONSERVER" }, { ticker: "C", signal: "ENTRER" }, { ticker: "D" }];
  assert.deepEqual(filterBySignal(items, "ENTRER").map((i) => i.ticker), ["A", "C"]);
  assert.equal(filterBySignal(items, null), items, "no filter: the same list");
  assert.deepEqual(filterBySignal(null, "ENTRER"), []);
});

test("signal filter bar: buttons with counts, aria-pressed on the active one", () => {
  const counts = countSignals([{ signal: "ENTRER" }, { signal: "ENTRER" }, { signal: "VENTE" }]);
  const idle = signalFilterBarHtml(counts, null);
  assert.match(idle, /data-sigfilter="" aria-pressed="true">Toutes · 3</);
  assert.match(idle, /class="chip ai sig-buy sigfilter" data-sigfilter="ENTRER" aria-pressed="false"[^>]*>Entrer · 2</);
  const active = signalFilterBarHtml(counts, "VENTE");
  assert.match(active, /data-sigfilter="" aria-pressed="false"/);
  assert.match(active, /data-sigfilter="VENTE" aria-pressed="true"[^>]*>Vente · 1</);
  assert.match(active, /Entrer · 2/, "the other counts stay visible");
  assert.equal(signalFilterBarHtml([], null), "");
});

test("tones carry meaning: buy green, watch amber, reduce orange, sell red, hold neutral", () => {
  assert.equal(signalTone("ACHAT_SUR_REPLI"), "buy");
  assert.equal(signalTone("SURVEILLANCE"), "watch");
  assert.equal(signalTone("ALLEGEMENT"), "trim");
  assert.equal(signalTone("VENTE"), "sell");
  assert.equal(signalTone("CONSERVER"), "hold");
  assert.equal(signalTone(""), "hold");
});
