#!/usr/bin/env node
// Headless render check of the desktop shell's main screens, from the
// fictional fixture test/fixtures/ui-run-fixture.json — no model call, no
// analysis, no network: every Tauri command is answered by a local mock.
//
// Usage:
//   PLAYWRIGHT_CORE=/path/to/node_modules/playwright-core \
//   CHROME=~/.cache/ms-playwright/chromium-<rev>/chrome-linux/chrome \
//   node scripts/ui-render-check.mjs <screenshots-dir>
//
// Exit 1 when a screen fails to render (JS error, missing content).

import http from "node:http";
import { readFileSync, existsSync, mkdirSync } from "node:fs";
import { join, extname, dirname, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const SRC = join(ROOT, "src");
const OUT = resolve(process.argv[2] || "ui-shots");
const FIXTURE = JSON.parse(readFileSync(join(ROOT, "test/fixtures/ui-run-fixture.json"), "utf8"));
const { chromium } = await import(process.env.PLAYWRIGHT_CORE ? pathToFileURL(join(process.env.PLAYWRIGHT_CORE, "index.mjs")).href : "playwright-core");

const TYPES = { ".html": "text/html", ".js": "text/javascript", ".css": "text/css", ".png": "image/png", ".woff2": "font/woff2", ".svg": "image/svg+xml", ".json": "application/json" };
const server = http.createServer((req, res) => {
  const path = join(SRC, decodeURIComponent(new URL(req.url, "http://x").pathname));
  if (!path.startsWith(SRC) || !existsSync(path)) { res.writeHead(404); res.end(); return; }
  res.writeHead(200, { "content-type": TYPES[extname(path)] || "application/octet-stream" });
  res.end(readFileSync(path));
});
await new Promise((r) => server.listen(0, "127.0.0.1", r));
const base = `http://127.0.0.1:${server.address().port}`;

/** In-page Tauri mock (serialised into the page). */
function installMock(fixture) {
  const envelope = (action, result) => ({ ok: true, action, result });
  const snapshot = {
    runs: fixture.runs,
    latest_run: fixture.run,
    latest_run_summary: { run_id: fixture.run.run_id, status: "completed", account: fixture.account },
    latest_finary_snapshot: { accounts: fixture.accounts, saved_at: fixture.run.updated_at },
    report_history: [],
    audit_events: [],
  };
  const scorecard = {
    overall_accuracy_pct: 67, scored_count: 3, correct_count: 2, trend: "stable",
    signals: [
      { date: "2026-05-27", signal: "CONSERVER", accuracy: "correct", price_at_signal: 10, return_pct: 4.2 },
      { date: "2026-07-22", signal: "CONSERVER", accuracy: "pending", pending_days_remaining: 5, price_at_signal: 11 },
    ],
  };
  const prefs = { legal_consent: { version: 99 }, orders_email: "toi@exemple.fr", alfred_suggestions_enabled: false };
  window.__mockCalls = [];
  window.__mockEvents = {};
  const handlers = {
    dashboard_snapshot_local: () => envelope("dashboard_snapshot_local", { snapshot }),
    run_by_id_local: () => envelope("run_by_id_local", { run: fixture.run }),
    runtime_settings_local: () => envelope("runtime_settings_local", { settings: { values: { line_analysis_concurrency: 2 }, definitions: {} } }),
    get_user_preferences_local: () => prefs,
    save_user_preferences_local: () => ({ ok: true }),
    account_positions_local: () => ({ positions: fixture.run.portfolio.positions }),
    get_signal_scorecard_local: () => scorecard,
    get_run_diff_local: () => ({ has_previous: false }),
    get_stale_positions_local: () => ({ stale_count: 0 }),
    export_orders_csv_local: () => ({ ok: true, path: "exports/alfred-ordres.csv" }),
  };
  window.__TAURI__ = {
    core: {
      invoke: async (cmd, args) => {
        window.__mockCalls.push([cmd, args]);
        if (handlers[cmd]) return handlers[cmd](args);
        return envelope(cmd, {});
      },
    },
    event: { listen: async (name, cb) => { window.__mockEvents[name] = cb; return () => {}; } },
    app: { getVersion: async () => "0.5.0-render-check" },
    window: { getCurrentWindow: () => ({ minimize() {}, toggleMaximize() {}, close() {} }) },
  };
}

const browser = await chromium.launch({ executablePath: process.env.CHROME || undefined });
mkdirSync(OUT, { recursive: true });
const failures = [];

async function openApp(theme, width, height) {
  const page = await browser.newPage({ viewport: { width, height } });
  const errors = [];
  page.on("pageerror", (e) => errors.push(String(e?.stack || e?.message || e).split("\n").slice(0, 3).join(" ")));
  await page.addInitScript(installMock, FIXTURE);
  await page.goto(`${base}/desktop-shell/index.html`);
  await page.waitForTimeout(800);
  await page.evaluate((t) => {
    document.getElementById("splash-screen")?.remove();
    document.querySelectorAll(".legal-consent-overlay, #legal-consent-modal, .alfred-overlay").forEach((n) => n.remove());
    document.documentElement.setAttribute("data-theme", t);
  }, theme);
  await page.waitForSelector(`[data-account="${FIXTURE.account}"]`, { timeout: 10_000 });
  return { page, errors };
}

async function shot(page, name) {
  await page.waitForTimeout(250);
  await page.screenshot({ path: join(OUT, `${name}.png`), fullPage: false });
  console.log("shot", name);
}

async function check(page, errors, name, selector) {
  const ok = await page.locator(selector).count();
  if (!ok) failures.push(`${name}: missing ${selector}`);
  if (errors.length) failures.push(`${name}: page errors ${errors.join(" | ")}`);
}

for (const theme of ["light", "dark"]) {
  const { page, errors } = await openApp(theme, 1440, 1000);
  // Home, then the settings panel (pre-0.5 surfaces re-skinned on the tokens).
  await shot(page, `00-home-${theme}`);
  await page.click("#gear-btn");
  await shot(page, `08-settings-${theme}`);
  await page.click("#gear-close-btn");
  // Result view of the account.
  await page.click(`[data-account="${FIXTURE.account}"]`);
  await page.waitForSelector("#positions-list .prow");
  await check(page, errors, `result-${theme}`, "#actions-now .actrow");
  await shot(page, `01-result-${theme}`);
  await page.locator("#positions-panel").scrollIntoViewIfNeeded();
  await shot(page, `02-positions-detail-${theme}`);
  if (theme === "light") {
    for (const [tab, label] of [["analysis", "analyse"], ["facts", "donnees"], ["hist", "historique"]]) {
      await page.click(`#line-detail [data-tab="${tab}"]`);
      await page.waitForTimeout(150);
      await page.locator("#line-detail").screenshot({ path: join(OUT, `03-detail-${label}.png`) });
      console.log("shot", `03-detail-${label}`);
    }
    await page.click('#line-detail [data-tab="synth"]');
    // Orders e-mail composer.
    await page.evaluate(() => window.scrollTo(0, 0));
    await page.click('#actions-panel [data-act="compose"]');
    await page.waitForSelector("#mail-body");
    const body = await page.inputValue("#mail-body");
    if (!/Ces propositions sont générées par une IA/.test(body)) failures.push("composer: disclaimer missing");
    if ((await page.inputValue("#mail-to")) !== "toi@exemple.fr") failures.push("composer: orders_email not prefilled");
    await page.locator("#actions-panel").screenshot({ path: join(OUT, "04-actions-composer.png") });
    console.log("shot", "04-actions-composer");
  }
  // Live view: drive the live module with a simulated run (no analysis).
  await page.evaluate(async (fixture) => {
    const shell = await import("/desktop-shell/shell-layout.js");
    const tickers = fixture.run.portfolio.positions.map((p) => p.ticker).concat(["LMD"]);
    shell.setActiveRunState(true);
    shell.startLiveRun({ account: fixture.account, positions: fixture.run.portfolio.positions, parallelism: 2 });
    shell.setLiveRunActiveId("live-run");
    shell.setLiveRunIdentity({ runId: "live-run" });
    shell.showRunView({ starting: true, account: fixture.account });
    shell.updateLiveStage("enriching_market", { collection_progress: { completed: 11, total: 11 } });
    const status = Object.fromEntries(tickers.map((t, i) => [t, i < 6 ? "waiting" : i < 8 ? { status: "collecting" } : { status: "waiting" }]));
    shell.renderLivePositions(status);
    const recs = fixture.run.composed_payload.recommandations;
    tickers.slice(0, 6).forEach((t, i) => {
      shell.updateSingleLineProgress(t, { status: "analyzing", progress: "loading context…" });
      if (i === 3) shell.updateSingleLineProgress(t, { status: "repairing", progress: "fixing: synthese_too_short" });
      const rec = recs.find((r) => r.ticker === t);
      shell.updateSingleLineProgress(t, { status: "done", recommendation: { signal: rec.signal, conviction: rec.conviction } });
    });
    shell.updateSingleLineProgress(tickers[6], { status: "analyzing", progress: "writing recommendation…" });
    shell.updateSingleLineProgress(tickers[7], { status: "analyzing", progress: "web search (1)…" });
    shell.addNarration("Les lignes de croissance avancent : deux prises de bénéfices partielles se dessinent, sans toucher au cœur des positions.");
    shell.renderSidebar({ snapshot: { runs: fixture.runs.map((r, i) => (i === 0 ? r : r)).concat([{ run_id: "live-run", account: fixture.account, status: "running", updated_at: "2026-12-21T09:40:00.000Z" }]), latest_finary_snapshot: { accounts: fixture.accounts } } });
  }, FIXTURE);
  await page.waitForTimeout(300);
  await check(page, errors, `live-${theme}`, "#live-lines .ln.st-done");
  await shot(page, `05-live-${theme}`);
  if (theme === "light") {
    await page.evaluate(async () => {
      const shell = await import("/desktop-shell/shell-layout.js");
      shell.setActiveRunState(false);
      shell.endLiveRun("completed");
    });
    await shot(page, "06-live-ended");
  }
  await page.close();
}

// Narrow window: the line detail becomes a full view with « ← Positions ».
{
  const { page, errors } = await openApp("light", 1100, 900);
  await page.click(`[data-account="${FIXTURE.account}"]`);
  await page.waitForSelector("#positions-list .prow");
  await page.click('#positions-list .prow[data-ticker="ALP"]');
  await page.waitForTimeout(200);
  await check(page, errors, "narrow", "#line-detail .det-back");
  await shot(page, "07-narrow-detail");
  await page.close();
}

await browser.close();
server.close();
if (failures.length) {
  console.error("RENDER CHECK FAILED:\n" + failures.join("\n"));
  process.exit(1);
}
console.log("render check ok →", OUT);
