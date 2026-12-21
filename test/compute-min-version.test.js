import { test } from "node:test";
import assert from "node:assert/strict";
import { computeMinVersion, versionLessThan } from "../scripts/compute-min-version.mjs";

test("explicit input wins", () => {
  assert.equal(
    computeMinVersion({ version: "0.4.19", mandatory: "false", explicit: "0.4.10", previous: { version: "0.4.18", mandatory: true } }),
    "0.4.10",
  );
});

test("mandatory release sets the floor to itself", () => {
  assert.equal(computeMinVersion({ version: "0.4.19", mandatory: "true", explicit: "", previous: null }), "0.4.19");
});

test("optional after a mandatory release without floor (0.4.17 → 0.4.18 incident)", () => {
  const previous = { version: "0.4.17", mandatory: true, min_version: null };
  assert.equal(computeMinVersion({ version: "0.4.18", mandatory: "false", explicit: "", previous }), "0.4.17");
});

test("optional after optional carries the floor forward", () => {
  const previous = { version: "0.4.18", mandatory: false, min_version: "0.4.17" };
  assert.equal(computeMinVersion({ version: "0.4.19", mandatory: "false", explicit: "", previous }), "0.4.17");
});

test("highest of previous floor and previous mandatory version", () => {
  const previous = { version: "0.4.20", mandatory: true, min_version: "0.4.17" };
  assert.equal(computeMinVersion({ version: "0.4.21", mandatory: "false", explicit: "", previous }), "0.4.20");
});

test("no previous manifest → null", () => {
  assert.equal(computeMinVersion({ version: "0.4.19", mandatory: "false", explicit: "", previous: null }), null);
});

test("floor never exceeds the published version", () => {
  const previous = { version: "0.5.0", mandatory: true, min_version: null };
  assert.equal(computeMinVersion({ version: "0.4.19", mandatory: "false", explicit: "", previous }), "0.4.19");
});

test("versionLessThan is numeric, not lexical", () => {
  assert.equal(versionLessThan("0.4.9", "0.4.17"), true);
  assert.equal(versionLessThan("0.4.17", "0.4.9"), false);
  assert.equal(versionLessThan("0.4.17", "0.4.17"), false);
});
