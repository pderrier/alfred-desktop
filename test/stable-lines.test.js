/**
 * What the user sees and controls of a line whose analysis was kept after a
 * light check (backend: services/stable_lines.rs).
 */
import test from "node:test";
import assert from "node:assert/strict";
import { register } from "node:module";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const SRC_ROOT = pathToFileURL(path.join(ROOT, "src") + "/").href;
register(
  "data:text/javascript," +
    encodeURIComponent(
      `export async function resolve(spec, ctx, next){` +
        `if(spec.startsWith("/desktop-shell/")){` +
        `return next(${JSON.stringify(SRC_ROOT)}+spec.slice(1), ctx);}` +
        `return next(spec, ctx);}`
    ),
  import.meta.url
);

const { analysisDatesHtml, fullAnalysisButtonHtml } = await import("../src/desktop-shell/line-detail-panel.js");
const { keptAnalysisMark } = await import("../src/desktop-shell/result-view-model.js");
const { buildReportViewModel, buildRunAnalysisOptions } = await import("../src/desktop-shell/report-view-model.js");

const view = (cards, positions = []) => buildReportViewModel({
  snapshot: { latest_run: { run_id: "r2", portfolio: { positions }, pending_recommandations: cards } },
}).recommendations;

test("a kept line says when it was analysed, when it was checked and why it was kept", () => {
  const [rec] = view([{
    line_id: "position:ACME", ticker: "ACME", type: "position", signal: "CONSERVER",
    analyse_complete: { date: "2026-06-01" },
    verification: { date: "2026-06-05", raison: "Cours +0,8 % depuis l'analyse complète, aucun nouvel article.", constat: "Rien <de> neuf." },
  }]);
  assert.equal(rec.fullAnalysisDate, "2026-06-01");
  assert.match(keptAnalysisMark(rec), /^analyse du 1(er)? juin$/);
  const html = analysisDatesHtml(rec);
  assert.match(html, /Analyse complète du 1.* · vérifiée le 5/);
  assert.match(html, /Alfred a gardé son analyse\. Cours \+0,8 %/);
  assert.match(html, /Rien &lt;de&gt; neuf\./);
  assert.match(fullAnalysisButtonHtml(rec), /aria-pressed="false">Demander une analyse complète</);
  assert.match(fullAnalysisButtonHtml(rec, true), /aria-pressed="true">✓ Demandée pour la prochaine analyse \(clique pour annuler\)</);
});

test("a line analysed in full in this run shows one date; an older run shows none", () => {
  const [full, old] = view([
    { line_id: "position:ACME", ticker: "ACME", signal: "CONSERVER", analyse_complete: { date: "2026-06-05" } },
    { line_id: "position:BOLT", ticker: "BOLT", signal: "CONSERVER" },
  ]);
  assert.equal(full.check, null);
  assert.equal(keptAnalysisMark(full), "", "the mark is for kept cards only");
  assert.doesNotMatch(analysisDatesHtml(full), /vérifiée|gardé/);
  assert.equal(analysisDatesHtml(old), "");
});

test("a sold line is not shown as waiting for an analysis", () => {
  const rows = view([], [
    { ticker: "ACME", type: "position", quantite: 3 },
    { ticker: "GONE", type: "position", quantite: 0, ligne_soldee: true },
    { ticker: "UNKN", type: "position", quantite: null },
  ]);
  assert.deepEqual(rows.map((r) => r.ticker), ["ACME", "UNKN"]);
});

test("the whole-run request reaches the run options, off by default", () => {
  assert.equal(buildRunAnalysisOptions({ source: "finary" }).force_full_analysis, false);
  for (const source of ["finary", "finary_cached"]) {
    assert.equal(buildRunAnalysisOptions({ source, forceFullAnalysis: true }).force_full_analysis, true);
  }
  assert.equal(buildRunAnalysisOptions({ source: "csv", csvText: "a;b", forceFullAnalysis: true }).force_full_analysis, true);
});
