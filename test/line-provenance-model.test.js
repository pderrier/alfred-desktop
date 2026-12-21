/**
 * line-provenance-model.js — the UI renders the provenance recorded by the
 * backend (line_provenance.rs), never a recomputed guess. The contract fixture
 * is the exact shape Rust folds (pinned by
 * `line_provenance::tests::folded_shape_matches_the_ui_contract_fixture`).
 */
import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import {
  PROVENANCE_BLOCK_KEYS,
  COVERAGE_KINDS,
  normalizeLineProvenance,
  coveragePictograms,
  describeWebSearches,
  coverageIconHtml,
  coverageDotsHtml,
} from "../src/desktop-shell/line-provenance-model.js";

const fixture = JSON.parse(readFileSync(new URL("./fixtures/line-provenance-contract.json", import.meta.url), "utf8"));

test("contract: every block key Rust emits is consumed, and only those", () => {
  assert.deepEqual(Object.keys(fixture.blocks).sort(), [...PROVENANCE_BLOCK_KEYS].sort());
  const p = normalizeLineProvenance(fixture);
  assert.deepEqual(Object.keys(p.blocks).sort(), [...PROVENANCE_BLOCK_KEYS].sort());
  // every pictogram reads a real block
  for (const k of COVERAGE_KINDS) assert.ok(PROVENANCE_BLOCK_KEYS.includes(k.block), k.block);
});

test("normalize maps recorded states and keeps sources, dates and extras", () => {
  const p = normalizeLineProvenance(fixture);
  assert.equal(p.recorded, true);
  assert.equal(p.contextLoaded, true);
  assert.equal(p.receivedAt, fixture.received_at);
  assert.equal(p.blocks.price.state, "ok");
  assert.equal(p.blocks.fundamentals.state, "part");
  assert.equal(p.blocks.memory.state, "ko");
  assert.equal(p.blocks.technical.samples, 250);
  assert.equal(p.blocks.news.count, 4);
  assert.equal(p.blocks.news.source, "searxng");
  assert.deepEqual(p.webSearches, { count: 1, queries: ["q"], sources: [{ url: "https://example.org/a", title: "A" }] });
});

test("no record (pre-0.5.0 run) → every pictogram reads « non enregistré », never a guess", () => {
  for (const raw of [null, undefined, {}, "x", { web_searches: { count: 3 } }]) {
    const p = normalizeLineProvenance(raw);
    assert.equal(p.recorded, false);
    assert.ok(Object.values(p.blocks).every((b) => b.state === "unknown"));
    assert.equal(p.webSearches.count, 0);
    assert.ok(coveragePictograms(p).every((x) => x.tooltip.endsWith(": non enregistré")));
    assert.equal(describeWebSearches(p), "");
  }
});

test("unknown recorded state degrades to absent; unsafe source URLs are dropped", () => {
  const p = normalizeLineProvenance({ blocks: { price: { state: "weird" } }, web_searches: { count: -2, sources: [{ url: "javascript:alert(1)" }, { url: "https://x.org" }] } });
  assert.equal(p.blocks.price.state, "ko");
  assert.equal(p.blocks.news.state, "ko");
  assert.equal(p.webSearches.count, 0);
  assert.deepEqual(p.webSearches.sources, [{ url: "https://x.org", title: null }]);
});

test("five pictograms in order with « <type> : <state> » tooltips", () => {
  const pics = coveragePictograms(normalizeLineProvenance(fixture));
  assert.deepEqual(pics.map((p) => p.kind), ["cours", "fond", "tech", "news", "mem"]);
  assert.deepEqual(pics.map((p) => p.tooltip), [
    "Cours : OK", "Fondamentaux : partiel", "Technique : OK", "News : OK", "Mémoire de ligne : absent",
  ]);
});

test("web-search sentence: sources, then searches, then none", () => {
  assert.match(describeWebSearches(normalizeLineProvenance(fixture)), /^1 source trouvée par l'IA sur le web/);
  const searches = normalizeLineProvenance({ ...fixture, web_searches: { count: 3, queries: [], sources: [] } });
  assert.match(describeWebSearches(searches), /^3 recherches web lancées par l'IA/);
  const none = normalizeLineProvenance({ ...fixture, web_searches: { count: 0, queries: [], sources: [] } });
  assert.match(describeWebSearches(none), /^Aucune recherche web/);
});

test("icon HTML carries the state class, small variant and an escaped label", () => {
  const html = coverageIconHtml({ kind: "news", state: "part", tooltip: 'News : "partiel"' }, "sm");
  assert.match(html, /class="ico part sm"/);
  assert.match(html, /aria-label="News : &quot;partiel&quot;"/);
  assert.match(html, /<svg viewBox="0 0 16 16"/);
  assert.equal(coverageIconHtml({ kind: "nope", state: "ok", tooltip: "" }), "");
  assert.equal((coverageDotsHtml(normalizeLineProvenance(fixture)).match(/class="ico /g) || []).length, 5);
});
