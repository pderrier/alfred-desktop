// Live activity between narrations, clickable finished lines and the
// run-driven workspace mode (live-run-model.js, pure).
import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import {
  TOOL_LABELS,
  describeActivity,
  activityAgeLabel,
  isActivityQuiet,
  ACTIVITY_QUIET_MS,
  canOpenLineDetail,
  workspaceModeFor,
  reduceLine,
} from "../src/desktop-shell/live-run-model.js";

test("codex step labels read in French with their kind", () => {
  assert.deepEqual(describeActivity("analyzing data…"), { kind: "think", text: "analyse les données" });
  assert.deepEqual(describeActivity("writing recommendation..."), { kind: "write", text: "rédige la recommandation" });
  assert.deepEqual(describeActivity("refining analysis (step 4)…"), { kind: "think", text: "affine l'analyse (étape 4)" });
  assert.deepEqual(describeActivity("calling get_line_data…"), { kind: "tool", text: "charge les données de la ligne" });
  assert.deepEqual(describeActivity("searching: LVMH guidance 2027…"), { kind: "search", text: "recherche web : « LVMH guidance 2027 »" });
  assert.deepEqual(describeActivity("web search (2)…"), { kind: "search", text: "recherche web n° 2" });
});

test("a tool name never reaches the user, from either engine", () => {
  assert.equal(describeActivity("calling ban_deep_news…").text, "écarte une actualité hors sujet");
  assert.equal(describeActivity("tool:validate_synthesis").text, "vérifie la synthèse", "native engine label");
  for (const label of ["calling tool…", "calling some_new_tool…", "tool:some_new_tool"]) {
    assert.deepEqual(describeActivity(label), { kind: "tool", text: "poursuit son travail" });
  }
});

test("every Alfred tool has a French label", () => {
  const source = readFileSync(new URL("../src-tauri/src/mcp_server.rs", import.meta.url), "utf8");
  const start = source.indexOf("fn tool_definitions()");
  const block = source.slice(start, source.indexOf("\n}\n", start));
  const tools = [...block.matchAll(/"name": "(\w+)"/g)].map((m) => m[1]);
  assert.ok(tools.length >= 10, `tool_definitions() not found (${tools.length} tools)`);
  assert.deepEqual(tools.filter((tool) => !TOOL_LABELS[tool]), []);
});

test("native streaming labels: reasoning preview, byte counter, text tail", () => {
  assert.deepEqual(describeActivity("thinking: why the margin fell..."), { kind: "think", text: "réfléchit : « …why the margin fell »" });
  assert.deepEqual(describeActivity("writing (1.5kB)…"), { kind: "write", text: "rédige sa réponse (1,5 ko)" });
  assert.deepEqual(describeActivity("…la marge recule de 2 points"), { kind: "stream", text: "« …la marge recule de 2 points »" });
  assert.deepEqual(describeActivity("searching the web…"), { kind: "search", text: "recherche sur le web" });
});

test("MCP tool and retry labels; unknown labels shown as they are; empty is nothing", () => {
  assert.deepEqual(describeActivity("loading context…"), { kind: "step", text: "charge les données de la ligne" });
  assert.deepEqual(describeActivity("fixing: synthese_too_short"), { kind: "retry", text: "corrige sa fiche" }, "a validator code is not a sentence for the user");
  assert.deepEqual(describeActivity("retry 1/2…"), { kind: "retry", text: "nouvelle tentative 1/2" });
  assert.deepEqual(describeActivity("something new…"), { kind: "step", text: "something new" });
  assert.equal(describeActivity(""), null);
  assert.equal(describeActivity("   "), null);
  assert.equal(describeActivity(null), null);
});

test("age of the last event, and the quiet threshold", () => {
  assert.equal(activityAgeLabel(0), "à l'instant");
  assert.equal(activityAgeLabel(2999), "à l'instant");
  assert.equal(activityAgeLabel(12_400), "il y a 12 s");
  assert.equal(activityAgeLabel(65_000), "il y a 1 min 05");
  assert.equal(isActivityQuiet(null, 1_000_000), false, "no event yet is not « quiet »");
  assert.equal(isActivityQuiet(1000, 1000 + ACTIVITY_QUIET_MS - 1), false);
  assert.equal(isActivityQuiet(1000, 1000 + ACTIVITY_QUIET_MS), true);
});

test("only a finished line opens its detail during the run", () => {
  const line = (raw) => reduceLine(null, raw, { authoritative: true }).entry;
  assert.equal(canOpenLineDetail(line({ status: "done", recommendation: { signal: "CONSERVER" } })), true);
  assert.equal(canOpenLineDetail(line("done")), true, "done without a pushed summary is still openable");
  assert.equal(canOpenLineDetail(line({ status: "analyzing", progress: "writing…" })), false);
  assert.equal(canOpenLineDetail(line("waiting")), false);
  assert.equal(canOpenLineDetail(line("failed")), false, "a failed line has no recommendation");
  assert.equal(canOpenLineDetail(undefined), false);
});

test("workspace mode is decided by the run, never by a toggle", () => {
  const base = { runActive: true, liveAccount: "PEA", liveRunId: "r2", selectedAccount: "PEA", selectedRunId: "r2" };
  assert.equal(workspaceModeFor(base), "live");
  assert.equal(workspaceModeFor({ ...base, selectedRunId: null }), "live", "run id not known yet: the live run");
  assert.equal(workspaceModeFor({ ...base, liveRunId: null, selectedRunId: null }), "live");
  assert.equal(workspaceModeFor({ ...base, runActive: false }), "result", "the run ended: its result");
  assert.equal(workspaceModeFor({ ...base, selectedRunId: "r1" }), "result", "an earlier run picked from the history");
  assert.equal(workspaceModeFor({ ...base, selectedAccount: "CTO", selectedRunId: "r9" }), "result", "another account");
  assert.equal(workspaceModeFor({ ...base, liveAccount: "" }), "result");
});
