/**
 * « Résultat » view (v0.5.0): Synthèse du plan, Actions proposées (selection,
 * CSV export, e-mail draft), Positions with coverage pictograms, and the line
 * detail side panel. Data shaping is in the pure models (result-view-model,
 * orders-model, line-provenance-model, signal-view); this module builds DOM
 * and keeps the per-run UI state (selection, ignored orders, open line).
 *
 * Alfred never sends mail and never places orders: the draft is copied or
 * opened in the user's mail app; the CSV is written to the exports folder.
 */
import { escapeHtml } from "/desktop-shell/ui-display-utils.js";
import {
  signalChipHtml, signalTone, convictionLabel, countSignals, toggleSignalFilter, filterBySignal, signalFilterBarHtml,
} from "/desktop-shell/signal-view.js";
import { coverageDotsHtml, coverageIconHtml, COVERAGE_KINDS, COVERAGE_STATE_LABELS } from "/desktop-shell/line-provenance-model.js";
import { splitSynthesis, buildPlanFacts, buildBasedOnBadges, orderPositions, positionFigures, keptAnalysisMark } from "/desktop-shell/result-view-model.js";
import {
  buildOrderRows, defaultSelection, selectedRows, orderHeadline, orderAmountLine, buildOrdersEmail,
  buildMailtoUrl, buildOrdersCsv, ordersTotalsNote,
} from "/desktop-shell/orders-model.js";
import { renderLineDetail } from "/desktop-shell/line-detail-panel.js";

const $ = (id) => document.getElementById(id);

/** Per-run UI state (kept while the app runs, keyed by run id). */
const runState = new Map();
let current = { model: null, latestRun: null, runId: "", ctx: null, rows: [] };
let ordersEmail = "";
let ordersEmailLoaded = false;

function stateFor(runId, rows) {
  if (!runState.has(runId)) {
    runState.set(runId, { picked: defaultSelection(rows), skipped: {}, composing: false, note: "", body: null, subject: null, selected: null, more: false, signalFilter: null });
  }
  return runState.get(runId);
}

const isNarrow = () => window.matchMedia("(max-width: 1180px)").matches;

// ── Synthesis ────────────────────────────────────────────────────────────

function kpiHtml(f) {
  return `<div class="kpi"><span>${escapeHtml(f.label)}${f.data ? ' <span class="tag">◧</span>' : ""}</span><b class="num ${f.tone}">${escapeHtml(f.value)}</b></div>`;
}

function renderSynthesis(model, latestRun, st) {
  $("report-figs").innerHTML = buildPlanFacts(model).map(kpiHtml).join("");
  const host = $("report-synthesis");
  const parts = splitSynthesis(model.synthesisText);
  host.className = "txt";
  if (!parts.lead) {
    host.classList.add("pending");
    host.innerHTML = `<p>${escapeHtml(model.synthesisPlaceholder || "Pas encore de synthèse pour cette analyse.")}</p>`;
  } else {
    const more = st.more ? parts.more : [];
    host.innerHTML = `<p class="lead">${escapeHtml(parts.lead)}</p>${[...parts.shown, ...more].map((p) => `<p>${escapeHtml(p)}</p>`).join("")}
      <div class="synth-actions">${parts.more.length ? `<button class="btn link" type="button" data-act="more">${st.more ? "Réduire" : "Lire la suite"}</button>` : ""}
      <button class="btn link" type="button" data-act="discuss-synthesis">En discuter</button></div>`;
  }
  $("report-based").innerHTML = `S'appuie sur ${buildBasedOnBadges(model, latestRun)
    .map((b) => `<span class="b${b.ok ? "" : " miss"}"${b.hint ? ` title="${escapeHtml(b.hint)}"` : ""}>${b.ok ? "✓" : "✗"} ${escapeHtml(b.label)}</span>`).join("")}`;
}

// ── Actions + composer ───────────────────────────────────────────────────

