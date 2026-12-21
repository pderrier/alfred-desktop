import test from "node:test";
import assert from "node:assert/strict";
import {
  toLineState,
  isBackwards,
  reduceLine,
  matchesFilter,
  countLines,
  toStage,
  advanceStage,
  stageFromLines,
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

test("filters and counts", () => {
  const lines = ["wait", "collect", "analyze", "retry", "done", "done", "fail"].map((state) => ({ state }));
  const c = countLines(lines);
  assert.deepEqual(c, { all: 7, active: 3, done: 3, wait: 1, fail: 1, finished: 2 });
  assert.equal(lines.filter((l) => matchesFilter(l.state, "active")).length, 3);
  assert.equal(lines.filter((l) => matchesFilter(l.state, "done")).length, 3);
  assert.equal(lines.filter((l) => matchesFilter(l.state, "wait")).length, 1);
  assert.equal(lines.filter((l) => matchesFilter(l.state, "all")).length, 7);
});

test("stages: mapping, monotonic advance, derivation from lines", () => {
  assert.equal(toStage("enriching_market"), "collect");
  assert.equal(toStage("analyzing_lines"), "analyze");
  assert.equal(toStage("llm_generating"), "synth");
  assert.equal(toStage("completed_degraded"), "end");
  assert.equal(toStage("??"), "");
  assert.equal(advanceStage("analyze", "collect"), "analyze");
  assert.equal(advanceStage("analyze", "synth"), "synth");
  assert.equal(advanceStage(null, ""), "collect");
  assert.equal(stageFromLines([{ state: "wait" }, { state: "collect" }]), "collect");
  assert.equal(stageFromLines([{ state: "wait" }, { state: "done" }]), "analyze");
  assert.equal(stageFromLines([{ state: "done" }], true), "synth");
  assert.equal(stageFromLines([]), "");
});

test("ETA from observed throughput, plus the synthesis allowance", () => {
  assert.equal(estimateRemainingMs({ total: 10, finished: 0, firstStartAt: 0, now: 60_000, stage: "analyze" }), null);
  // 2 lines in 120 s → 60 s/line, 8 left → 480 s + synthesis
  assert.equal(estimateRemainingMs({ total: 10, finished: 2, firstStartAt: 0, now: 120_000, stage: "analyze" }), 480_000 + SYNTHESIS_ALLOWANCE_MS);
  assert.equal(estimateRemainingMs({ total: 10, finished: 10, firstStartAt: 0, now: 1, stage: "synth" }), SYNTHESIS_ALLOWANCE_MS);
  assert.equal(estimateRemainingMs({ total: 10, finished: 10, firstStartAt: 0, now: 1, stage: "end" }), 0);
  assert.equal(formatEta(null), "");
  assert.equal(formatEta(0), "terminée");
  assert.equal(formatEta(30_000), "moins d'une minute");
  assert.equal(formatEta(570_000), "≈ 10 min restantes");
  assert.equal(formatDuration(45_000), "45 s");
  assert.equal(formatDuration(110_000), "1 min 50");
  assert.equal(formatDuration(120_000), "2 min");
});

test("stage strip: counts, bars and notes per stage", () => {
  const lines = [{ state: "done" }, { state: "done" }, { state: "analyze" }, { state: "wait" }];
  const strip = buildStageStrip({ stage: "analyze", lines, collection: { completed: 4, total: 4 }, collectionMs: 110_000, model: "modèle-x", parallelism: 2 });
  assert.deepEqual(strip.map((s) => s.status), ["done", "cur", "next"]);
  assert.equal(strip[0].count, "4/4");
  assert.equal(strip[0].pct, 100);
  assert.match(strip[0].note, /1 min 50$/);
  assert.equal(strip[1].count, "2/4");
  assert.equal(strip[1].pct, 50);
  assert.equal(strip[1].note, "modèle-x · 2 en parallèle");
  assert.equal(strip[2].count, "à venir");
  const synth = buildStageStrip({ stage: "synth", lines, collection: null });
  assert.equal(synth[2].count, "en cours");
  assert.equal(synth[2].indeterminate, true);
  const end = buildStageStrip({ stage: "end", lines, collection: null });
  assert.equal(end[2].count, "prête");
  assert.equal(end[2].pct, 100);
  const collecting = buildStageStrip({ stage: "collect", lines: [], collection: { completed: 3, total: 12 } });
  assert.equal(collecting[0].count, "3/12");
  assert.equal(collecting[0].pct, 25);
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
  assert.match(journal.collectionDone(14, 0).text, /14 lignes/);
  assert.match(journal.runStopped(0).text, /lignes terminées sont conservées/);
  let big = [];
  for (let i = 0; i < JOURNAL_MAX + 10; i++) big = pushJournal(big, journal.narration(`n${i}`, i));
  assert.equal(big.length, JOURNAL_MAX);
  assert.equal(big[0].text, `n${JOURNAL_MAX + 9}`);
  assert.match(clockLabel(new Date(2026, 0, 1, 9, 5).getTime()), /^09:05$/);
  assert.equal(clockLabel("nope"), "");
});
