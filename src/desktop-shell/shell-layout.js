/**
 * Shell layout (v0.5.0) — sidebar accounts with live status, the workspace of
 * the selected account (header, run history; « Pendant l'analyse » while its
 * run goes, « Résultat » otherwise — decided by the run, see
 * `workspaceModeFor`), command bar, status pill, toasts and modals.
 *
 * The live view is shell-live-run.js, the result view result-view.js.
 */

import { escapeHtml } from "/desktop-shell/ui-display-utils.js";
import { openDeleteRunModal } from "/desktop-shell/app-delete-run-modal.js";
import { partitionSidebarAccounts, HIDDEN_REASON_LABELS } from "/desktop-shell/account-visibility-model.js";
import { describeAccountStatus } from "/desktop-shell/sidebar-model.js";
import { eur, signedEur, pct, toneOf } from "/desktop-shell/result-view-model.js";
import {
  CASH_NONE,
  buildCashWizardRows,
  describeCashLink,
  saveCashAccountLinks,
} from "/desktop-shell/cash-account-links.js";
import {
  initLiveRunView,
  isActiveRunInProgress,
  setActiveRunInProgress,
  getLiveRunActiveId,
  getLiveSummary,
  isLiveRunFor,
} from "/desktop-shell/shell-live-run.js";
import { workspaceModeFor } from "/desktop-shell/live-run-model.js";
import { resetResultView } from "/desktop-shell/result-view.js";

export {
  getLiveRunActiveId,
  renderLivePositions,
  updateSingleLineProgress,
  applyRunProgress,
  getLiveSummary,
  setLiveRunContext,
  setLiveRunActiveId,
  setNarrationDegradedBadge,
  startLiveRun,
  setLiveRunIdentity,
  addNarration,
  noteLiveActivity,
  endLiveRun,
} from "/desktop-shell/shell-live-run.js";

// ── DOM refs ──────────────────────────────────────────────────────

const $ = (id) => document.getElementById(id);
const sidebarAccountsNode = $("sidebar-accounts");
const sidebarEmptyNode = $("sidebar-empty");
const sidebarHiddenNode = $("sidebar-hidden-accounts");
const mainWelcomeNode = $("main-welcome");
const mainRunViewNode = $("main-run-view");
const mainAccountViewNode = $("main-account-view");
const statusPillNode = $("status-pill");
const statusPillLabelNode = $("status-pill-label");
const statusPopoverNode = $("status-popover");
const popoverFinaryStatusNode = $("popover-finary-status");
const popoverServicesNode = $("popover-services");
const popoverSnapshotTsNode = $("popover-snapshot-ts");
const popoverRunStatusNode = $("popover-run-status");
const gearPanelNode = $("gear-panel");
const cmdRunAnalysis = $("cmd-run-analysis");
const cmdStopAnalysis = $("cmd-stop-analysis");
const cmdRetrySynthesis = $("cmd-retry-synthesis");
const wizardAccountSelect = $("wizard-account-select");
const toastContainer = $("toast-container");

let selectedRunId = null;
let selectedAccount = null;
/** Account name → { name, total_value, total_gain, cash, runs, keys, hidden_reason }. */
let accountsByName = new Map();
let workspaceMode = "result";
let callbacks = {};

export function getSelectedAccount() { return selectedAccount; }

// ── Account accent colors (home widgets) ──────────────────────────
const ACCOUNT_COLORS = ["#8ecae6", "#f4c46a", "#95d5b2", "#dda0dd", "#f08a77", "#80ced6", "#c9b1ff", "#f9c74f"];
const accountColorMap = new Map();
export function accountAccentColor(accountName) {
  if (!accountName) return "rgba(73,100,126,0.4)";
  if (!accountColorMap.has(accountName)) {
    accountColorMap.set(accountName, ACCOUNT_COLORS[accountColorMap.size % ACCOUNT_COLORS.length]);
  }
  return accountColorMap.get(accountName);
}

// ── Public API ────────────────────────────────────────────────────