function renderActions(st) {
  const rows = filterBySignal(current.rows, st.signalFilter);
  const host = $("actions-now");
  $("actions-note").textContent = ordersTotalsNote(current.rows);
  if (current.rows.length === 0) {
    host.innerHTML = '<p class="panel-empty">Aucun ordre proposé pour cette analyse : Alfred te conseille de ne rien changer pour l\'instant.</p>';
    $("actions-foot").innerHTML = "";
    $("orders-composer").innerHTML = "";
    return;
  }
  host.innerHTML = rows.length === 0 ? '<p class="panel-empty">Aucun ordre pour ce signal.</p>' : rows.map((r) => {
    const skipped = Boolean(st.skipped[r.id]);
    return `<label class="actrow${skipped ? " skipped" : ""}" for="pick-${escapeHtml(r.id)}">
      <span class="pick"><input type="checkbox" id="pick-${escapeHtml(r.id)}" data-pick="${escapeHtml(r.id)}" ${st.picked[r.id] && !skipped ? "checked" : ""} ${skipped ? "disabled" : ""}><span class="prio">${r.priority}</span></span>
      <div class="what"><div class="ttl"><b>${escapeHtml(r.name)}</b>${signalChipHtml(r.signal)}${r.condition ? '<span class="cond">sous condition</span>' : ""}</div>
        <p title="${escapeHtml(r.reason)}">${escapeHtml(r.reason)}</p></div>
      <div class="order"><span class="amt">${escapeHtml(orderHeadline(r))}</span><small>${escapeHtml(orderAmountLine(r))}</small>
        ${skipped ? '<small>Ignorée pour cette analyse</small><button class="btn link" type="button" data-restore="' + escapeHtml(r.id) + '">Rétablir</button>'
                  : `<button class="btn" type="button" data-skip="${escapeHtml(r.id)}">Ignorer</button>`}</div>
    </label>`;
  }).join("");
  const n = selectedRows(current.rows, st.picked, st.skipped).length;
  $("actions-foot").innerHTML = `<div class="actfoot"><span class="note">${n} ordre${n > 1 ? "s" : ""} sélectionné${n > 1 ? "s" : ""}</span>
    <span class="btns"><button class="btn" type="button" data-act="csv" ${n ? "" : "disabled"}>Exporter (CSV)</button>
    <button class="btn primary" type="button" data-act="compose" ${n ? "" : "disabled"}>${st.composing ? "Fermer le brouillon" : "Envoyer par e-mail"}</button></span></div>`;
  renderComposer(st);
}

function draftFor(st) {
  const rows = selectedRows(current.rows, st.picked, st.skipped);
  return buildOrdersEmail({ rows, account: current.model?.account || "", runDate: current.model?.lastUpdate || "" });
}

function renderComposer(st) {
  const host = $("orders-composer");
  const n = selectedRows(current.rows, st.picked, st.skipped).length;
  if (!st.composing || n === 0) {
    host.innerHTML = "";
    return;
  }
  const draft = draftFor(st);
  const subject = st.subject ?? draft.subject;
  const body = st.body ?? draft.body;
  host.innerHTML = `<div class="compose" aria-label="E-mail des ordres">
    <div class="cf"><label for="mail-to">À</label><input id="mail-to" type="email" value="${escapeHtml(ordersEmail)}" placeholder="toi@exemple.fr"></div>
    <div class="cf"><label for="mail-subj">Objet</label><input id="mail-subj" type="text" value="${escapeHtml(subject)}"></div>
    <textarea id="mail-body" rows="11" aria-label="Message">${escapeHtml(body)}</textarea>
    <div class="foot"><span class="note" id="mail-note">${escapeHtml(st.note || "Vérifie le brouillon, puis ouvre-le dans ta messagerie ou copie-le. Alfred n'envoie rien lui-même.")}</span>
      <span class="btns ctrl">${st.body !== null ? '<button class="btn link" type="button" data-act="regen">Régénérer</button>' : ""}
        <button class="btn" type="button" data-act="copy">Copier</button>
        <button class="btn primary" type="button" data-act="open-mail">Ouvrir dans ma messagerie</button></span></div>
  </div>`;
}

function setMailNote(st, text) {
  st.note = text;
  const node = $("mail-note");
  if (node) node.textContent = text;
}

async function copyDraft(st, suffix = "") {
  const text = $("mail-body")?.value || "";
  try {
    await navigator.clipboard.writeText(text);
    setMailNote(st, `Brouillon copié${suffix}`);
  } catch {
    $("mail-body")?.select();
    setMailNote(st, "Copie impossible : le texte est sélectionné, fais Ctrl+C.");
  }
}

async function openMail(st) {
  const to = $("mail-to")?.value || "";
  const { url, tooLong } = buildMailtoUrl({ to, subject: $("mail-subj")?.value || "", body: $("mail-body")?.value || "" });
  if (tooLong) {
    await copyDraft(st, " : il est trop long pour ta messagerie, colle-le dans un nouveau message.");
    return;
  }
  try {
    await current.ctx.openExternalUrl(url);
    setMailNote(st, "Brouillon ouvert dans ta messagerie : vérifie-le puis envoie-le toi-même.");
  } catch {
    await copyDraft(st, " : ta messagerie ne s'est pas ouverte, colle-le dans un nouveau message.");
  }
}

