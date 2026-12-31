/**
 * Line detail side panel (v0.5.0) — replaces the former position modal.
 * Header (name, ticker, account, signal), 4 KPIs, « Ce qu'Alfred te
 * propose », then tabs Synthèse / Analyse détaillée / Données / Historique
 * (line memory, previous signals, accuracy, notes & discussions).
 *
 * Pure data shaping lives in result-view-model.js / line-provenance-model.js;
 * this module only builds DOM.
 */
import { escapeHtml } from "/desktop-shell/ui-display-utils.js";
import { signalChipHtml, signalTone, convictionLabel } from "/desktop-shell/signal-view.js";
import { coveragePictograms, coverageIconHtml, describeWebSearches, EXTRA_BLOCK_LABELS, COVERAGE_STATE_LABELS } from "/desktop-shell/line-provenance-model.js";
import { buildLineKpis, buildLineFacts, previousSignals, lineActionText, unconvertedQuoteLabel, spotDivergenceText, SPOT_DIVERGENCE_LABEL } from "/desktop-shell/result-view-model.js";
import { longDate } from "/desktop-shell/orders-model.js";
import { renderVenueHint, renderSectorChip, renderWeightDeltaChip, renderSignalScorecardHtml } from "/desktop-shell/line-detail-helpers.js";
import { renderDiscussionThreadsList } from "/desktop-shell/line-modal-helpers.js";
import { openDiscussionHistoryModal, getDiscussionThreads } from "/desktop-shell/discussion-memory.js";
import { lineChatScope, openLineDiscussion, readSavedMemory } from "/desktop-shell/line-chat.js";

const TABS = [
  ["synth", "Synthèse"],
  ["analysis", "Analyse détaillée"],
  ["facts", "Données"],
  ["hist", "Historique"],
];

let activeTab = "synth";

const list = (items) => `<ul>${items.map((x) => `<li>${escapeHtml(x)}</li>`).join("")}</ul>`;
const aiBlock = (title, body) => `<div class="blk ai-txt"><h4>✦ ${escapeHtml(title)}</h4>${body}</div>`;
const dataBlock = (title, body) => `<div class="blk data-txt"><h4>◧ ${escapeHtml(title)}</h4>${body}</div>`;
const para = (text) => `<p>${escapeHtml(text)}</p>`;
const kpiHtml = (k) => `<div class="kpi"><span>${escapeHtml(k.label)}${k.data ? ' <span class="tag">◧</span>' : ""}</span><b class="num ${k.tone || ""}">${escapeHtml(k.value)}</b></div>`;

function synthPane(rec) {
  const a = rec.details?.analysis || {};
  const blocks = [];
  if (a.raisons_principales?.length) blocks.push(aiBlock("Pourquoi", list(a.raisons_principales)));
  if (a.risques?.length) blocks.push(aiBlock("Risques", list(a.risques)));
  if (a.catalyseurs?.length) blocks.push(aiBlock("Catalyseurs", list(a.catalyseurs)));
  if (rec.reanalyseAfter) {
    const when = longDate(rec.reanalyseAfter) || rec.reanalyseAfter;
    blocks.push(aiBlock(`À revoir le ${when}`, para(rec.reanalyseReason || "Prochaine analyse conseillée.")));
  }
  return blocks.length ? `<div class="cols">${blocks.join("")}</div>` : `<p class="hint">L'IA n'a pas détaillé de raisons pour cette ligne.</p>`;
}

function analysisPane(rec) {
  const a = rec.details?.analysis || {};
  const blocks = [
    ["Technique", a.analyse_technique],
    ["Fondamentaux", a.analyse_fondamentale],
    ["Sentiment", a.analyse_sentiment],
    ["Actualité", a.deep_news_summary],
  ].filter(([, text]) => text).map(([title, text]) => aiBlock(title, para(text)));
  const prov = rec.lineProvenance;
  const web = describeWebSearches(prov);
  const sources = prov?.webSearches?.sources || [];
  const sourcesHtml = sources.length
    ? `<ol class="web-sources">${sources.map((s) => `<li><a class="news-article-link" href="#" data-url="${escapeHtml(s.url)}">${escapeHtml(s.title || s.url)}</a></li>`).join("")}</ol>`
    : "";
  return (blocks.length ? blocks.join("") : `<p class="hint">Pas d'analyse détaillée pour cette ligne.</p>`)
    + (web ? `<p class="hint">${escapeHtml(web)}</p>${sourcesHtml}` : "");
}

