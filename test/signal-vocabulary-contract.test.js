/**
 * Contract test: the signal vocabulary the UI renders is the one the Rust
 * engine produces, per line kind.
 *
 * The Rust single source is `HELD_SIGNALS` / `WATCHLIST_SIGNALS` in
 * `src-tauri/src/llm_prompts.rs` — the sets every line prompt renders (codex
 * batch, codex MCP, native, repair) and `validate_recommendation` accepts
 * (pinned on the Rust side by
 * `signal_sets_are_identical_across_prompts_and_validator_per_line_kind`).
 * This test parses those arrays from the Rust source and checks that the UI
 * tone mapping (`signalTone` in signal-view.js) gives every signal of each kind its
 * intended tone — so a signal added in Rust without a UI decision fails here.
 */
import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";

import { signalTone, isKnownSignal, signalKey } from "../src/desktop-shell/signal-view.js";
import { summarizeRunDiff, runDiffChangeClass, scopeRunDiffChanges } from "../src/desktop-shell/run-diff-view.js";

const RUST_PROMPTS = fileURLToPath(new URL("../src-tauri/src/llm_prompts.rs", import.meta.url));

function rustSignalArray(source, name) {
  const match = source.match(new RegExp(`const ${name}: \\[&str; \\d+\\] = \\[([^\\]]*)\\]`));
  assert.ok(match, `${name} array not found in llm_prompts.rs`);
  return [...match[1].matchAll(/"([A-Z_]+)"/g)].map((m) => m[1]);
}

// Intended UI tone per signal, per line kind.
const EXPECTED_TONES = {
  HELD_SIGNALS: {
    ACHAT_FORT: "buy",
    ACHAT: "buy",
    RENFORCEMENT: "buy",
    CONSERVER: "hold",
    ALLEGEMENT: "trim",
    VENTE: "sell",
    SURVEILLANCE: "watch",
  },
  WATCHLIST_SIGNALS: {
    ENTRER: "buy",
    ACHAT_SUR_REPLI: "buy",
    SURVEILLER: "watch",
    ECARTER: "hold",
  },
};

const source = readFileSync(RUST_PROMPTS, "utf8");

for (const [kind, tones] of Object.entries(EXPECTED_TONES)) {
  test(`${kind}: the UI knows exactly the signals the engine emits`, () => {
    assert.deepEqual(rustSignalArray(source, kind).sort(), Object.keys(tones).sort());
  });

  test(`${kind}: every signal renders with its intended tone`, () => {
    for (const [signal, tone] of Object.entries(tones)) {
      assert.ok(isKnownSignal(signal), `${signal} has no UI label`);
      assert.equal(signalTone(signal), tone, signal);
    }
  });
}

// ── Shared Rust↔JS fixture: stance, key normalisation, diff direction ──
// test/fixtures/signal-vocabulary-contract.json is ALSO read by the Rust tests
// in llm_prompts.rs (include_str!), so both sides are pinned to one file.
const CONTRACT = JSON.parse(
  readFileSync(fileURLToPath(new URL("./fixtures/signal-vocabulary-contract.json", import.meta.url)), "utf8"),
);

test("contract fixture: every stance-ranked signal is an engine signal with a UI label", () => {
  const engine = [
    ...rustSignalArray(source, "HELD_SIGNALS"),
    ...rustSignalArray(source, "WATCHLIST_SIGNALS"),
  ].sort();
  assert.deepEqual(Object.keys(CONTRACT.stance).sort(), engine);
  for (const signal of engine) assert.ok(isKnownSignal(signal), signal);
});

test("contract fixture: UI signalKey folds case/accents/separators like Rust signal_key", () => {
  // Synonym folding (SURVEILLER→SURVEILLANCE, ALLEGER→ALLEGEMENT) is done once
  // in Rust at validation; the UI key must match whenever no synonym applies.
  const synonyms = new Set(["SURVEILLER", "SURVEILLANCE", "ALLEGER", "VENDRE", "RENFORCER", "ACHETER"]);
  for (const c of CONTRACT.normalization) {
    if (!c.canonical || synonyms.has(signalKey(c.raw))) continue;
    assert.equal(signalKey(c.raw), c.canonical, c.raw);
  }
});

test("run diff view counts upgrades/downgrades from Rust direction, never string order", () => {
  const directed = CONTRACT.diff.filter((c) => c.direction);
  const changes = directed.map((c, i) => ({
    ticker: `T${i}`, signal_changed: true, direction: c.direction, prev_signal: c.prev, curr_signal: c.curr,
  }));
  const s = summarizeRunDiff(changes);
  assert.equal(s.upgrades, directed.filter((c) => c.direction === "upgrade").length);
  assert.equal(s.downgrades, directed.filter((c) => c.direction === "downgrade").length);
  // CONSERVER → SURVEILLANCE sorts "up" lexicographically but is a downgrade.
  assert.equal(runDiffChangeClass({ direction: "downgrade", prev_signal: "CONSERVER", curr_signal: "SURVEILLANCE" }), "diff-downgrade");
  assert.equal(runDiffChangeClass({ direction: "changed" }), "diff-changed");
  assert.deepEqual(scopeRunDiffChanges([{ ticker: "a" }, { ticker: "B" }], new Set(["A"])), [{ ticker: "a" }]);
});