async function exportCsv(st) {
  const rows = selectedRows(current.rows, st.picked, st.skipped);
  try {
    const result = await current.ctx.exportOrdersCsv(current.model?.account || "", buildOrdersCsv(rows));
    current.ctx.showToast(`Ordres exportés : ${result?.path || result?.filename || "dossier exports"}`, "success");
  } catch (error) {
    current.ctx.showToast(`Export impossible : ${error?.message || error}`, "error");
  }
}

async function loadOrdersEmail() {
  if (ordersEmailLoaded) return;
  ordersEmailLoaded = true;
  try {
    ordersEmail = String((await current.ctx.getPreferences())?.orders_email || "");
  } catch {
    ordersEmail = "";
  }
  const input = $("mail-to");
  if (input && !input.value) input.value = ordersEmail;
}

/** Settings changed the orders address: the next draft uses it. */
export function setOrdersEmail(address) {
  ordersEmail = String(address || "");
  ordersEmailLoaded = true;
}

// ── Positions + detail ───────────────────────────────────────────────────

function renderPositions(model, st) {
  const all = orderPositions(model.recommendations || []);
  const recs = filterBySignal(all, st.signalFilter);
  const list = $("positions-list");
  $("positions-empty").classList.toggle("hidden", recs.length > 0);
  $("positions-empty").textContent = all.length ? "Aucune position avec ce signal." : "Aucune position à afficher.";
  $("positions-signal-counts").innerHTML = signalFilterBarHtml(countSignals(all), st.signalFilter);
  const alloc = $("allocation-bar");
  const items = Array.isArray(model.allocation) ? model.allocation.filter((a) => a.weight > 0) : [];
  alloc.classList.toggle("hidden", items.length === 0);
  alloc.innerHTML = items.map((a) => `<div class="${a.tone}" style="width:${a.weight.toFixed(2)}%" title="${escapeHtml(`${a.ticker} · ${a.weight.toFixed(1)} %`)}"></div>`).join("");
  let html = "";
  let watchSep = false;
  for (const rec of recs) {
    if (!watchSep && String(rec.type).toLowerCase() === "watchlist") {
      html += '<div class="prow-sep">Liste de suivi</div>';
      watchSep = true;
    }
    const fig = positionFigures(rec);
    const conv = convictionLabel(rec.conviction);
    const kept = keptAnalysisMark(rec);
    html += `<button class="prow tone-${signalTone(rec.signal)}" type="button" role="option" data-ticker="${escapeHtml(rec.ticker)}" aria-selected="${rec.ticker === st.selected}">
      <div class="nm"><b>${escapeHtml(rec.ticker)}</b><div>${escapeHtml(rec.name || "")}</div></div>
      <div class="val">${escapeHtml(fig.value)}<small class="${fig.tone}">${escapeHtml(fig.pv)}</small></div>
      ${coverageDotsHtml(rec.lineProvenance)}
      <div class="sigcell">${signalChipHtml(rec.signal) || '<span class="chip quiet">Non analysée</span>'}${conv ? `<span class="conv">conviction ${escapeHtml(conv)}</span>` : ""}${kept ? `<span class="conv kept">${escapeHtml(kept)}</span>` : ""}</div>
    </button>`;
  }
  list.innerHTML = html;
  $("positions-legend").innerHTML = COVERAGE_KINDS.map((k) => `<span>${coverageIconHtml({ kind: k.kind, state: "ok", tooltip: k.label }, "sm")}${escapeHtml(k.label)}</span>`).join("")
    + "<span>·</span>" + ["ok", "part", "ko"].map((s) => `<span>${coverageIconHtml({ kind: "news", state: s, tooltip: COVERAGE_STATE_LABELS[s] }, "sm")}${COVERAGE_STATE_LABELS[s]}</span>`).join("");
}

