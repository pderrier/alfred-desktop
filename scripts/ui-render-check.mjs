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
    get_discussion_memory_local: () => ({ note: "", date: "", reworded: false, themes: [], full_analysis_requested: false }),
    request_full_analysis_local: (args) => ({ requested: args.requested }),
    chat_wizard_send_local: () => ({ response: "Tu détiens 40 titres Epsilon, un peu au-dessus de ton prix de revient. Rien de neuf depuis mon analyse du 5 décembre : je garderais la ligne, et j'attendrais les résultats de février avant d'en racheter." }),
    export_orders_csv_local: () => ({ ok: true, path: "exports/alfred-ordres.csv" }),
  };
  if (fixture.usageLimit) {
    // Codex connected on a ChatGPT plan whose usage limit is reached.
    Object.assign(handlers, {
      codex_session_status_local: () => envelope("codex_session_status_local", { status: "connected", logged_in: true, models_available: 3 }),
      codex_auth_mode_local: () => envelope("codex_auth_mode_local", { mode: "chatgpt" }),
      llm_usage_status_local: () => envelope("llm_usage_status_local", fixture.usageLimit),
      check_api_auth_local: () => ({ status: "healthy", ok: true, services: [] }),
      stack_health_local: () => envelope("stack_health_local", { status: "healthy", ok: true, services: [] }),
      // The bridge accepts this command's envelope only under its action name.
      runtime_settings_local: () => envelope("runtime:settings-local", {
        settings: { values: { line_analysis_concurrency: 2, llm_backend: "codex", openai_api_key: fixture.usageLimit.savedKey }, definitions: {} },
      }),
    });
  }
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

async function openApp(theme, width, height, fixture = FIXTURE) {
  const page = await browser.newPage({ viewport: { width, height } });
  const errors = [];
  page.on("pageerror", (e) => errors.push(String(e?.stack || e?.message || e).split("\n").slice(0, 3).join(" ")));
  await page.addInitScript(installMock, fixture);
  await page.goto(`${base}/desktop-shell/index.html`);
  await page.waitForTimeout(800);
  await page.evaluate((t) => {
    document.getElementById("splash-screen")?.remove();
    document.querySelectorAll(".legal-consent-overlay, #legal-consent-modal, .alfred-overlay").forEach((n) => n.remove());
    document.documentElement.setAttribute("data-theme", t);
  }, theme);
  await page.waitForSelector(`[data-account="${FIXTURE.account}"]`, { timeout: 10_000 }).catch((e) => { throw new Error(`${e.message}\n${errors.join("\n")}`); });
  return { page, errors };
}

async function shot(page, name) {
  await page.waitForTimeout(250);
  await page.screenshot({ path: join(OUT, `${name}.png`), fullPage: false });
  console.log("shot", name);
}

