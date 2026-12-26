/**
 * Pure context builder for the `alfred-run-stage-toast` trigger (P1-2).
 *
 * The Rust backend emits `alfred://run-stage` events during the early
 * pre-LLM phase of a run — Finary fetch, snapshot receipt, market
 * enrichment. This module maps each granular stage to a short FR toast
 * message so the overlay can show progressive feedback while Alfred is still
 * preparing data (only when the live view is not on screen — see
 * `runProgressPopupAllowed`).
 *
 * Counts come from the run progress model (`extra.lines`, the same counts as
 * every live indicator), never from the stage event.
 *
 * Relative imports only, so it can be unit-tested from Node (no webview).
 */
import { linesOf, lineCountLabel, collectedOf } from "./live-run-model.js";

/**
 * Map a run-stage notification to the overlay context.
 *
 * Returns null when the stage is not one of the early-run stages we
 * narrate (e.g. `analyzing_lines`, `llm_generating`, `completed` — those are
 * owned by the narration trigger and the live view, not by this toast).
 * Returning null aborts firing the trigger, per the overlay contract.
 *
 * @param {object|null|undefined} extra — `{ stage, lines?: {total, waiting, collecting} }`
 * @returns {object|null} Overlay context with `initialMessage` + `autoDismissMs`.
 */
export function buildRunStageContext(extra) {
  if (!extra || typeof extra !== "object") return null;
  const stage = typeof extra.stage === "string" ? extra.stage : "";
  if (!stage) return null;

  const message = formatStageMessage(stage, extra);
  if (!message) return null;

  return {
    initialMessage: message,
    autoDismissMs: 5000,
    actions: []
  };
}

/**
 * Pure stage → FR message mapping. Exposed for direct unit testing.
 * Stages not present in the map return "" (the trigger then returns null
 * and the overlay skips firing).
 */
export function formatStageMessage(stage, extra) {
  const lines = linesOf({ lines: extra?.lines });
  switch (stage) {
    case "finary_fetching":
      return "Récupération du portefeuille Finary…";
    case "snapshot_received":
      return lines.total > 0 ? `✓ Snapshot reçu (${lineCountLabel(lines)})` : "✓ Snapshot reçu";
    case "enriching_market":
      return lines.total > 0 ? `Cours marché (${collectedOf(lines)}/${lines.total})…` : "Récupération des cours marché…";
    default:
      return "";
  }
}
