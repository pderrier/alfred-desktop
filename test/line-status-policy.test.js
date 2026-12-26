/**
 * Live line-status monotonicity (prod run 01a297f73f6e: MCP tools called after
 * `submit` re-emitted `analyzing` for finished lines, so the live view showed
 * 0 lines done until the end).
 */
import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { lineStatusRank, isLineStatusDowngrade } from "../src/desktop-shell/line-status-policy.js";

test("a done line is never repainted by a later progress or failure event", () => {
  assert.equal(isLineStatusDowngrade("done", "analyzing"), true);
  assert.equal(isLineStatusDowngrade("done", "failed"), true);
  assert.equal(isLineStatusDowngrade("done", "done"), false);
});

test("a failed line resists progress but accepts a late success", () => {
  assert.equal(isLineStatusDowngrade("failed", "analyzing"), true);
  assert.equal(isLineStatusDowngrade("failed", "done"), false);
});

test("in-flight transitions and rows without a recorded status are free", () => {
  assert.equal(isLineStatusDowngrade(undefined, "analyzing"), false);
  assert.equal(isLineStatusDowngrade("collecting", "analyzing"), false);
  assert.equal(isLineStatusDowngrade("analyzing", "collecting"), false);
});

test("ranks mirror run_state_cache::line_status_rank in Rust", () => {
  const rs = readFileSync(
    fileURLToPath(new URL("../src-tauri/src/run_state_cache.rs", import.meta.url)),
    "utf8",
  );
  const start = rs.indexOf("fn line_status_rank");
  const body = rs.slice(start, rs.indexOf("\n}\n", start));
  const arms = [...body.matchAll(/((?:"[a-z_]+"\s*\|?\s*)+)=>\s*(\d)/g)];
  assert.ok(arms.length >= 2, "could not parse the Rust rank arms");
  for (const [, statuses, rank] of arms) {
    for (const [, status] of statuses.matchAll(/"([a-z_]+)"/g)) {
      assert.equal(lineStatusRank(status), Number(rank), `rank(${status}) differs from Rust`);
    }
  }
  assert.equal(lineStatusRank("analyzing"), 0);
});