export function initShellLayout(cbs) {
  callbacks = cbs || {};
  cmdRunAnalysis?.addEventListener("click", () => callbacks.openWizard?.());
  $("sidebar-new-run")?.addEventListener("click", () => callbacks.openWizard?.());
  $("sidebar-sync-btn")?.addEventListener("click", () => callbacks.openWizard?.());
  $("cmd-connect-openai")?.addEventListener("click", () => callbacks.connectOpenai?.());
  $("cmd-sync-finary")?.addEventListener("click", () => callbacks.syncFinary?.());
  cmdStopAnalysis?.addEventListener("click", () => callbacks.stopAnalysis?.());
  cmdRetrySynthesis?.addEventListener("click", () => callbacks.retrySynthesis?.());
  $("popover-reconnect-btn")?.addEventListener("click", () => {
    statusPopoverNode?.classList.add("hidden");
    callbacks.syncFinary?.();
  });
  statusPillNode?.addEventListener("click", () => statusPopoverNode?.classList.toggle("hidden"));
  $("gear-btn")?.addEventListener("click", () => gearPanelNode?.classList.remove("hidden"));
  $("gear-close-btn")?.addEventListener("click", () => gearPanelNode?.classList.add("hidden"));
  document.addEventListener("click", (event) => {
    if (statusPopoverNode && !statusPopoverNode.classList.contains("hidden") &&
        !statusPopoverNode.contains(event.target) && event.target !== statusPillNode) {
      statusPopoverNode.classList.add("hidden");
    }
    // Close open workspace menus on outside click.
    document.querySelectorAll("details.menu[open]").forEach((menu) => {
      if (!menu.contains(event.target)) menu.removeAttribute("open");
    });
  });

  sidebarAccountsNode?.addEventListener("click", (e) => {
    const row = e.target.closest("[data-account]");
    if (row) openAccount(row.dataset.account);
  });
  sidebarHiddenNode?.addEventListener("click", (e) => {
    const restore = e.target.closest("[data-restore]");
    if (restore) {
      const acct = accountsByName.get(restore.dataset.restore);
      restore.disabled = true;
      if (acct) callbacks.setAccountHidden?.({ name: acct.name, keys: acct.keys || [], hidden: false });
      return;
    }
    const open = e.target.closest("[data-account]");
    if (open) openAccount(open.dataset.account);
  });
  $("ws-actions")?.addEventListener("click", onWorkspaceAction);

  initLiveRunView({
    onStop: () => callbacks.stopAnalysis?.(),
    onOpenLine: (ticker) => callbacks.openLiveLine?.(ticker),
    onChange: (summary) => {
      updateLiveAccountRow(summary);
      if (summary.account && summary.account === selectedAccount) updateWorkspaceHeader();
    },
  });
}

// ── Sidebar ───────────────────────────────────────────────────────

function collectAccounts(snapshot) {
  const runs = Array.isArray(snapshot.runs) ? snapshot.runs : [];
  const finaryMeta = snapshot.latest_finary_snapshot || {};
  const map = new Map();
  for (const acct of Array.isArray(finaryMeta.accounts) ? finaryMeta.accounts : []) {
    if (!acct?.name) continue;
    map.set(acct.name, { name: acct.name, cash: acct.cash || 0, total_value: acct.total_value || 0, total_gain: acct.total_gain || 0, runs: [] });
  }
  for (const run of runs) {
    const key = run.account || "Tous les comptes";
    if (!map.has(key)) map.set(key, { name: key, cash: 0, total_value: 0, total_gain: 0, runs: [] });
    map.get(key).runs.push(run);
  }
  for (const pos of snapshot.latest_run?.portfolio?.positions || []) {
    const key = pos.compte || pos.account || "";
    if (key && !map.has(key)) map.set(key, { name: key, cash: 0, total_value: 0, total_gain: 0, runs: [] });
  }
  for (const acct of map.values()) acct.runs.sort((a, b) => (b.updated_at || "").localeCompare(a.updated_at || ""));
  return { accounts: [...map.values()], runs, finaryMeta };
}

function liveProgressFor(acct) {
  const live = getLiveSummary();
  return live.runId && acct.runs.some((r) => r.run_id === live.runId) ? { done: live.done, total: live.total } : null;
}

function accountRowHtml(acct) {
  const status = describeAccountStatus(acct, { activeRunId: isActiveRunInProgress() ? getLiveRunActiveId() : null, progress: liveProgressFor(acct) });
  const value = acct.total_value > 0 ? eur(acct.total_value, 0) : "";
  const st = status.kind === "live"
    ? `<span class="st"><span class="live-dot"></span><span data-live-text>${escapeHtml(status.text)}</span></span><span class="mini"><div data-live-bar style="width:${status.pct}%"></div></span>`
    : `<span class="st ${status.kind}">${escapeHtml(status.text)}</span>`;
  return `<button class="acc" type="button" data-account="${escapeHtml(acct.name)}" aria-current="${acct.name === selectedAccount}"${status.kind === "live" ? " data-live" : ""}>
    <b title="${escapeHtml(acct.name)}">${escapeHtml(acct.name)}</b><span class="v num">${escapeHtml(value)}</span>${st}</button>`;
}

