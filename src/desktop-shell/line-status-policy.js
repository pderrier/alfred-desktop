/**
 * Live line-status monotonicity — frontend mirror of the Rust rule in
 * `run_state_cache::line_status_rank` (src-tauri/src/run_state_cache.rs).
 *
 * Within a run a line's status only moves forward: in-flight (0) <
 * failed/aborted (1) < done (2). A push event that would lower the rank (e.g.
 * an `analyzing` progress emitted by an MCP tool the model calls after
 * `submit`) is stale and must not repaint a finished row. The backend already
 * refuses such writes; this guards the row against out-of-order events.
 * Re-analysis of a closed line is an explicit backend reopen, which the next
 * polled `line_status` snapshot (authoritative) carries.
 */

export function lineStatusRank(status) {
  if (status === "done" || status === "completed") return 2;
  if (status === "failed" || status === "aborted") return 1;
  return 0;
}

/** True when moving a row from `current` to `next` would downgrade it. */
export function isLineStatusDowngrade(current, next) {
  return lineStatusRank(next) < lineStatusRank(current);
}
