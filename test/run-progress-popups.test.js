/**
 * Run-progress popups of the Alfred overlay (owner report 2026-12-26: « the
 * popup at the bottom becomes redundant with what the main window shows »).
 * They read the run progress model's counts and are gated on whether the
 * live view is seen. Fictional figures only.
 */
import test from "node:test";
import assert from "node:assert/strict";

import {
  buildNarrationContext,
  buildLinesProgressContext,
  gateRunProgressPopup,
} from "../src/desktop-shell/app-alfred-narration-context.js";

const lines = { total: 36, positions: 31, watchlist: 5, waiting: 0, collecting: 0, analyzing: 13, finished: 23, failed: 0 };

test("« N/M lignes » popup uses the model's one line count", () => {
  const ctx = buildLinesProgressContext({ lines, latestName: "Exemple SA" });
  assert.equal(ctx.initialMessage, "✦ 23/36 lignes (31 positions + 5 watchlist) analysées · dernière : Exemple SA");
  assert.equal(ctx.autoDismissMs, 8000);
  assert.equal(buildLinesProgressContext({ lines }).initialMessage, "✦ 23/36 lignes (31 positions + 5 watchlist) analysées");
  assert.equal(buildLinesProgressContext({ lines: { ...lines, finished: 0 } }), null);
  assert.equal(buildLinesProgressContext(null), null);
});

test("narration popup: the message, or nothing", () => {
  assert.equal(buildNarrationContext({ message: "  Alfred avance.  " }).initialMessage, "Alfred avance.");
  assert.equal(buildNarrationContext({ message: "" }), null);
  assert.equal(buildNarrationContext(null), null);
});

test("gate: no popup while the live view of the run is seen; kept elsewhere or minimised", () => {
  let where = { liveRunOnScreen: true, windowVisible: true };
  const gated = gateRunProgressPopup(buildNarrationContext, () => where);
  assert.equal(gated({ message: "Alfred avance." }), null, "live view on screen: redundant");
  where = { liveRunOnScreen: false, windowVisible: true };
  assert.equal(gated({ message: "Alfred avance." }).initialMessage, "Alfred avance.", "another account / history / settings");
  where = { liveRunOnScreen: true, windowVisible: false };
  assert.equal(gated({ message: "Alfred avance." }).initialMessage, "Alfred avance.", "window minimised");
});
