import test from "node:test";
import assert from "node:assert/strict";
import {
  toLineState,
  isBackwards,
  reduceLine,
  matchesFilter,
  acceptProgress,
  linesOf,
  lineCountLabel,
  collectedOf,
  liveCountText,
  filterCounts,
  runProgressPopupAllowed,
  estimateRemainingMs,
  formatEta,
  formatDuration,
  buildStageStrip,
  journal,
  pushJournal,
  clockLabel,
  SYNTHESIS_ALLOWANCE_MS,
  JOURNAL_MAX,
} from "../src/desktop-shell/live-run-model.js";

test("backend statuses map to the six view states; a batch retry is a retry", () => {
  assert.equal(toLineState("waiting"), "wait");
  assert.equal(toLineState({ status: "collecting" }), "collect");
  assert.equal(toLineState({ status: "analyzing", progress: "writing…" }), "analyze");
  assert.equal(toLineState({ status: "analyzing", progress: "retry 1/2…" }), "retry");
  assert.equal(toLineState({ status: "repairing" }), "retry");
  assert.equal(toLineState("done"), "done");
  assert.equal(toLineState({ status: "aborted" }), "fail");
  assert.equal(toLineState("bogus"), "wait");
});

test("monotonic: done never goes back, in-flight only moves forward", () => {
  assert.equal(isBackwards("done", "analyze"), true);
  assert.equal(isBackwards("done", "fail"), true);
  assert.equal(isBackwards("fail", "analyze"), true);
  assert.equal(isBackwards("analyze", "collect"), true);
  assert.equal(isBackwards("retry", "analyze"), false);
  assert.equal(isBackwards("analyze", "retry"), false);
  assert.equal(isBackwards("wait", "done"), false);
  assert.equal(isBackwards("done", "done"), false);
});

test("reduceLine: transitions, signal capture and the out-of-order guard", () => {
  let r = reduceLine(null, { status: "analyzing", progress: "loading context…" }, { at: 10 });
  assert.equal(r.entry.state, "analyze");
  assert.equal(r.entry.startedAt, 10);
  assert.equal(r.transition, null);
  r = reduceLine(r.entry, { status: "repairing", progress: "fixing: x" }, { at: 20 });
  assert.equal(r.transition, "retry");
  r = reduceLine(r.entry, { status: "done", recommendation: { signal: "ALLEGEMENT", conviction: "moderee" } }, { at: 30 });
  assert.equal(r.transition, "done");
  assert.equal(r.entry.doneAt, 30);
  assert.equal(r.entry.signal, "ALLEGEMENT");
  assert.equal(r.entry.startedAt, 10);
  // a stale `analyzing` push after done is ignored…
  const stale = reduceLine(r.entry, { status: "analyzing", progress: "validating…" }, { at: 40 });
  assert.equal(stale.entry, r.entry);
  assert.equal(stale.transition, null);
  // …but an authoritative snapshot (backend reopen) applies
  const reopened = reduceLine(r.entry, { status: "analyzing" }, { at: 50, authoritative: true });
  assert.equal(reopened.entry.state, "analyze");
  assert.equal(reopened.entry.doneAt, null);
  const failed = reduceLine(null, { status: "failed", error: "timeout" }, { at: 5 });
  assert.equal(failed.transition, "fail");
  assert.equal(failed.entry.error, "timeout");
});

test("filters: view states per filter", () => {
  const lines = ["wait", "collect", "analyze", "retry", "done", "done", "fail"].map((state) => ({ state }));
  assert.equal(lines.filter((l) => matchesFilter(l.state, "active")).length, 3);
  assert.equal(lines.filter((l) => matchesFilter(l.state, "done")).length, 3);
  assert.equal(lines.filter((l) => matchesFilter(l.state, "wait")).length, 1);
  assert.equal(lines.filter((l) => matchesFilter(l.state, "all")).length, 7);
});

// Fictional run: 31 positions + 5 watchlist lines (the shape of the prod run
// whose indicators disagreed: 31 vs 36 totals, synthesis vs lines).
const lines36 = { total: 36, positions: 31, watchlist: 5, waiting: 3, collecting: 2, analyzing: 8, finished: 23, failed: 1 };
const model = (seq, stage, extra = {}) => ({ run_id: "run-a", seq, stage, reprise_lines: null, lines: lines36, ...extra });

