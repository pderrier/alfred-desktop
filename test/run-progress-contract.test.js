/**
 * Contract test: the `alfred://run-progress` model the live view reads is the
 * one `src-tauri/src/run_progress.rs` serialises.
 *
 * Shared fixture `test/fixtures/run-progress-contract.json`: the Rust test
 * `run_progress_wire_shape_matches_the_shared_contract` serialises a
 * `RunProgress` per stage and diffs it against `samples[].progress`; this test
 * feeds the same samples through `live-run-model.js`. A key renamed or a stage
 * added on one side fails here or there.
 */
import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

import {
  STAGES,
  acceptProgress,
  lineCountLabel,
  liveCountText,
  linesOf,
  filterCounts,
  buildStageStrip,
} from "../src/desktop-shell/live-run-model.js";

const fixture = JSON.parse(readFileSync(new URL("./fixtures/run-progress-contract.json", import.meta.url), "utf8"));
const sorted = (list) => [...list].sort();

test("run-progress stage values are the ones the live model accepts", () => {
  assert.deepEqual(STAGES.concat("failed"), fixture.stages);
  assert.deepEqual(fixture.samples.map((s) => s.progress.stage), fixture.stages, "one sample per stage");
});

test("run-progress samples: keys, acceptance, label and counter", () => {
  for (const { progress, label, counter } of fixture.samples) {
    assert.deepEqual(sorted(Object.keys(progress)), sorted(fixture.keys), progress.stage);
    assert.deepEqual(sorted(Object.keys(linesOf(progress))), sorted(fixture.line_keys), "linesOf reads every count");
    assert.deepEqual(linesOf(progress), progress.lines, "no count dropped or defaulted");

    assert.equal(acceptProgress(null, progress), progress, `${progress.stage} accepted`);
    const older = { ...progress, seq: progress.seq - 1 };
    assert.equal(acceptProgress(progress, older), progress, "an older seq never rolls the view back");
    assert.equal(acceptProgress(older, progress), progress);

    assert.equal(lineCountLabel(progress.lines), label);
    assert.equal(liveCountText(progress), counter);
    const counts = filterCounts(progress);
    assert.equal(counts.all, progress.lines.total);
    assert.equal(counts.done, progress.lines.finished);
  }
});

test("run-progress reprise_lines drives the lines card note", () => {
  const reprise = fixture.samples.find((s) => s.progress.reprise_lines);
  const strip = buildStageStrip({ stage: reprise.progress.stage, progress: reprise.progress });
  assert.equal(strip[1].note, `Reprise de ${reprise.progress.reprise_lines} lignes non couvertes`);
});