export function renderSidebar(dashboardPayload) {
  const snapshot = dashboardPayload?.snapshot || {};
  const { accounts, runs, finaryMeta } = collectAccounts(snapshot);
  if (accounts.length === 0 && runs.length === 0) {
    if (sidebarAccountsNode) sidebarAccountsNode.innerHTML = "";
    sidebarHiddenNode?.classList.add("hidden");
    sidebarEmptyNode?.classList.remove("hidden");
    showMainWelcome(true);
    return;
  }
  sidebarEmptyNode?.classList.add("hidden");
  // Hidden accounts (Finary archived-history + user-hidden, decided in Rust)
  // leave the main list; their runs stay reachable under « Comptes masqués ».
  const { visible, hidden } = partitionSidebarAccounts(accounts, finaryMeta);
  accountsByName = new Map([...visible, ...hidden].map((a) => [a.name, a]));
  if (sidebarAccountsNode) sidebarAccountsNode.innerHTML = visible.map(accountRowHtml).join("");
  if (sidebarHiddenNode) {
    sidebarHiddenNode.classList.toggle("hidden", hidden.length === 0);
    const wasOpen = sidebarHiddenNode.open;
    sidebarHiddenNode.innerHTML = `<summary title="Exclus de l'analyse, des totaux et du rapprochement des liquidités">⊘ Comptes masqués (${hidden.length})</summary>`
      + hidden.map((a) => `<div class="acc-hidden"><span><button class="btn link" type="button" data-account="${escapeHtml(a.name)}">${escapeHtml(a.name)}</button></span>
          <small>${escapeHtml(HIDDEN_REASON_LABELS[a.hidden_reason] || "")}</small>
          ${(a.keys || []).length ? `<button class="btn link" type="button" data-restore="${escapeHtml(a.name)}">Réafficher</button>` : ""}</div>`).join("");
    sidebarHiddenNode.open = wasOpen;
  }
  if (selectedAccount && mainRunViewNode && !mainRunViewNode.classList.contains("hidden")) renderWorkspaceActions();
}

/** Cheap per-event update of the live account row (no full re-render). */
function updateLiveAccountRow(summary) {
  const row = sidebarAccountsNode?.querySelector("[data-live]");
  if (!row) return;
  const text = row.querySelector("[data-live-text]");
  const bar = row.querySelector("[data-live-bar]");
  const pctDone = summary.total ? Math.round((summary.done / summary.total) * 100) : 0;
  if (summary.ended) {
    if (text) text.textContent = summary.ended === "completed" ? "Analysé à l'instant" : "Analyse interrompue";
    if (bar) bar.style.width = "100%";
    return;
  }
  if (text) text.textContent = summary.total ? `Analyse en cours · ${summary.done}/${summary.total}` : "Analyse en cours";
  if (bar) bar.style.width = `${pctDone}%`;
}

function markSelectedAccount() {
  sidebarAccountsNode?.querySelectorAll("[data-account]").forEach((el) => el.setAttribute("aria-current", String(el.dataset.account === selectedAccount)));
}

function openAccount(name) {
  const acct = accountsByName.get(name);
  if (!acct) return;
  selectedAccount = name;
  markSelectedAccount();
  if (isLiveRunFor(name)) {
    restoreLiveRunView();
    return;
  }
  if (acct.runs.length > 0) {
    selectRun(acct.runs[0].run_id, name);
    return;
  }
  selectedRunId = null;
  callbacks.selectAccount?.(name);
}

function selectRun(runId, account) {
  selectedRunId = runId;
  if (account) selectedAccount = account;
  markSelectedAccount();
  callbacks.selectRun?.(runId);
}

// ── Workspace ─────────────────────────────────────────────────────

function runLabel(run) {
  const d = new Date(run?.updated_at || "");
  if (!Number.isFinite(d.getTime())) return "Analyse";
  return d.toLocaleString("fr-FR", { day: "numeric", month: "short", year: "numeric", hour: "2-digit", minute: "2-digit" });
}

function renderWorkspaceActions() {
  const host = $("ws-actions");
  if (!host) return;
  const acct = accountsByName.get(selectedAccount);
  const runs = acct?.runs || [];
  const liveId = isActiveRunInProgress() ? getLiveRunActiveId() : null;
  const history = runs.length ? `<details class="menu"><summary class="btn">Historique (${runs.length}) ▾</summary><div class="menu-pop" role="menu">${
    runs.slice(0, 20).map((r) => {
      const dot = r.run_id === liveId ? "live" : r.status === "completed" || r.status === "completed_degraded" ? "ok" : r.status === "failed" || r.status === "aborted" ? "bad" : "";
      return `<div class="menu-item" aria-current="${r.run_id === selectedRunId}"><span class="run-dot ${dot}"></span>
        <button class="grow" type="button" data-run="${escapeHtml(r.run_id)}">${escapeHtml(r.run_id === liveId ? "Analyse en cours" : runLabel(r))}</button>
        ${r.run_id === liveId ? "" : `<button class="icon-btn" type="button" data-delete-run="${escapeHtml(r.run_id)}" title="Supprimer cette analyse" aria-label="Supprimer cette analyse">✕</button>`}</div>`;
    }).join("")}</div></details>` : "";
  const keys = Array.isArray(acct?.keys) ? acct.keys : [];
  const more = `<details class="menu"><summary class="btn" aria-label="Plus d'actions">⋯</summary><div class="menu-pop" role="menu">
      <div class="menu-item"><button class="grow" type="button" data-ws="guidelines">Consignes d'investissement du compte</button></div>
      <div class="menu-item"><button class="grow" type="button" data-ws="analyse">Lancer une analyse de ce compte</button></div>
      ${keys.length ? '<div class="menu-sep"></div><div class="menu-item"><button class="grow" type="button" data-ws="hide">Masquer ce compte</button></div>' : ""}
    </div></details>`;
  host.innerHTML = history + more;
}