test("run progress: the newest seq of the run wins, another run replaces it", () => {
  const m3 = model(3, "lines");
  assert.equal(acceptProgress(null, m3), m3);
  assert.equal(acceptProgress(m3, model(2, "collect")), m3, "an older poll answer never rolls back");
  assert.equal(acceptProgress(m3, model(3, "synthesis")), m3, "same seq: no change");
  const m4 = model(4, "synthesis");
  assert.equal(acceptProgress(m3, m4), m4);
  const other = { ...model(0, "collect"), run_id: "run-b" };
  assert.equal(acceptProgress(m4, other), other);
  assert.equal(acceptProgress(m4, null), m4);
  assert.equal(acceptProgress(m4, { run_id: "run-a", seq: 9, stage: "bogus" }), m4);
});

test("one line count label, one counter, filter chips from the model", () => {
  assert.equal(lineCountLabel(lines36), "36 lignes (31 positions + 5 watchlist)");
  assert.equal(lineCountLabel({ total: 12, positions: 12 }), "12 lignes");
  assert.equal(lineCountLabel({ total: 1, positions: 1 }), "1 ligne");
  assert.equal(liveCountText(model(1, "lines")), "23/36 lignes (31 positions + 5 watchlist) · 1 en échec");
  assert.equal(liveCountText(null), "");
  assert.deepEqual(filterCounts(model(1, "lines")), { all: 36, active: 10, done: 23, wait: 3 });
  assert.equal(collectedOf(linesOf(model(1, "lines"))), 31);
  assert.deepEqual(linesOf(null), { total: 0, positions: 0, watchlist: 0, waiting: 0, collecting: 0, analyzing: 0, finished: 0, failed: 0, checked: 0 });
  const checked = { ...model(1, "lines"), lines: { ...lines36, checked: 1 } };
  assert.equal(liveCountText(checked), "23/36 lignes (31 positions + 5 watchlist) · 1 vérifiée · 1 en échec");
});

test("a line kept after a light check is done, and marked as checked", () => {
  const r = reduceLine(null, { status: "done", checked: true, recommendation: { signal: "CONSERVER" } }, { at: 1 });
  assert.equal(r.entry.state, "done");
  assert.equal(r.entry.checked, true);
  assert.equal(r.entry.signal, "CONSERVER");
  // the end-of-line push does not carry the flag: it stays
  assert.equal(reduceLine(r.entry, { status: "done" }, { at: 2 }).entry.checked, true);
  assert.equal(reduceLine(null, { status: "done" }, { at: 1 }).entry.checked, false);
});

test("ETA from observed throughput, plus the synthesis allowance", () => {
  assert.equal(estimateRemainingMs({ total: 10, finished: 0, firstStartAt: 0, now: 60_000, stage: "lines" }), null);
  // 2 lines in 120 s → 60 s/line, 8 left → 480 s + synthesis
  assert.equal(estimateRemainingMs({ total: 10, finished: 2, firstStartAt: 0, now: 120_000, stage: "lines" }), 480_000 + SYNTHESIS_ALLOWANCE_MS);
  assert.equal(estimateRemainingMs({ total: 10, finished: 10, firstStartAt: 0, now: 1, stage: "synthesis" }), SYNTHESIS_ALLOWANCE_MS);
  assert.equal(estimateRemainingMs({ total: 10, finished: 10, firstStartAt: 0, now: 1, stage: "done" }), 0);
  assert.equal(formatEta(null), "");
  assert.equal(formatEta(0), "terminée");
  assert.equal(formatEta(30_000), "moins d'une minute");
  assert.equal(formatEta(570_000), "≈ 10 min restantes");
  assert.equal(formatDuration(45_000), "45 s");
  assert.equal(formatDuration(110_000), "1 min 50");
  assert.equal(formatDuration(120_000), "2 min");
});