function renderDetail(st) {
  const grid = $("positions-grid");
  const recs = current.model?.recommendations || [];
  const rec = recs.find((r) => r.ticker === st.selected) || null;
  grid.classList.toggle("detail-open", Boolean(rec) && isNarrow());
  $("line-detail").classList.toggle("hidden", !rec && isNarrow());
  const row = current.rows.find((r) => r.ticker === rec?.ticker);
  renderLineDetail($("line-detail"), rec, {
    account: current.model?.account || "",
    order: row && !st.skipped[row.id] ? { inList: Boolean(st.picked[row.id]) } : null,
    onToggleOrder: () => {
      st.picked[row.id] = !st.picked[row.id];
      st.body = null;
      st.subject = null;
      renderActions(st);
      renderDetail(st);
    },
    onBack: () => {
      st.selected = null;
      renderPositionsAndDetail(st);
      $("positions-panel").scrollIntoView({ block: "start" });
    },
  });
}

function renderPositionsAndDetail(st) {
  renderPositions(current.model, st);
  renderDetail(st);
}

/** Open the detail of a line (positions row, an action, an overlay trigger). */
export function selectLine(ticker) {
  const st = runState.get(current.runId);
  if (!st || !current.model) return false;
  const upper = String(ticker || "").toUpperCase();
  if (!(current.model.recommendations || []).some((r) => r.ticker === upper)) return false;
  st.selected = upper;
  renderPositionsAndDetail(st);
  $("line-detail").scrollIntoView({ block: "nearest" });
  return true;
}

// ── Events (bound once) ──────────────────────────────────────────────────

let bound = false;
function bindEvents() {
  if (bound) return;
  bound = true;
  const st = () => runState.get(current.runId);
  $("report-synthesis-card").addEventListener("click", (e) => {
    const act = e.target.closest("[data-act]")?.dataset.act;
    if (act === "more") { st().more = !st().more; renderSynthesis(current.model, current.latestRun, st()); }
    if (act === "discuss-synthesis") current.ctx.onDiscussSynthesis?.();
  });
  $("actions-panel").addEventListener("click", (e) => {
    const s = st();
    const skip = e.target.closest("[data-skip]");
    const restore = e.target.closest("[data-restore]");
    if (skip || restore) {
      e.preventDefault();
      const id = (skip || restore).dataset.skip || (skip || restore).dataset.restore;
      s.skipped[id] = Boolean(skip);
      if (skip) s.picked[id] = false;
      s.body = null; s.subject = null;
      renderActions(s);
      renderDetail(s);
      return;
    }
    const act = e.target.closest("[data-act]")?.dataset.act;
    if (!act) return;
    if (act === "compose") { s.composing = !s.composing; s.note = ""; renderActions(s); loadOrdersEmail(); }
    else if (act === "csv") exportCsv(s);
    else if (act === "copy") copyDraft(s, ".");
    else if (act === "open-mail") openMail(s);
    else if (act === "regen") { s.body = null; s.subject = null; renderComposer(s); }
  });
  $("actions-panel").addEventListener("change", (e) => {
    const s = st();
    const pick = e.target.closest("[data-pick]");
    if (pick) {
      s.picked[pick.dataset.pick] = pick.checked;
      s.body = null; s.subject = null;
      renderActions(s);
      renderDetail(s);
      return;
    }
    if (e.target.id === "mail-to" && e.target.value.trim() !== ordersEmail) {
      ordersEmail = e.target.value.trim();
      current.ctx.savePreferences({ orders_email: ordersEmail }).catch(() => {});
    }
  });
  $("actions-panel").addEventListener("input", (e) => {
    const s = st();
    if (e.target.id === "mail-body") {
      const fresh = s.body === null;
      s.body = e.target.value;
      if (fresh) renderComposerFooter(s);
    }
    if (e.target.id === "mail-subj") s.subject = e.target.value;
  });
  $("positions-signal-counts").addEventListener("click", (e) => {
    const chip = e.target.closest("[data-sigfilter]");
    if (!chip) return;
    const s = st();
    s.signalFilter = toggleSignalFilter(s.signalFilter, chip.dataset.sigfilter);
    // The detail follows the filtered list: a hidden line is not left open.
    const shown = filterBySignal(orderPositions(current.model?.recommendations || []), s.signalFilter);
    if (!shown.some((r) => r.ticker === s.selected)) s.selected = !isNarrow() && shown.length ? shown[0].ticker : null;
    renderActions(s);
    renderPositionsAndDetail(s);
  });
  $("positions-list").addEventListener("click", (e) => {
    const row = e.target.closest("[data-ticker]");
    if (!row) return;
    const s = st();
    s.selected = row.dataset.ticker;
    renderPositionsAndDetail(s);
    if (isNarrow()) $("line-detail").scrollIntoView({ block: "start" });
  });
  $("report-export-md")?.addEventListener("click", () => current.ctx.exportMarkdown?.());
  window.matchMedia("(max-width: 1180px)").addEventListener("change", () => {
    if (current.model) renderDetail(st());
  });
}