async function onWorkspaceAction(e) {
  const run = e.target.closest("[data-run]");
  if (run) {
    run.closest("details")?.removeAttribute("open");
    if (isActiveRunInProgress() && run.dataset.run === getLiveRunActiveId()) restoreLiveRunView();
    else selectRun(run.dataset.run, selectedAccount);
    return;
  }
  const del = e.target.closest("[data-delete-run]");
  if (del) {
    del.closest("details")?.removeAttribute("open");
    const decision = await openDeleteRunModal({ runId: del.dataset.deleteRun, label: `${selectedAccount || ""}` });
    if (decision?.confirmed) await callbacks.deleteRun?.(del.dataset.deleteRun);
    return;
  }
  const ws = e.target.closest("[data-ws]")?.dataset.ws;
  if (!ws) return;
  e.target.closest("details")?.removeAttribute("open");
  const acct = accountsByName.get(selectedAccount);
  if (ws === "guidelines") callbacks.editGuidelines?.(selectedAccount);
  if (ws === "analyse") callbacks.analyseAccount?.(selectedAccount);
  if (ws === "hide" && acct) callbacks.setAccountHidden?.({ name: acct.name, keys: acct.keys || [], hidden: true });
}

let resultSubtitle = "";

function updateWorkspaceHeader() {
  const label = $("main-account-label");
  const sub = $("main-run-label");
  if (label) label.textContent = selectedAccount || "";
  if (!sub) return;
  if (workspaceMode === "live") {
    const live = getLiveSummary();
    const since = live.startedAt ? new Date(live.startedAt).toLocaleTimeString("fr-FR", { hour: "2-digit", minute: "2-digit" }) : "";
    // Ended: the result replaces this view as soon as it is loaded.
    sub.textContent = live.ended === "completed" ? "Analyse terminée · ouverture du résultat…"
      : live.ended ? "Analyse interrompue · ouverture des lignes terminées…"
      : `Analyse en cours${since ? ` depuis ${since}` : ""}${live.eta ? ` · ${live.eta}` : ""}`;
  } else {
    sub.textContent = resultSubtitle;
  }
}

/**
 * True when the user sees the live view of the running analysis: its
 * workspace is on screen in live mode and no dialog (settings, wizard, line
 * detail…) covers it. The run-progress popups are then redundant.
 */
export function isLiveRunOnScreen() {
  return workspaceMode === "live"
    && Boolean(mainRunViewNode) && !mainRunViewNode.classList.contains("hidden")
    && !$("ws-live")?.classList.contains("hidden")
    && !document.querySelector(".modal-overlay:not(.hidden)");
}

/** Show the view the run state calls for (live while the run on screen goes). */
function applyWorkspaceMode() {
  const live = getLiveSummary();
  workspaceMode = workspaceModeFor({
    runActive: isActiveRunInProgress(),
    liveAccount: live.account,
    liveRunId: live.runId,
    selectedAccount,
    selectedRunId,
  });
  $("ws-live")?.classList.toggle("hidden", workspaceMode !== "live");
  $("ws-result")?.classList.toggle("hidden", workspaceMode !== "result");
  updateWorkspaceHeader();
}

function showWorkspace() {
  mainAccountViewNode?.classList.add("hidden");
  mainWelcomeNode?.classList.add("hidden");
  mainRunViewNode?.classList.remove("hidden");
  renderWorkspaceActions();
}

/**
 * Show the run of the selected account in « Résultat » (or keep the live view
 * of that account while its run is going — the result never replaces it
 * abruptly). `viewModel` is the report model already rendered by app.js.
 */