test("stage strip: one current stage, counts from the model", () => {
  const strip = buildStageStrip({ stage: "lines", progress: model(1, "lines"), collectionMs: 110_000, model: "modèle-x", parallelism: 2 });
  assert.deepEqual(strip.map((s) => s.status), ["done", "cur", "next"]);
  // The watchlist is still collected while lines are analysed: own count,
  // never the current stage again.
  assert.equal(strip[0].count, "31/36");
  assert.equal(strip[0].pct, 86);
  assert.match(strip[0].note, /se poursuit pendant l'analyse$/);
  assert.equal(strip[1].count, "23/36");
  assert.equal(strip[1].pct, 64);
  assert.equal(strip[1].note, "modèle-x · 2 en parallèle");
  assert.equal(strip[2].count, "à venir");

  const collected = { ...lines36, waiting: 0, collecting: 0, analyzing: 13 };
  const full = buildStageStrip({ stage: "lines", progress: model(2, "lines", { lines: collected }), collectionMs: 110_000 });
  assert.equal(full[0].pct, 100);
  assert.match(full[0].note, /1 min 50$/);

  const reprise = buildStageStrip({ stage: "lines", progress: model(3, "lines", { reprise_lines: 2 }) });
  assert.equal(reprise[1].note, "Reprise de 2 lignes non couvertes");
  assert.equal(reprise[1].status, "cur", "the reprise is a sub-state of the line stage");

  const synth = buildStageStrip({ stage: "synthesis", progress: model(4, "synthesis") });
  assert.deepEqual(synth.map((s) => s.status), ["done", "done", "cur"]);
  assert.equal(synth[1].pct, 100);
  assert.equal(synth[2].count, "en cours");
  assert.equal(synth[2].indeterminate, true);
  const end = buildStageStrip({ stage: "done", progress: model(5, "done") });
  assert.equal(end[2].count, "prête");
  assert.equal(end[2].pct, 100);
  const collecting = buildStageStrip({ stage: "collect", progress: model(0, "collect", { lines: { total: 12, positions: 12, waiting: 7, collecting: 2 } }) });
  assert.equal(collecting[0].status, "cur");
  assert.equal(collecting[0].count, "3/12");
  assert.equal(collecting[0].pct, 25);
  assert.equal(buildStageStrip({ stage: "collect", progress: null })[1].count, "");
});

test("run-progress popups only when the live view is not seen", () => {
  assert.equal(runProgressPopupAllowed({ liveRunOnScreen: true, windowVisible: true }), false);
  assert.equal(runProgressPopupAllowed({ liveRunOnScreen: false, windowVisible: true }), true, "another account, history, settings");
  assert.equal(runProgressPopupAllowed({ liveRunOnScreen: true, windowVisible: false }), true, "minimised");
});

test("journal: entries, newest first, dedupe, cap", () => {
  const done = journal.lineDone("Exemple SA", "ALLEGEMENT", "moderee", 1);
  assert.equal(done.text, "terminé · ✦ Allègement (modérée)");
  assert.equal(done.name, "Exemple SA");
  let j = pushJournal([], done);
  j = pushJournal(j, done);
  assert.equal(j.length, 1);
  j = pushJournal(j, journal.narration("  Alfred avance.  ", 2));
  assert.equal(j[0].text, "Alfred avance.");
  assert.equal(pushJournal(j, journal.narration("", 3)), j);
  assert.equal(journal.collectionDone({ total: 36, positions: 31, watchlist: 5 }, 0).text, "◧ Collecte terminée · 36 lignes (31 positions + 5 watchlist)");
  assert.match(journal.repriseStarted(2, 0).text, /Reprise de 2 lignes non couvertes/);
  assert.match(journal.runStopped(0).text, /lignes terminées sont conservées/);
  let big = [];
  for (let i = 0; i < JOURNAL_MAX + 10; i++) big = pushJournal(big, journal.narration(`n${i}`, i));
  assert.equal(big.length, JOURNAL_MAX);
  assert.equal(big[0].text, `n${JOURNAL_MAX + 9}`);
  assert.match(clockLabel(new Date(2026, 0, 1, 9, 5).getTime()), /^09:05$/);
  assert.equal(clockLabel("nope"), "");
});
