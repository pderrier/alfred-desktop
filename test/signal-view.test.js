import test from "node:test";
import assert from "node:assert/strict";
import {
  signalKey, isKnownSignal, signalLabel, signalTone, convictionLabel, signalChipHtml, countSignals,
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