export function renderMainPanel(viewModel, dashboardPayload) {
  const latestRun = dashboardPayload?.snapshot?.latest_run || {};
  if (latestRun.account) selectedAccount = latestRun.account;
  if (latestRun.run_id) selectedRunId = latestRun.run_id;
  markSelectedAccount();
  const count = (viewModel?.recommendations || []).length;
  const started = latestRun.created_at ? new Date(latestRun.created_at) : null;
  const ended = latestRun.updated_at ? new Date(latestRun.updated_at) : null;
  const fmt = (d, opts) => (d && Number.isFinite(d.getTime()) ? d.toLocaleString("fr-FR", opts) : "");
  const status = latestRun.orchestration?.status || "";
  resultSubtitle = [
    started ? `Analyse du ${fmt(started, { day: "numeric", month: "short" })}, ${fmt(started, { hour: "2-digit", minute: "2-digit" })}${ended ? ` → ${fmt(ended, { hour: "2-digit", minute: "2-digit" })}` : ""}` : "",
    count ? `${count} ligne${count > 1 ? "s" : ""}` : "",
    status === "completed_degraded" ? "incomplète" : status === "failed" ? "en échec" : status === "aborted" ? "arrêtée" : "",
  ].filter(Boolean).join(" · ");
  showWorkspace();
  applyWorkspaceMode();
}

/** A new run starts on `account`: show its live view. */
export function showRunView({ starting = false, account = "" } = {}) {
  if (account) selectedAccount = account;
  selectedRunId = getLiveSummary().runId;
  markSelectedAccount();
  if (starting) resetResultView();
  showWorkspace();
  applyWorkspaceMode();
}

/** Back to the live view of the running analysis (sidebar / history). */
export function restoreLiveRunView() {
  const live = getLiveSummary();
  if (!live.account) return;
  selectedAccount = live.account;
  selectedRunId = live.runId;
  markSelectedAccount();
  showWorkspace();
  applyWorkspaceMode();
}

export function setActiveRunState(active) {
  setActiveRunInProgress(active);
  renderStatusPillFromState();
}

// ── Account view (account never analysed) ─────────────────────────

export function renderAccountView(accountName, dashboardPayload, snapshotPositions = null) {
  selectedAccount = accountName;
  markSelectedAccount();
  mainWelcomeNode?.classList.add("hidden");
  mainRunViewNode?.classList.add("hidden");
  mainAccountViewNode?.classList.remove("hidden");
  $("account-view-label").textContent = accountName;

  const snapshot = dashboardPayload?.snapshot || {};
  const finaryMeta = snapshot.latest_finary_snapshot || {};
  const acct = (Array.isArray(finaryMeta.accounts) ? finaryMeta.accounts : []).find((a) => a.name === accountName);
  const positions = Array.isArray(snapshotPositions) && snapshotPositions.length > 0
    ? snapshotPositions
    : (snapshot.latest_run?.portfolio?.positions || []).filter((p) => (p.compte || p.account || "") === accountName);
  const sum = (key) => positions.reduce((s, p) => s + (Number(p[key]) || 0), 0);
  const value = Number.isFinite(Number(acct?.total_value)) ? Number(acct.total_value) : sum("valeur_actuelle") || sum("valorisation");
  const gain = Number.isFinite(Number(acct?.total_gain)) ? Number(acct.total_gain) : sum("plus_moins_value");
  const cash = Number.isFinite(Number(acct?.cash)) ? Number(acct.cash) : 0;
  $("account-view-value").textContent = eur(value, 0);
  const gainNode = $("account-view-gain");
  gainNode.textContent = signedEur(gain);
  gainNode.className = toneOf(gain);
  $("account-view-cash").textContent = eur(cash, 0);
  renderCashLinkHint($("account-view-cash-link"), accountName, finaryMeta);

  const list = $("account-positions-list");
  $("account-positions-empty").classList.toggle("hidden", positions.length > 0);
  list.innerHTML = positions.map((p) => {
    const pv = Number(p.plus_moins_value_pct);
    const v = Number(p.valeur_actuelle ?? p.valorisation);
    return `<div class="prow"><div class="nm"><b>${escapeHtml(p.ticker || "")}</b><div>${escapeHtml(p.nom || "")}</div></div>
      <div class="val">${escapeHtml(Number.isFinite(v) ? eur(v, 0) : "—")}<small class="${toneOf(pv)}">${escapeHtml(pct(Number.isFinite(pv) ? pv : null))}</small></div></div>`;
  }).join("");
}

// ── Command bar ───────────────────────────────────────────────────

export function setStopAnalysisVisible(visible) {
  cmdStopAnalysis?.classList.toggle("hidden", !visible);
  cmdRunAnalysis?.classList.toggle("hidden", visible);
}

export function setRetrySynthesisVisible(visible) {
  cmdRetrySynthesis?.classList.toggle("hidden", !visible);
}

export function showMainWelcome(show) {
  mainWelcomeNode?.classList.toggle("hidden", !show);
  if (show) {
    mainRunViewNode?.classList.add("hidden");
    mainAccountViewNode?.classList.add("hidden");
    selectedAccount = null;
    selectedRunId = null;
    markSelectedAccount();
  }
}