function factsPane(rec) {
  const prov = rec.lineProvenance;
  const facts = buildLineFacts(rec, prov).map((f) => `<div class="fact${f.missing ? " miss" : ""}"><span class="k">${escapeHtml(f.label)}</span><span class="v">${escapeHtml(f.value)}</span><span class="s">${escapeHtml(f.source)}</span></div>`);
  const extra = prov?.recorded
    ? `<p class="hint">Reçus aussi par l'IA : ${Object.entries(EXTRA_BLOCK_LABELS).map(([key, label]) => `${escapeHtml(label)} (${COVERAGE_STATE_LABELS[prov.blocks[key].state]})`).join(" · ")}.</p>`
    : `<p class="hint">Le détail des données reçues par l'IA n'était pas encore enregistré lors de cette analyse.</p>`;
  const news = Array.isArray(rec.details?.news) ? rec.details.news : [];
  const newsHtml = news.length
    ? dataBlock("Articles fournis par Alfred", `<ul class="news-list">${news.slice(0, 8).map((n) => `<li><a class="news-article-link" href="#" data-url="${escapeHtml(n.url)}">${escapeHtml(n.title)}</a> <small>${escapeHtml([n.source, n.date ? longDate(n.date) || n.date : ""].filter(Boolean).join(" · "))}</small></li>`).join("")}</ul>`)
    : "";
  const issues = Array.isArray(rec.details?.enrichmentIssues) ? rec.details.enrichmentIssues : [];
  const issuesHtml = issues.length
    ? `<p class="hint">Collecte incomplète : ${issues.map((i) => escapeHtml(`${i.scope || "donnée"} (${i.message || i.error_code || "indisponible"})`)).join(" · ")}</p>`
    : "";
  const divergence = spotDivergenceText(rec.details?.position);
  const divergenceHtml = divergence ? `<p class="hint">${escapeHtml(SPOT_DIVERGENCE_LABEL)} : ${escapeHtml(divergence)}</p>` : "";
  return `${divergenceHtml}<div class="cols">${facts.join("")}</div>${extra}${newsHtml}${issuesHtml}`;
}

function histPane(rec) {
  const memory = rec.lineMemory || {};
  const parts = [];
  if (memory.memory_narrative) parts.push(dataBlock("Mémoire de la ligne", para(memory.memory_narrative)));
  const signals = previousSignals(rec);
  if (signals.length) {
    const items = signals.slice(-6).map((s) => `<li><span class="num">${escapeHtml(longDate(s.date) || s.date)}</span>${signalChipHtml(s.signal, convictionLabel(s.conviction))}</li>`);
    parts.push(`<div class="blk"><h4>Signaux précédents</h4><ul class="hist">${items.join('<li aria-hidden="true">→</li>')}</ul></div>`);
  }
  if (memory.deep_news_memory_summary) parts.push(dataBlock("Ce qu'Alfred retient de l'actualité", para(memory.deep_news_memory_summary)));
  parts.push('<div class="blk hidden" data-scorecard><h4>Justesse des signaux</h4><div data-scorecard-body></div></div>');
  parts.push(`<div class="blk"><h4>Notes et discussions</h4>
    <div data-user-note="${escapeHtml(rec.ticker || "")}"></div>
    <ul class="discussions" data-discussions></ul>
    <div class="ctrl"><button class="btn" type="button" data-act="discuss">En discuter</button><button class="btn" type="button" data-act="history">Discussions précédentes</button></div>
  </div>`);
  if (!memory.memory_narrative && !signals.length) parts.unshift('<p class="hint">Première analyse de cette ligne : pas encore d\'historique.</p>');
  return parts.join("");
}

const PANES = { synth: synthPane, analysis: analysisPane, facts: factsPane, hist: histPane };

