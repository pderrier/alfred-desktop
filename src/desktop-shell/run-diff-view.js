/**
 * « Ce qui a bougé » — pure view model of `get_run_diff_local`.
 *
 * The upgrade/downgrade call is made ONCE, in Rust
 * (`llm_prompts::signal_change_direction`, stance ordinal shared with the
 * contract fixture test/fixtures/signal-vocabulary-contract.json). This module
 * only reads each change's `direction`; it never compares signal strings
 * (a lexicographic compare made SURVEILLANCE → SURVEILLER and
 * CONSERVER → SURVEILLANCE look like upgrades).
 */

/** Changes scoped to the tickers of the current run (all when none given). */
export function scopeRunDiffChanges(changes, runTickers) {
  const list = Array.isArray(changes) ? changes : [];
  const tickers = runTickers instanceof Set ? runTickers : new Set();
  if (tickers.size === 0) return list;
  return list.filter((c) => tickers.has(String(c?.ticker || "").toUpperCase()));
}

/** Summary counts of a (scoped) change list. */
export function summarizeRunDiff(changes) {
  const s = { signal_changes: 0, upgrades: 0, downgrades: 0, significant_moves: 0 };
  for (const c of changes || []) {
    if (c?.signal_changed) {
      s.signal_changes++;
      if (c.direction === "upgrade") s.upgrades++;
      else if (c.direction === "downgrade") s.downgrades++;
    }
    if (c?.significant_price_move) s.significant_moves++;
  }
  return s;
}

/** CSS class of a signal change chip. */
export function runDiffChangeClass(change) {
  if (change?.direction === "upgrade") return "diff-upgrade";
  if (change?.direction === "downgrade") return "diff-downgrade";
  return "diff-changed";
}