// ── Cash link hint (Liquidités) ───────────────────────────────────

/**
 * Render a small hint below the Cash KPI showing which cash account is linked.
 * Click opens a dropdown to select a different cash account or "No cash account".
 */
export function renderCashLinkHint(node, investmentName, finaryMeta) {
  if (!node) return;
  const invoke = window?.__TAURI__?.core?.invoke;
  if (!invoke) { node.textContent = ""; return; }

  // Get current mapping and available cash accounts
  invoke("get_user_preferences_local").then((prefs) => {
    const links = prefs?.cash_account_links || {};
    const currentLink = links[investmentName];
    const holdings = Array.isArray(finaryMeta?.holdings_accounts) ? finaryMeta.holdings_accounts : [];
    // This account's own candidates (its wizard row) + the current link.
    const row = buildCashWizardRows(finaryMeta?.ambiguous_cash_groups, {})
      .find((r) => r.investment.name === investmentName);
    const choices = new Map((row?.cashAccounts || []).map((c) => [c.slug || c.name, c.name]));
    if (currentLink && currentLink !== CASH_NONE && !choices.has(currentLink)) {
      choices.set(currentLink, describeCashLink(currentLink, holdings));
    }
    const describe = (value) => (value ? describeCashLink(value, holdings) : "aucun compte espèces rattaché");
    const displayName = describe(currentLink);
    node.textContent = `Liquidités \u2192 ${displayName}`;
    node.title = `Compte espèces : ${displayName}. Clique pour le changer.`;

    // Remove old listener by replacing node
    const fresh = node.cloneNode(true);
    node.parentNode.replaceChild(fresh, node);
    fresh.addEventListener("click", () => {
      // Build a simple inline dropdown
      if (fresh.querySelector("select")) return; // already open
      const sel = document.createElement("select");
      sel.style.cssText = "font-size:0.68rem;max-width:100%;margin-top:2px;";
      const optNone = document.createElement("option");
      optNone.value = CASH_NONE;
      optNone.textContent = describeCashLink(CASH_NONE);
      sel.appendChild(optNone);
      for (const [value, name] of [...choices.entries()].sort((a, b) => a[1].localeCompare(b[1]))) {
        const opt = document.createElement("option");
        opt.value = value;
        opt.textContent = name;
        if (value === currentLink) opt.selected = true;
        sel.appendChild(opt);
      }
      if (!currentLink || currentLink === CASH_NONE) optNone.selected = true;
      fresh.textContent = "";
      fresh.appendChild(sel);
      sel.focus();

      const commit = async () => {
        const chosen = sel.value;
        try {
          await saveCashAccountLinks(invoke, { [investmentName]: chosen });
          // Invalidate snapshot cache so next analysis uses new mapping
          try { await invoke("finary_invalidate_snapshot_local"); } catch {}
          fresh.textContent = `Liquidités \u2192 ${describe(chosen)}`;
        } catch (err) {
          fresh.textContent = "Liquidités : le rattachement n'a pas pu être enregistré";
        }
      };
      sel.addEventListener("change", commit);
      sel.addEventListener("blur", () => {
        // Restore display if user clicks away without changing
        setTimeout(() => {
          if (fresh.querySelector("select")) {
            fresh.textContent = `Liquidités \u2192 ${displayName}`;
          }
        }, 150);
      });
    });
  }).catch(() => { node.textContent = ""; });
}

// ── Stale reanalysis badge / status pill ──────────────────────────

export async function refreshStaleBadge() {
  try {
    const { invoke } = window.__TAURI__.core;
    const result = await invoke("get_stale_positions_local");
    const count = result?.stale_count || 0;
    let badge = document.getElementById("sidebar-stale-badge");
    if (count > 0) {
      if (!badge && sidebarAccountsNode) {
        badge = document.createElement("div");
        badge.id = "sidebar-stale-badge";
        badge.className = "stale-badge";
        sidebarAccountsNode.parentNode.insertBefore(badge, sidebarAccountsNode.nextSibling);
      }
      if (badge) {
        badge.textContent = `${count} ligne${count > 1 ? "s" : ""} à réanalyser`;
        badge.classList.remove("hidden");
      }
    } else if (badge) {
      badge.classList.add("hidden");
    }
  } catch (e) {
    // Silently ignore — non-critical UI feature
  }
}

let lastStackHealth = null;