/** « Analyse complète du … · vérifiée le … » and why the analysis was kept. */
export function analysisDatesHtml(rec) {
  const day = (iso) => longDate(iso) || iso;
  const dates = [
    rec.fullAnalysisDate ? `Analyse complète du ${day(rec.fullAnalysisDate)}` : "",
    rec.check ? `vérifiée le ${day(rec.check.date)}` : "",
  ].filter(Boolean).join(" · ");
  if (!dates) return "";
  const why = rec.check ? ` Alfred a gardé son analyse. ${[rec.check.reason, rec.check.note].filter(Boolean).join(" ")}` : "";
  return `<p class="hint"><b>${escapeHtml(dates)}</b>${escapeHtml(why)}</p>`;
}

const FULL_ANALYSIS_LABELS = {
  ask: "Demander une analyse complète",
  asked: "✓ Demandée pour la prochaine analyse (clique pour annuler)",
};

/** The user's request for a full analysis of the line at the next run. */
export function fullAnalysisButtonHtml(rec, requested = false) {
  return `<button class="btn" type="button" data-act="full-analysis" data-line="${escapeHtml(rec.ticker || "")}" aria-pressed="${requested}">${requested ? FULL_ANALYSIS_LABELS.asked : FULL_ANALYSIS_LABELS.ask}</button>`;
}

function paintFullAnalysisRequest(host, rec, requested) {
  const button = host.querySelector('[data-act="full-analysis"]');
  // The panel may have moved to another line meanwhile.
  if (button?.dataset.line === (rec.ticker || "")) button.outerHTML = fullAnalysisButtonHtml(rec, requested);
}

async function fillFullAnalysisRequest(host, rec) {
  const saved = await readSavedMemory(lineChatScope(rec));
  paintFullAnalysisRequest(host, rec, saved?.full_analysis_requested === true);
}

async function toggleFullAnalysisRequest(host, rec, button) {
  const invoke = window.__TAURI__?.core?.invoke;
  if (!invoke) return;
  button.disabled = true;
  try {
    const requested = button.getAttribute("aria-pressed") !== "true";
    const result = await invoke("request_full_analysis_local", { runId: rec.runId, ticker: rec.ticker, requested });
    paintFullAnalysisRequest(host, rec, result?.requested === true);
  } catch {
    button.textContent = "Ta demande n'a pas pu être enregistrée, réessaie";
  } finally {
    button.disabled = false;
  }
}

/** The user's current note on the line, from the live memory. */
export function userNoteHtml(saved) {
  if (!saved?.note) return '<p class="hint">Pas encore de note personnelle sur cette ligne.</p>';
  const date = saved.date ? `<b>${escapeHtml(longDate(saved.date) || saved.date)}</b> · ` : "";
  const label = saved.reworded ? "Ce que tu avais dit (reformulé) : " : "";
  return `<div class="data-txt"><p>${date}${label}${escapeHtml(saved.note)}</p></div>`;
}

async function fillUserNote(host, rec) {
  const saved = await readSavedMemory(lineChatScope(rec));
  const block = host.querySelector("[data-user-note]");
  // The panel may have moved to another line or tab meanwhile.
  if (!block || block.dataset.userNote !== (rec.ticker || "")) return;
  block.innerHTML = saved ? userNoteHtml(saved) : '<p class="hint">Ta note n\'a pas pu être relue.</p>';
}

async function fillScorecard(host, ticker) {
  const block = host.querySelector("[data-scorecard]");
  const invoke = window.__TAURI__?.core?.invoke;
  if (!block || !invoke) return;
  try {
    const html = renderSignalScorecardHtml(await invoke("get_signal_scorecard_local", { ticker }));
    if (!html || !host.isConnected) return;
    block.querySelector("[data-scorecard-body]").innerHTML = html;
    block.classList.remove("hidden");
  } catch {
    /* no scorecard for this line: the block stays hidden */
  }
}

/**
 * Render the detail of `rec` into `host`.
 * @param {HTMLElement} host
 * @param {object} rec normalized recommendation
 * @param {{account: string, order: {inList: boolean}|null, onToggleOrder: () => void, onBack: () => void}} ctx
 */