/** Screens of the lines whose card or figures need a word of explanation. */
async function lineScreens(page, errors, tag) {
  const detail = page.locator("#line-detail");
  const open = async (ticker) => {
    if (await page.locator("#line-detail .det-back").isVisible()) await page.click("#line-detail .det-back");
    await page.click(`#positions-list .prow[data-ticker="${ticker}"]`);
    await page.waitForTimeout(150);
  };
  const expectText = async (name, pattern) => {
    const text = (await detail.textContent()).replace(/\s+/g, " ");
    if (!pattern.test(text)) failures.push(`${name}-${tag}: ${pattern} not in the detail`);
  };
  // A card kept after a light check, in the list and in the detail.
  if (!/analyse du 5 déc\./.test(await page.textContent('#positions-list .prow[data-ticker="EPS"]'))) failures.push(`kept-${tag}: no mark in the list`);
  await open("EPS");
  await expectText("kept", /Analyse complète du 5 décembre.*vérifiée le 14 décembre.*Alfred a gardé son analyse/);
  await shot(page, `14-kept-line-${tag}`);
  await page.click('#line-detail [data-act="full-analysis"]');
  await page.waitForSelector('#line-detail [data-act="full-analysis"][aria-pressed="true"]');
  await shot(page, `14b-kept-line-asked-${tag}`);
  // Every control of the card stays inside it.
  {
    const card = await page.locator("#line-detail .reco").boundingBox();
    for (const button of await page.locator("#line-detail .reco .act button").all()) {
      const box = await button.boundingBox();
      if (box.x < card.x || box.x + box.width > card.x + card.width) failures.push(`kept-${tag}: « ${await button.textContent()} » sticks out of the card`);
    }
  }
  // Finary's price far from the market price.
  await open("KPC");
  await expectText("price-gap", /Écart de cours à vérifier/);
  await shot(page, `15-price-gap-${tag}`);
  await page.click('#line-detail [data-tab="facts"]');
  await expectText("price-gap-facts", /mais le marché la cote/);
  await shot(page, `15b-price-gap-data-${tag}`);
  await page.click('#line-detail [data-tab="synth"]');
  // Purchase price unknown: no invented gain.
  await open("THR");
  await shot(page, `16-unknown-cost-${tag}`);
  // A discussion, with an answer.
  await open("EPS");
  await page.click('#line-detail .reco [data-act="discuss"]');
  await page.fill(".cw-input", "Je dois en racheter ?");
  await page.keyboard.press("Enter");
  await page.waitForFunction(() => /je garderais la ligne/.test(document.querySelector(".modal-overlay:has(.cw-input)")?.textContent || ""));
  await shot(page, `18-discussion-${tag}`);
  await page.click(".cw-close-btn");
  // Something was said: closing offers to keep it.
  await page.waitForSelector(".stm-confirm-btn");
  await page.waitForTimeout(300);
  await shot(page, `18b-discussion-save-${tag}`);
  await page.click(".stm-cancel-btn.ghost-btn");
  await check(page, errors, `lines-${tag}`, "#line-detail .reco");
}

