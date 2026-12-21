/**
 * Tests for buildPositionContext() from line-detail-helpers.js
 *
 * Imports the real pure helpers (relative imports, loadable from node).
 */
import test from "node:test";
import assert from "node:assert/strict";

import { buildPositionContext } from "../src/desktop-shell/line-detail-helpers.js";

// ── Tests ────────────────────────────────────────────────────────

test("buildPositionContext: includes ticker and name in preamble", () => {
  const result = buildPositionContext({ ticker: "MC", name: "LVMH" });
  assert.ok(result.includes("Position: MC (LVMH)"));
  assert.ok(result.includes("inspecting their MC (LVMH) position"));
});

test("buildPositionContext: signal and conviction appear in output", () => {
  const result = buildPositionContext({
    ticker: "MC", signal: "ACHETER", conviction: "high"
  });
  assert.ok(result.includes("Signal: ACHETER | Conviction: high"));
});

test("buildPositionContext: position metrics included when present", () => {
  const result = buildPositionContext({
    ticker: "MC",
    details: {
      position: { quantite: 10, poids_pct: 5.2, prix_actuel: 850, plus_moins_value_pct: 12.3 }
    }
  });
  assert.ok(result.includes("Qty: 10"));
  assert.ok(result.includes("Weight: 5.2%"));
  assert.ok(result.includes("P/L: 12.3%"));
});

test("buildPositionContext: market data included when present", () => {
  const result = buildPositionContext({
    ticker: "AI",
    details: {
      market: { prix_actuel: 142.5, pe_ratio: 28.3, revenue_growth: 15.2, profit_margin: 8.1, debt_to_equity: 0.45 }
    }
  });
  assert.ok(result.includes("P/E: 28.3"));
  assert.ok(result.includes("Rev Growth: 15.2%"));
  assert.ok(result.includes("Margin: 8.1%"));
  assert.ok(result.includes("D/E: 0.45"));
});

test("buildPositionContext: analysis sections included when present", () => {
  const result = buildPositionContext({
    ticker: "MC",
    details: {
      analysis: {
        analyse_technique: "Bullish momentum",
        analyse_fondamentale: "Strong earnings",
        analyse_sentiment: "Positive",
        deep_news_summary: "Luxury sector rally",
        raisons_principales: ["Revenue growth", "Market share"],
        risques: ["Currency risk"],
        catalyseurs: ["Asia expansion"]
      }
    }
  });
  assert.ok(result.includes("Technical: Bullish momentum"));
  assert.ok(result.includes("Fundamental: Strong earnings"));
  assert.ok(result.includes("Sentiment: Positive"));
  assert.ok(result.includes("News analysis: Luxury sector rally"));
  assert.ok(result.includes("Key reasons: Revenue growth; Market share"));
  assert.ok(result.includes("Risks: Currency risk"));
  assert.ok(result.includes("Catalysts: Asia expansion"));
});

test("buildPositionContext: news headlines included (max 5)", () => {
  const news = Array.from({ length: 8 }, (_, i) => ({ title: `Article ${i + 1}` }));
  const result = buildPositionContext({ ticker: "MC", details: { news } });
  assert.ok(result.includes("Recent news: Article 1; Article 2; Article 3; Article 4; Article 5"));
  assert.ok(!result.includes("Article 6"));
});

test("buildPositionContext: memory_narrative included when present", () => {
  const result = buildPositionContext({
    ticker: "MC",
    lineMemory: {
      memory_narrative: "Strong growth thesis based on margin expansion."
    }
  });
  assert.ok(result.includes("Memory narrative: Strong growth thesis based on margin expansion."));
});

test("buildPositionContext: empty/missing lineMemory does not add phantom sections", () => {
  const result = buildPositionContext({ ticker: "MC" });
  assert.ok(!result.includes("Memory:"));
  assert.ok(!result.includes("Signals:"));
  assert.ok(!result.includes("History:"));
});

test("buildPositionContext: handles missing rec gracefully", () => {
  const result = buildPositionContext(undefined);
  assert.ok(result.includes("Position: N/A"));
  assert.ok(result.includes("Signal: N/A"));
});

test("buildPositionContext: empty details/market/analysis produce no phantom sections", () => {
  const result = buildPositionContext({ ticker: "MC", details: {} });
  assert.ok(!result.includes("Technical:"));
  assert.ok(!result.includes("Fundamental:"));
  assert.ok(!result.includes("Market:"));
  assert.ok(!result.includes("Recent news:"));
});

test("buildPositionContext: reasons/risks/catalysts capped at 5", () => {
  const result = buildPositionContext({
    ticker: "MC",
    details: {
      analysis: {
        raisons_principales: ["a", "b", "c", "d", "e", "f", "g"],
        risques: ["r1", "r2", "r3", "r4", "r5", "r6"]
      }
    }
  });
  // 5 reasons joined by "; " — 6th and 7th should be excluded
  assert.ok(result.includes("Key reasons: a; b; c; d; e"));
  assert.ok(!result.includes("; f;"), "6th reason 'f' must not appear in reasons list");
  assert.ok(!result.includes("; f\n"), "6th reason 'f' must not appear at end of reasons");
  assert.ok(result.includes("Risks: r1; r2; r3; r4; r5"));
  assert.ok(!result.includes("r6"));
});