function renderStatusPillFromState() {
  if (isActiveRunInProgress()) {
    if (statusPillNode) statusPillNode.className = "status-pill tone-healthy";
    if (statusPillLabelNode) statusPillLabelNode.textContent = "Analyse en cours…";
    return;
  }
  if (lastStackHealth) {
    const status = lastStackHealth.status || "unknown";
    const tone = status === "healthy" ? "tone-healthy" : status === "degraded" ? "tone-degraded" : "tone-error";
    const label = status === "healthy" ? "Prêt" : status === "degraded" ? "Dégradé" : "Service indisponible";
    if (statusPillNode) statusPillNode.className = `status-pill ${tone}`;
    if (statusPillLabelNode) statusPillLabelNode.textContent = label;
  } else {
    if (statusPillNode) statusPillNode.className = "status-pill tone-unknown";
    if (statusPillLabelNode) statusPillLabelNode.textContent = "Vérification…";
  }
}

export function renderStatusPill(stackHealth, finarySession, latestRunSummary) {
  if (stackHealth) {
    lastStackHealth = stackHealth;
    // Populate popover services list
    if (popoverServicesNode && stackHealth.services) {
      popoverServicesNode.innerHTML = stackHealth.services.map((svc) => {
        const ok = svc.ok || svc.accepted;
        const dot = ok ? "\u2713" : "\u2717";
        const color = ok ? "#2f8f5d" : svc.live ? "#d4a12a" : "#ba4b3a";
        const status = svc.status || (ok ? "ok" : "down");
        return `<div style="display:flex;gap:0.4rem;font-size:0.75rem"><span style="color:${color}">${dot}</span><span>${escapeHtml(svc.name)}</span><span style="color:var(--sea-muted)">${escapeHtml(status)}</span></div>`;
      }).join("");
    }
  }
  renderStatusPillFromState();

  // Popover content
  if (popoverFinaryStatusNode) {
    popoverFinaryStatusNode.textContent = "All services native (built-in)";
  }
  if (popoverRunStatusNode) {
    popoverRunStatusNode.textContent = `Run: ${latestRunSummary?.status || "idle"}`;
  }
}

export function renderStatusPopoverServices(healthEntries) {
  if (!popoverServicesNode) return;
  if (!Array.isArray(healthEntries) || healthEntries.length === 0) {
    popoverServicesNode.innerHTML = "<p class=\"popover-muted\" style=\"font-size:0.78rem\">No service data.</p>";
    return;
  }
  popoverServicesNode.innerHTML = healthEntries.map((entry) => {
    const name = entry.name || entry.service || "unknown";
    const ok = entry.ok || entry.ready;
    const dot = ok ? "🟢" : "🔴";
    return `<p style="font-size:0.78rem;margin:0">${dot} ${escapeHtml(name)}</p>`;
  }).join("");
}

export function updateSnapshotTimestamp(finaryMeta) {
  if (!popoverSnapshotTsNode) return;
  const ts = finaryMeta?.saved_at;
  popoverSnapshotTsNode.textContent = `Snapshot: ${ts ? new Date(ts).toLocaleString() : "none"}`;
}

// ── Toasts, error modal, wizard accounts ──────────────────────────

export function showToast(message, tone = "") {
  if (!toastContainer) return;
  const item = document.createElement("div");
  item.className = `toast-item ${tone ? `tone-${tone}` : ""}`.trim();
  item.textContent = message;
  // Item 14: Error toasts persist — add close button, no auto-dismiss
  if (tone === "error") {
    const closeBtn = document.createElement("button");
    closeBtn.className = "toast-close-btn";
    closeBtn.innerHTML = "&times;";
    closeBtn.title = "Dismiss";
    closeBtn.style.cssText = "background:none;border:none;color:inherit;font-size:1.1rem;cursor:pointer;margin-left:0.6rem;padding:0 0.2rem;opacity:0.7;line-height:1";
    closeBtn.addEventListener("click", () => item.remove());
    item.style.display = "flex";
    item.style.alignItems = "center";
    item.style.justifyContent = "space-between";
    item.appendChild(closeBtn);
  } else {
    setTimeout(() => item.remove(), 5000);
  }
  toastContainer.appendChild(item);
}

/**
 * Remove all persistent (error-tone) toasts currently on screen.
 * Called when a follow-up action resolves the condition the toast was
 * warning about — e.g. user successfully validates an API key after the
 * "OAuth quota exhausted" toast.
 */
export function clearErrorToasts() {
  if (!toastContainer) return;
  for (const node of toastContainer.querySelectorAll(".toast-item.tone-error")) {
    node.remove();
  }
}

