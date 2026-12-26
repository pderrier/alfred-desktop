/**
 * Pure context builders of the run-progress popups of the Alfred overlay:
 * `alfred-analysis-narration` (LLM narration) and `alfred-analysis-progress`
 * (« N/M lignes analysées »), plus the gate every run-progress popup goes
 * through — they repeat the live view, so they appear only when the user
 * does not see it (`runProgressPopupAllowed`).
 *
 * Relative imports only, so they can be unit-tested from Node (no webview).
 */
import { linesOf, lineCountLabel, runProgressPopupAllowed } from "./live-run-model.js";

export function buildNarrationContext(extra) {
  const message = extra && typeof extra.message === "string" ? extra.message.trim() : "";
  if (!message) return null;
  return {
    initialMessage: message,
    autoDismissMs: 12000,
    actions: []
  };
}

/**
 * « ✦ 23/36 lignes (31 positions + 5 watchlist) analysées · dernière : Exemple SA »
 * — the counts of the run progress model, the same as the live view's.
 * @param {{lines?: object, latestName?: string}|null} extra
 */
export function buildLinesProgressContext(extra) {
  const lines = linesOf({ lines: extra?.lines });
  if (!lines.total || !lines.finished) return null;
  const latest = typeof extra?.latestName === "string" && extra.latestName ? ` · dernière : ${extra.latestName}` : "";
  return {
    initialMessage: `✦ ${lines.finished}/${lineCountLabel(lines)} analysées${latest}`,
    autoDismissMs: 8000,
    actions: []
  };
}

/**
 * Wrap a run-progress context builder: `null` (the overlay's « nothing to
 * show ») while the live view of the run is on screen in a visible window.
 * @param {(extra: object) => object|null} build
 * @param {() => {liveRunOnScreen: boolean, windowVisible: boolean}} where
 */
export function gateRunProgressPopup(build, where) {
  return (extra) => (runProgressPopupAllowed(where()) ? build(extra) : null);
}
