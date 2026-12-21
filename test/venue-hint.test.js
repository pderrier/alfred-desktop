/**
 * Tests for venueLabelFromSymbol() and renderVenueHint() from line-detail-helpers.js
 * (v0.3 #23 — UI venue display).
 *
 * Imports the real pure helpers (relative imports, loadable from node).
 */
import test from "node:test";
import assert from "node:assert/strict";

import { venueLabelFromSymbol, renderVenueHint } from "../src/desktop-shell/line-detail-helpers.js";

// ── venueLabelFromSymbol ─────────────────────────────────────────

test("venueLabelFromSymbol: maps every documented Yahoo suffix to its city", () => {
  // Spot-check every suffix in YAHOO_VENUE_BY_SUFFIX — if any mapping
  // regresses, this test fires the exact entry that broke.
  const expectations = [
    ["STMPA.PA", "Paris"],
    ["ASML.AS", "Amsterdam"],
    ["SAP.DE", "Frankfurt"],
    ["BARC.L", "London"],
    ["STLAM.MI", "Milan"],
    ["TEF.MC", "Madrid"],
    ["KBC.BR", "Brussels"],
    ["JMT.LS", "Lisbon"],
    ["NESN.SW", "Swiss"],
    ["NOKIA.HE", "Helsinki"],
    ["ERIC-B.ST", "Stockholm"],
    ["NOVO-B.CO", "Copenhagen"],
    ["EQNR.OL", "Oslo"],
    ["EBS.VI", "Vienna"],
    ["7203.T", "Tokyo"],
    ["0700.HK", "Hong Kong"],
    ["PETR4.SA", "São Paulo"],
    ["BHP.AX", "Sydney"],
    ["TCS.NS", "Mumbai"],
    ["600519.SS", "Shanghai"],
    ["000001.SZ", "Shenzhen"]
  ];
  for (const [symbol, expected] of expectations) {
    assert.equal(
      venueLabelFromSymbol(symbol),
      expected,
      `${symbol} should map to ${expected}`
    );
  }
});

test("venueLabelFromSymbol: bare US ticker returns empty string", () => {
  // US tickers (AAPL, MSFT, …) have no Yahoo suffix — the canonical symbol
  // and the broker ticker are identical, so we render nothing extra.
  assert.equal(venueLabelFromSymbol("AAPL"), "");
  assert.equal(venueLabelFromSymbol("MSFT"), "");
  assert.equal(venueLabelFromSymbol("BRK-B"), "");
});

test("venueLabelFromSymbol: unknown suffix returns empty string", () => {
  // A new exchange suffix not yet in our mapping (e.g. ".XX") should NOT
  // throw nor render "undefined". Empty string lets the caller decide a
  // graceful fallback.
  assert.equal(venueLabelFromSymbol("FOO.XX"), "");
  assert.equal(venueLabelFromSymbol("BAR.UNKNOWN"), "");
});

test("venueLabelFromSymbol: handles null/undefined/empty gracefully", () => {
  assert.equal(venueLabelFromSymbol(null), "");
  assert.equal(venueLabelFromSymbol(undefined), "");
  assert.equal(venueLabelFromSymbol(""), "");
  assert.equal(venueLabelFromSymbol("   "), "");
});

test("venueLabelFromSymbol: dot at the end yields empty string", () => {
  // Defensive: a malformed symbol like "AAPL." should not match any suffix
  // — empty trailing suffix is meaningless.
  assert.equal(venueLabelFromSymbol("AAPL."), "");
});

test("venueLabelFromSymbol: trims whitespace before parsing", () => {
  // Defensive: a symbol coming through serde could carry leading/trailing
  // whitespace from a CSV column. Trim before parsing.
  assert.equal(venueLabelFromSymbol("  STMPA.PA  "), "Paris");
});

// ── renderVenueHint ─────────────────────────────────────────────

test("renderVenueHint: surfaces 'symbol · venue' when resolved differs from ticker", () => {
  // Canonical case — French PEA holding STMPA whose ISIN resolves to STMPA.PA
  // should render "STMPA.PA · Paris" in the line modal.
  const html = renderVenueHint("STMPA.PA", "STMPA");
  assert.ok(html.includes("STMPA.PA"), `expected canonical symbol in HTML:\n${html}`);
  assert.ok(html.includes("Paris"), `expected venue label in HTML:\n${html}`);
  assert.ok(html.includes("collection-venue-hint"), "expected CSS hook class");
});

test("renderVenueHint: shows just the canonical when resolved differs and venue unknown", () => {
  // Edge case — a new Yahoo suffix we haven't mapped yet should still
  // surface the canonical symbol (it carries useful info), just without
  // a city tail.
  const html = renderVenueHint("FOO.XX", "FOO");
  assert.ok(html.includes("FOO.XX"));
  assert.ok(!html.includes(" · "), `unknown suffix must not render trailing dot:\n${html}`);
});

test("renderVenueHint: empty string when resolved equals ticker (case-insensitive)", () => {
  // No useful extra info to show — preserves the legacy modal layout
  // byte-for-byte (snapshot UI contract).
  assert.equal(renderVenueHint("AAPL", "AAPL"), "");
  assert.equal(renderVenueHint("aapl", "AAPL"), "");
  assert.equal(renderVenueHint("AAPL", "aapl"), "");
});

test("renderVenueHint: empty string when resolvedSymbol is missing/null/blank", () => {
  // Legacy rows (older server, watchlist without ISIN, /api/resolve down)
  // must render nothing — modal layout stays byte-identical.
  assert.equal(renderVenueHint(null, "STMPA"), "");
  assert.equal(renderVenueHint(undefined, "STMPA"), "");
  assert.equal(renderVenueHint("", "STMPA"), "");
  assert.equal(renderVenueHint("   ", "STMPA"), "");
});

test("renderVenueHint: escapes HTML in resolved symbol", () => {
  // Defensive: if a malformed symbol somehow ends in characters that look
  // like HTML, never inject them raw — that'd break the modal and create
  // an XSS surface for any future user-typed watchlist add.
  const html = renderVenueHint("<script>.PA", "STMPA");
  assert.ok(!html.includes("<script>"), "raw <script> tag must NOT appear in output");
  assert.ok(html.includes("&lt;script&gt;"), "expected HTML-escaped form:\n" + html);
});

// ── Backward compat (snapshot UI contract) ──────────────────────

test("renderVenueHint: pre-v0.3 details (no resolvedSymbol) renders byte-identical to before", () => {
  // The v0.3 venue hint MUST degrade to an empty string for older payloads
  // so the modal HTML is unchanged. We verify the contract end-to-end by
  // comparing the concatenation `venueHint + header` against `header` alone.
  const header = `<div class="collection-source-badge">boursorama</div>`;
  const venueHint = renderVenueHint(undefined, "AAPL"); // pre-v0.3 details
  assert.equal(venueHint + header, header, "venue hint must not mutate legacy header bytes");
});