/**
 * Show the application-wide error modal. v0.4.0 P0-13 adds an optional
 * `upgradeCta` parameter so the monetization flow can render a second
 * button (e.g. "Upgrade — 9€/an") to the right of OK.
 *
 * @param {string} title
 * @param {string} message
 * @param {string} [hint]
 * @param {{label: string, action?: function, detail?: object}} [upgradeCta]
 *   - `label` : button text (rendered as-is).
 *   - `action` : optional click handler. When absent (the default for
 *     v0.4.0 P0-13), the button dispatches a `CustomEvent` named
 *     `alfred://upgrade-requested` on `window` with `detail` carrying
 *     the structured quota envelope (retry_after / limit / period).
 *     This decouples the modal from the upgrade view that P0-15 will
 *     wire later (an event listener on `app.js` consumes it and shows
 *     a "coming soon" toast until P0-15 ships).
 *   - `detail` : data forwarded to the CustomEvent. Only used when
 *     `action` is omitted.
 *
 * The CTA button is recreated on every show so consecutive calls with
 * different payloads don't accumulate stale event listeners.
 */
export function showErrorModal(title, message, hint, upgradeCta) {
  let modal = document.getElementById("error-modal");
  if (!modal) {
    modal = document.createElement("div");
    modal.id = "error-modal";
    modal.className = "error-modal-overlay";
    modal.innerHTML = `
      <div class="error-modal-content">
        <h3 class="error-modal-title"></h3>
        <p class="error-modal-message"></p>
        <p class="error-modal-hint"></p>
        <div class="error-modal-actions">
          <button class="error-modal-dismiss">OK</button>
        </div>
      </div>
    `;
    document.body.appendChild(modal);
    modal.querySelector(".error-modal-dismiss").addEventListener("click", () => {
      modal.classList.add("hidden");
    });
    modal.addEventListener("click", (e) => {
      if (e.target === modal) modal.classList.add("hidden");
    });
  } else if (!modal.querySelector(".error-modal-actions")) {
    // Legacy DOM from a previous version that didn't have an actions
    // container — wrap the existing OK button so the CTA can attach
    // alongside without breaking flexbox layout. Idempotent on reload.
    const okBtn = modal.querySelector(".error-modal-dismiss");
    const actions = document.createElement("div");
    actions.className = "error-modal-actions";
    if (okBtn) {
      okBtn.parentNode.insertBefore(actions, okBtn);
      actions.appendChild(okBtn);
    }
  }
  modal.querySelector(".error-modal-title").textContent = title || "Error";
  modal.querySelector(".error-modal-message").textContent = message || "";
  const hintNode = modal.querySelector(".error-modal-hint");
  if (hint) {
    hintNode.textContent = hint;
    hintNode.classList.remove("hidden");
  } else {
    hintNode.classList.add("hidden");
  }

  // Tear down any prior CTA so repeated calls don't stack listeners
  // (the modal element is a singleton attached to document.body).
  const actionsRow = modal.querySelector(".error-modal-actions");
  const priorCta = actionsRow?.querySelector(".error-modal-cta");
  if (priorCta) priorCta.remove();

  if (upgradeCta && upgradeCta.label && actionsRow) {
    const ctaBtn = document.createElement("button");
    ctaBtn.className = "error-modal-cta";
    ctaBtn.textContent = String(upgradeCta.label);
    ctaBtn.addEventListener("click", () => {
      if (typeof upgradeCta.action === "function") {
        upgradeCta.action();
      } else if (typeof window !== "undefined" && typeof window.dispatchEvent === "function") {
        // Default path: emit the upgrade-requested event so the
        // (future) P0-15 LS overlay can consume it. Until then the
        // listener in app.js shows a "coming soon" toast.
        window.dispatchEvent(
          new CustomEvent("alfred://upgrade-requested", {
            detail: upgradeCta.detail || {}
          })
        );
      }
      modal.classList.add("hidden");
    });
    actionsRow.appendChild(ctaBtn);
  }

  modal.classList.remove("hidden");
}

export function populateWizardAccounts(accounts) {
  if (!wizardAccountSelect) return;
  wizardAccountSelect.innerHTML = "";
  for (const acct of accounts) {
    const name = acct.name || "";
    if (!name) continue;
    const opt = document.createElement("option");
    opt.value = name;
    opt.textContent = name;
    wizardAccountSelect.appendChild(opt);
  }
  // Always offer a "New account..." option for CSV imports
  const newOpt = document.createElement("option");
  newOpt.value = "__new__";
  newOpt.textContent = "+ Nouveau compte…";
  wizardAccountSelect.appendChild(newOpt);
  // If "New account" is the only option, show the name input immediately
  const newAccountInput = document.getElementById("wizard-new-account-name");
  if (newAccountInput) {
    const isNew = wizardAccountSelect.value === "__new__";
    newAccountInput.classList.toggle("hidden", !isNew);
  }
}

export function getSelectedWizardAccount() {
  const val = wizardAccountSelect?.value || "";
  if (val === "__new__") {
    return document.getElementById("wizard-new-account-name")?.value?.trim() || "";
  }
  return val;
}