/** The launch window, on a connected engine. */
async function launchWindow(theme, width, height, tag) {
  const usageLimit = { state: "ok", engine: "codex", credential: "chatgpt", resets_at_ms: null, reason: null, savedKey: "" };
  const { page, errors } = await openApp(theme, width, height, { ...FIXTURE, usageLimit });
  await page.click("#cmd-run-analysis");
  await page.waitForSelector("#run-wizard:not(.hidden)");
  if (!/puis synthèse/.test(await page.textContent("#wizard-analysis-mode-help"))) failures.push(`launch-window-${tag}: no help for the default analysis type`);
  await page.check("#wizard-force-full");
  await shot(page, `17-launch-window-${tag}`);
  // Asked for one run: the box is empty again at the next opening.
  await page.click("#wizard-close-btn");
  await page.click("#cmd-run-analysis");
  if (await page.isChecked("#wizard-force-full")) failures.push(`launch-window-${tag}: the full-analysis box stayed ticked`);
  await page.selectOption("#wizard-analysis-mode", "refresh_synthesis");
  await shot(page, `17b-launch-window-refresh-${tag}`);
  await check(page, errors, `launch-window-${tag}`, "#wizard-force-full");
  await page.close();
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
  // Signal counts filter the positions and the actions.
  {
    const first = page.locator("#positions-signal-counts [data-sigfilter]:not([data-sigfilter=''])").first();
    const key = await first.getAttribute("data-sigfilter");
    const before = await page.locator("#positions-list .prow").count();
    await first.click();
    const after = await page.locator("#positions-list .prow").count();
    if (!(after > 0 && after <= before)) failures.push(`signal filter (${theme}): ${before} → ${after}`);
    if ((await first.getAttribute("aria-pressed")) !== "true") failures.push(`signal filter (${theme}): ${key} not pressed`);
    await shot(page, `01b-result-filtered-${theme}`);
    await page.click("#positions-signal-counts [data-sigfilter='']");
    if ((await page.locator("#positions-list .prow").count()) !== before) failures.push(`signal filter (${theme}): not cleared`);
  }
  await page.locator("#positions-panel").scrollIntoViewIfNeeded();
  await shot(page, `02-positions-detail-${theme}`);
  await lineScreens(page, errors, theme);
  await page.locator('#positions-list .prow').first().click();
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
  // 10 positions + 1 watchlist line (LMD): every indicator shows the counts of
  // the one run progress model (pushed by Rust as alfred://run-progress).
  const liveLines = { total: 11, positions: 10, watchlist: 1, waiting: 3, collecting: 0, analyzing: 2, finished: 6, failed: 0, checked: 2 };
  await page.evaluate(async ({ fixture, liveLines }) => {
    const shell = await import("/desktop-shell/shell-layout.js");
    const tickers = fixture.run.portfolio.positions.map((p) => p.ticker).concat(["LMD"]);
    shell.setActiveRunState(true);
    shell.startLiveRun({ account: fixture.account, positions: fixture.run.portfolio.positions, parallelism: 2 });
    shell.setLiveRunActiveId("live-run");
    shell.setLiveRunIdentity({ runId: "live-run" });
    shell.showRunView({ starting: true, account: fixture.account });
    const status = Object.fromEntries(tickers.map((t, i) => [t, i < 6 ? "waiting" : i < 8 ? { status: "collecting" } : { status: "waiting" }]));
    shell.renderLivePositions(status);
    const recs = fixture.run.composed_payload.recommandations;
    tickers.slice(0, 6).forEach((t, i) => {
      shell.updateSingleLineProgress(t, { status: "analyzing", progress: "loading context…" });
      if (i === 3) shell.updateSingleLineProgress(t, { status: "repairing", progress: "fixing: synthese_too_short" });
      const rec = recs.find((r) => r.ticker === t);
      shell.updateSingleLineProgress(t, { status: "done", checked: i === 2 || i === 4, recommendation: { signal: rec.signal, conviction: rec.conviction } });
    });
    shell.updateSingleLineProgress(tickers[6], { status: "analyzing", progress: "writing recommendation…" });
    shell.updateSingleLineProgress(tickers[7], { status: "analyzing", progress: "web search (1)…" });
    shell.applyRunProgress({ run_id: "live-run", seq: 4, stage: "lines", reprise_lines: null, lines: liveLines });
    // An older poll answer arrives late: it never rolls the view back.
    shell.applyRunProgress({ run_id: "live-run", seq: 2, stage: "collect", reprise_lines: null, lines: { ...liveLines, finished: 1 } });
    // Live activity between narrations (alfred://run-activity).
    shell.noteLiveActivity(tickers[7], "searching: résultats trimestriels marge…");
    shell.noteLiveActivity(tickers[6], "…la marge opérationnelle recule de deux points sur le semestre");
    shell.addNarration("Les lignes de croissance avancent : deux prises de bénéfices partielles se dessinent, sans toucher au cœur des positions.");
    shell.renderSidebar({ snapshot: { runs: fixture.runs.concat([{ run_id: "live-run", account: fixture.account, status: "running", updated_at: "2026-12-21T09:40:00.000Z" }]), latest_finary_snapshot: { accounts: fixture.accounts } } });
  }, { fixture: FIXTURE, liveLines });
  await page.waitForTimeout(300);
  await check(page, errors, `live-${theme}`, "#live-lines .ln.st-done");
  await check(page, errors, `live-activity-${theme}`, "#live-activity:not(.hidden) [data-what]");
  if (!/marge opérationnelle/.test(await page.textContent("#live-activity"))) failures.push(`live-activity-${theme}: streamed text missing`);
  if (!/recherche web/.test(await page.textContent("#live-lines"))) failures.push(`live-activity-${theme}: line activity missing`);
  if (await page.locator("#ws-seg, #ws-tab-live, #live-see-result").count()) failures.push(`live-${theme}: view toggle still present`);
  // One stage, one count everywhere.
  {
    const expect = {
      "#live-count": "6/11 lignes (10 positions + 1 watchlist) · 2 vérifiées",
      "#live-stages .stg.cur .t": "✦ Analyse des lignes 6/11",
      "#live-filters [data-f='all']": "Toutes · 11",
      "#sidebar-accounts [data-live-text]": "Analyse en cours · 6/11",
    };
    for (const [selector, text] of Object.entries(expect)) {
      const got = (await page.locator(selector).first().textContent().catch(() => "")).replace(/\s+/g, " ").trim();
      if (got !== text) failures.push(`live-${theme}: ${selector} « ${got} » ≠ « ${text} »`);
    }
    if ((await page.locator("#live-stages .stg.cur").count()) !== 1) failures.push(`live-${theme}: not exactly one current stage`);
    // Each filter chip counts the rows it shows.
    for (const [f, rows] of [["active", ".ln.st-collect, .ln.st-analyze, .ln.st-retry"], ["done", ".ln.st-done, .ln.st-fail"], ["wait", ".ln.st-wait"]]) {
      const chip = Number((await page.textContent(`#live-filters [data-f='${f}']`)).split("·").pop());
      const shown = await page.locator(`#live-lines :is(${rows})`).count();
      if (chip !== shown) failures.push(`live-${theme}: chip ${f} ${chip} ≠ ${shown} rows`);
    }
    const bar = await page.getAttribute("#top-bar-progress-fill", "style");
    if (!/width:\s*55%/.test(bar || "")) failures.push(`live-${theme}: top bar ${bar}`);
  }
  await shot(page, `05-live-${theme}`);
  // The run-progress popups repeat the live view: none while it is on
  // screen, shown when the user is elsewhere (here: the settings over it).
  {
    const popup = await page.evaluate(async () => {
      const overlay = window.__alfredOverlay;
      overlay.setAlfredSuggestionsEnabled(true);
      overlay.notify("run-narration", { message: "Alfred avance sur les lignes de croissance." });
      const onLive = overlay.isOpen();
      document.getElementById("gear-btn").click();
      overlay.notify("run-narration", { message: "Alfred avance sur les lignes de croissance." });
      const elsewhere = overlay.isOpen();
      overlay.dismissPanel();
      document.getElementById("gear-close-btn").click();
      overlay.setAlfredSuggestionsEnabled(false);
      return { onLive, elsewhere };
    });
    if (popup.onLive) failures.push(`live-${theme}: narration popup shown over the live view`);
    if (!popup.elsewhere) failures.push(`live-${theme}: narration popup not shown with the settings open`);
  }
  // A finished line opens its detail while the run goes on.
  await page.click("#live-lines .ln.open");
  await page.waitForSelector("#live-line-modal:not(.hidden) #live-line-detail .reco", { timeout: 5000 }).catch(() => failures.push(`live-${theme}: finished line did not open its detail`));
  await shot(page, `05b-live-line-detail-${theme}`);
  await page.click("#live-line-close");
  if (theme === "light") {
    // Synthesis: a late line event never moves the stage back.
    await page.evaluate(async (liveLines) => {
      const shell = await import("/desktop-shell/shell-layout.js");
      for (const t of ["ETD", "THR", "IOA", "KPC", "LMD"]) shell.updateSingleLineProgress(t, { status: "done", recommendation: { signal: "CONSERVER", conviction: "moderee" } });
      shell.applyRunProgress({ run_id: "live-run", seq: 9, stage: "synthesis", reprise_lines: null, lines: { ...liveLines, waiting: 0, analyzing: 0, finished: 11 } });
      shell.updateSingleLineProgress("ALP", { status: "analyzing", progress: "sharing insights…" });
    }, liveLines);
    await page.waitForTimeout(150);
    const cur = (await page.locator("#live-stages .stg.cur .t").textContent()).replace(/\s+/g, " ").trim();
    if (!/^✦ Synthèse du plan en cours$/.test(cur)) failures.push(`live synthesis: current stage « ${cur} »`);
    await shot(page, "05c-live-synthesis");
    await page.evaluate(async () => {
      const shell = await import("/desktop-shell/shell-layout.js");
      shell.setActiveRunState(false);
      shell.endLiveRun("completed");
    });
    await shot(page, "06-live-ended");
  }
  await page.close();
}