export function renderLineDetail(host, rec, ctx) {
  if (!host) return;
  if (!rec) {
    host.innerHTML = '<p class="panel-empty">Choisis une position pour voir son détail.</p>';
    return;
  }
  const details = rec.details || {};
  const ticker = rec.ticker || "";
  const pictos = coveragePictograms(rec.lineProvenance);
  const based = pictos.map((p) => `<span class="b">${coverageIconHtml(p, "sm")} ${escapeHtml(p.label.replace(" de ligne", ""))}</span>`).join("");
  const action = lineActionText(rec);
  const orderBtn = ctx.order
    ? `<button class="btn ${ctx.order.inList ? "" : "primary"}" type="button" data-act="order">${ctx.order.inList ? "✓ Dans ma liste d'ordres" : "Ajouter à ma liste d'ordres"}</button>`
    : "";
  const meta = [escapeHtml(ticker), escapeHtml(ctx.account || ""), renderVenueHint(details.resolvedSymbol, ticker), renderSectorChip(details.market?.sector), renderWeightDeltaChip(rec.targetWeightPct, rec.currentWeightPct, rec.weightDeltaPct)]
    .filter(Boolean).join(" · ");
  const partial = rec.dataQuality === "fundamentals_missing"
    ? '<span class="chip warn" title="Fondamentaux partiels : le signal s\'appuie sur la mémoire et la technique">données partielles</span>'
    : "";
  const unconverted = unconvertedQuoteLabel(details.position);
  const unconvertedChip = unconverted
    ? `<span class="chip warn" title="Ligne cotée en devise étrangère sans conversion en euros : exclue de la valeur et des poids du portefeuille">${escapeHtml(unconverted)}</span>`
    : "";
  const divergence = spotDivergenceText(details.position);
  const divergenceChip = divergence
    ? `<span class="chip warn" title="${escapeHtml(divergence)}">${escapeHtml(SPOT_DIVERGENCE_LABEL)}</span>`
    : "";
  host.innerHTML = `
    <div class="det-h">
      <button class="btn det-back" type="button" data-act="back">← Positions</button>
      <div class="det-title"><div><h3>${escapeHtml(rec.name || ticker)}</h3><p>${meta}</p></div>
        <span class="ctrl">${unconvertedChip}${divergenceChip}${partial}${signalChipHtml(rec.signal, convictionLabel(rec.conviction))}</span></div>
      <div class="kpis">${buildLineKpis(rec).map(kpiHtml).join("")}</div>
    </div>
    <div class="reco tone-${signalTone(rec.signal)}">
      <div class="who"><span class="src a"><i>✦</i>Ce qu'Alfred te propose</span><span class="based">S'appuie sur ${based}</span></div>
      <p class="q">${escapeHtml(rec.summary || "")}</p>
      ${analysisDatesHtml(rec)}
      <div class="act">${action ? `<p>${escapeHtml(action)}</p>` : "<p></p>"}<span class="ctrl">${orderBtn}<button class="btn" type="button" data-act="discuss">En discuter</button>${fullAnalysisButtonHtml(rec)}</span></div>
    </div>
    <div class="tabs" role="tablist">${TABS.map(([k, l]) => `<button class="tab" role="tab" type="button" data-tab="${k}" aria-selected="${activeTab === k}">${l}</button>`).join("")}</div>
    <div class="pane" role="tabpanel">${PANES[activeTab](rec)}</div>`;

  host.onclick = (event) => {
    const tab = event.target.closest("[data-tab]");
    if (tab) {
      activeTab = tab.dataset.tab;
      renderLineDetail(host, rec, ctx);
      return;
    }
    const button = event.target.closest("[data-act]");
    const act = button?.dataset.act;
    if (act === "back") ctx.onBack?.();
    else if (act === "order") ctx.onToggleOrder?.();
    else if (act === "full-analysis") toggleFullAnalysisRequest(host, rec, button);
    else if (act === "discuss") openLineDiscussion(rec, { onSaved: () => fillUserNote(host, rec) });
    else if (act === "history") openDiscussionHistoryModal({ scopePrefix: `line:${ticker}`, title: `Discussions précédentes — ${ticker}` });
  };

  fillFullAnalysisRequest(host, rec);
  if (activeTab === "hist") {
    renderDiscussionThreadsList(ticker, null, host.querySelector("[data-discussions]"), {
      getThreads: getDiscussionThreads,
      openHistoryModal: openDiscussionHistoryModal,
      limit: 5,
    });
    fillUserNote(host, rec);
    fillScorecard(host, ticker);
  }
}