/** After the user starts editing the body, offer « Régénérer » without re-rendering the textarea. */
function renderComposerFooter() {
  const btns = document.querySelector("#orders-composer .foot .btns");
  if (btns && !btns.querySelector('[data-act="regen"]')) {
    btns.insertAdjacentHTML("afterbegin", '<button class="btn link" type="button" data-act="regen">Régénérer</button>');
  }
}

// ── Public API ───────────────────────────────────────────────────────────

/**
 * Render the result of a run.
 * @param {object} model report view model (report-view-model.js)
 * @param {object|null} latestRun raw run state
 * @param {object} ctx { openExternalUrl, exportOrdersCsv, exportMarkdown, getPreferences,
 *   savePreferences, showToast, onDiscussSynthesis }
 */
export function renderResultView(model, latestRun, ctx) {
  const runId = String(latestRun?.run_id || model?.account || "run");
  const rows = buildOrderRows(model.actionsNow, model.recommendations);
  current = { model, latestRun, runId, ctx, rows };
  const st = stateFor(runId, rows);
  const recs = model.recommendations || [];
  if (st.selected && !recs.some((r) => r.ticker === st.selected)) st.selected = null;
  if (!st.selected && !isNarrow() && recs.length) st.selected = orderPositions(recs)[0].ticker;
  bindEvents();
  renderSynthesis(model, latestRun, st);
  renderActions(st);
  renderPositionsAndDetail(st);
  const cost = $("report-cost");
  cost.textContent = model.tokenUsage ? `${model.tokenUsage.costLabel} — ${model.tokenUsage.tokensLabel}${model.tokenUsage.model ? ` (${model.tokenUsage.model})` : ""}` : "";
  cost.classList.toggle("hidden", !model.tokenUsage);
  $("report-export-md").classList.toggle("hidden", !model.synthesisText);
  renderExtras(model);
  if (st.composing) loadOrdersEmail();
}

function renderExtras(model) {
  const host = $("report-extras");
  host.querySelectorAll("[data-extra]").forEach((n) => n.remove());
  const panel = (title, body) => `<section class="panel" data-extra><div class="panel-h"><h3>${escapeHtml(title)}</h3><span class="src a"><i>✦</i>Analyse IA</span></div><p>${escapeHtml(body)}</p></section>`;
  if (model.nextAnalysis) host.insertAdjacentHTML("beforeend", panel("Prochaine analyse", model.nextAnalysis));
  if (model.watchlistSummary) host.insertAdjacentHTML("beforeend", panel("Liste de suivi", model.watchlistSummary));
}

/** Pending state while a run is going (or before the first result). */
export function resetResultView(message = "Le résultat apparaîtra ici à la fin de l'analyse.") {
  $("report-notices").innerHTML = "";
  $("report-figs").innerHTML = "";
  $("report-cash-link").textContent = "";
  const synth = $("report-synthesis");
  synth.className = "txt pending";
  synth.innerHTML = `<p>${escapeHtml(message)}</p>`;
  $("report-based").innerHTML = "";
  $("actions-note").textContent = "";
  $("actions-now").innerHTML = '<p class="panel-empty">Les actions seront proposées après la synthèse du plan.</p>';
  $("actions-foot").innerHTML = "";
  $("orders-composer").innerHTML = "";
  $("positions-list").innerHTML = "";
  $("positions-signal-counts").innerHTML = "";
  $("positions-legend").innerHTML = "";
  $("allocation-bar").classList.add("hidden");
  $("positions-empty").classList.add("hidden");
  $("line-detail").innerHTML = "";
  $("report-extras").querySelectorAll("[data-extra]").forEach((n) => n.remove());
  const diff = $("run-diff-container");
  diff.innerHTML = "";
  diff.classList.add("hidden");
  $("theme-concentration-card")?.remove();
  $("report-cost").classList.add("hidden");
  $("report-export-md").classList.add("hidden");
  current = { model: null, latestRun: null, runId: "", ctx: current.ctx, rows: [] };
}

/** Replace the synthesis text with a status line (retry in progress, failure). */
export function showSynthesisStatus(text, tone = "pending") {
  const synth = $("report-synthesis");
  synth.className = `txt ${tone}`;
  synth.innerHTML = `<p>${escapeHtml(text)}</p>`;
}