// ChatGPT plan usage limit: amber « Limite d'usage atteinte » in the splash
// row, the account pill / popover and Settings; « Lancer une analyse » opens
// the limit modal (API key for this analysis / add a key) instead of the
// wizard. The reset is 19:49 local time today (or in 1 h once 19:49 passed).
for (const savedKey of ["sk-fictional-key", ""]) {
  const reset = new Date();
  reset.setHours(19, 49, 0, 0);
  if (reset.getTime() <= Date.now()) reset.setTime(Date.now() + 60 * 60 * 1000);
  const usageLimit = { state: "limited", engine: "codex", credential: "chatgpt", resets_at_ms: reset.getTime(), reason: null, savedKey };
  const tag = savedKey ? "key" : "nokey";
  const page = await browser.newPage({ viewport: { width: 1440, height: 1000 } });
  const errors = [];
  page.on("pageerror", (e) => errors.push(String(e?.stack || e?.message || e).split("\n").slice(0, 3).join(" ")));
  await page.addInitScript(installMock, { ...FIXTURE, usageLimit });
  await page.goto(`${base}/desktop-shell/index.html`);
  if (savedKey) {
    // Finary is not connected in the mock: the connect card shows both rows.
    await page.waitForSelector("#splash-row-openai.is-limited", { timeout: 15_000 });
    const row = await page.textContent("#splash-openai-status");
    if (!/^connecté · Limite d'usage atteinte · de retour (vers|demain vers) \d\d:\d\d$/.test(row)) failures.push(`splash row: ${row}`);
    if (!(await page.locator("#splash-backend-selector.hidden").count())) failures.push("splash: key input revealed while connected");
    await shot(page, "09-splash-usage-limited");
  }
  await page.evaluate(() => {
    document.getElementById("splash-screen")?.remove();
    document.querySelectorAll(".legal-consent-overlay, #legal-consent-modal, .alfred-overlay").forEach((n) => n.remove());
    document.documentElement.setAttribute("data-theme", "dark");
  });
  await page.waitForSelector("#auth-pill-openai.tone-limited", { timeout: 10_000 });
  if (savedKey) {
    await page.click("#auth-pill-openai");
    await page.waitForSelector("#auth-popover-openai-status.is-limited");
    await shot(page, "10-popover-usage-limited");
    await page.click("#auth-pill-openai");
    await page.click("#gear-btn");
    await page.waitForSelector("#settings-openai-status.status-limited");
    await shot(page, "11-settings-usage-limited");
    await page.click("#gear-close-btn");
  }
  if (await page.locator("#cmd-run-analysis[disabled]").count()) failures.push(`run button disabled while only limited (${tag})`);
  await page.click("#cmd-run-analysis");
  await page.waitForSelector('[data-testid="usage-limit-modal"]');
  const offer = (await page.textContent(".usage-limit-offer-btn")).trim();
  const expected = savedKey ? "Utiliser ma clé API pour cette analyse (facturé à l'usage)" : "Ajouter une clé API dans les réglages";
  if (offer !== expected) failures.push(`limit modal (${tag}): offer ${offer}`);
  if (!(await page.locator("#run-wizard.hidden").count())) failures.push(`limit modal (${tag}): wizard opened`);
  await shot(page, `12-run-limited-modal-${tag}`);
  if (savedKey) {
    // The explicit choice opens the wizard for this analysis, billed to the key.
    await page.click(".usage-limit-offer-btn");
    await page.waitForSelector("#run-wizard:not(.hidden)");
    const status = await page.textContent("#wizard-status");
    if (!/facturée à l'usage sur ta clé API/.test(status || "")) failures.push(`wizard status after key choice: ${status}`);
    await shot(page, "13-wizard-api-key-run");
  }
  if (errors.length) failures.push(`usage-limit (${tag}): page errors ${errors.join(" | ")}`);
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
  await lineScreens(page, errors, "narrow");
  await page.close();
}
await launchWindow("light", 1440, 1000, "light");
await launchWindow("dark", 1440, 1000, "dark");
await launchWindow("light", 1100, 900, "narrow");

await browser.close();
server.close();
if (failures.length) {
  console.error("RENDER CHECK FAILED:\n" + failures.join("\n"));
  process.exit(1);
}
console.log("render check ok →", OUT);
