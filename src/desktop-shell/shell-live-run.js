/**
 * « Pendant l'analyse » (v0.5.0) — live state and rendering of the running
 * analysis: stage strip with ETA, narration + timestamped journal, per-line
 * status list with filters, stop / « Voir le résultat ».
 *
 * State transitions are pure (live-run-model.js); this module keeps the state
 * of the active run and paints #ws-live. Inputs:
 * - the run progress model (`alfred://run-progress` push and the status poll,
 *   computed in Rust): the ONLY source of the stage and of every count —
 *   stage strip, counter, filter chips, header ETA, sidebar row, top bar;
 * - per-line statuses (polled `line_status` snapshot, authoritative, and the
 *   line-progress / line-done pushes): the rows of the list;
 * - narrations and live activity (run-narration / run-activity);
 * - run lifecycle calls from app.js.
 *
 * Between two narrations the « En direct » strip and the per-line activity
 * show what the engine is doing right now (step, tool call, web search,
 * streamed text) with the age of the last backend event. Activity repaints
 * are throttled and touch only those nodes; a finished line opens its detail
 * while the run goes on.
 */
import { escapeHtml } from "/desktop-shell/ui-display-utils.js";
import {
  LINE_STATES, LINE_FILTERS, reduceLine, matchesFilter, acceptProgress, linesOf, collectedOf, liveCountText, filterCounts,
  estimateRemainingMs, formatEta, buildStageStrip, journal, pushJournal, clockLabel,
  describeActivity, activityAgeLabel, isActivityQuiet, canOpenLineDetail,
} from "/desktop-shell/live-run-model.js";
import { signalChipHtml, signalTone } from "/desktop-shell/signal-view.js";

const $ = (id) => document.getElementById(id);

// ── State ────────────────────────────────────────────────────────────────

let activeRunInProgress = false;
let liveRunActiveId = null;

function emptyLive() {
  return {
    runId: null, account: "", startedAt: null, lines: new Map(), names: new Map(),
    progress: null, stripStage: "collect", collectEndAt: null, collectedTotal: 0, firstStartAt: null, latestDone: "",
    journal: [], narration: null, filter: "all", ended: null, parallelism: null, model: "",
    activity: null, lineActivity: new Map(), lastEventAt: null,
  };
}

let live = emptyLive();
let handlers = { onStop: null, onOpenLine: null, onChange: null };
let paintQueued = false;
let activityPaintTimer = null;
let ageTimer = null;

/** Activity repaints at most this often (streaming deltas never thrash the DOM). */
const ACTIVITY_PAINT_MS = 250;

export function setActiveRunInProgress(active) { activeRunInProgress = active; }
export function isActiveRunInProgress() { return activeRunInProgress; }
export function setLiveRunActiveId(runId) {
  liveRunActiveId = runId;
  if (runId && !live.runId) live.runId = runId;
}
export function getLiveRunActiveId() { return liveRunActiveId; }

/** Wire the live view's buttons, finished lines and the change listener (sidebar, header). */
export function initLiveRunView({ onStop, onOpenLine, onChange }) {
  handlers = { onStop, onOpenLine, onChange };
  $("live-stop")?.addEventListener("click", () => handlers.onStop?.());
  // Delegated on the list container: survives every repaint of the rows.
  const openLine = (e) => {
    const row = e.target.closest("[data-open]");
    if (!row || !canOpenLineDetail(live.lines.get(row.dataset.open))) return;
    e.preventDefault();
    handlers.onOpenLine?.(row.dataset.open);
  };
  $("live-lines")?.addEventListener("click", openLine);
  $("live-lines")?.addEventListener("keydown", (e) => {
    if (e.key === "Enter" || e.key === " ") openLine(e);
  });
  $("live-filters")?.addEventListener("click", (e) => {
    const b = e.target.closest("[data-f]");
    if (!b) return;
    live.filter = b.dataset.f;
    paint();
  });
}

/** A new run starts: reset the live state (rows come with the first line statuses). */
export function startLiveRun({ runId = null, account = "", positions = [], parallelism = null, model = "" } = {}) {
  live = { ...emptyLive(), runId, account, startedAt: Date.now(), parallelism, model };
  setLiveRunContext(positions);
  startAgeTimer();
  schedulePaint();
}

/** Account and run id of the live run (account known after run start). */
export function setLiveRunIdentity({ runId, account }) {
  if (runId) live.runId = runId;
  if (account) live.account = account;
  schedulePaint();
}

/** Position names (and watchlist lines) for the live list. */
export function setLiveRunContext(positions) {
  for (const p of Array.isArray(positions) ? positions : []) {
    const t = String(p?.ticker || "").toUpperCase();
    if (t && !live.names.has(t)) live.names.set(t, String(p?.nom || p?.name || ""));
  }
}

/** Summary of the live run (sidebar row, workspace header, overlay) — from the progress model. */
export function getLiveSummary() {
  const lines = linesOf(live.progress);
  const stage = live.ended === "completed" ? "done" : live.stripStage;
  const eta = estimateRemainingMs({ total: lines.total, finished: lines.finished, firstStartAt: live.firstStartAt, now: Date.now(), stage });
  return {
    runId: live.runId, account: live.account, active: activeRunInProgress, ended: live.ended,
    done: lines.finished, total: lines.total, lines, latestDone: live.latestDone,
    startedAt: live.startedAt, eta: live.ended ? "" : formatEta(eta),
  };
}

function nameOf(ticker) {
  return live.names.get(ticker) || ticker;
}

function applyLine(ticker, raw, authoritative) {
  const t = String(ticker || "").toUpperCase();
  if (!t) return;
  const now = Date.now();
  const { entry, transition } = reduceLine(live.lines.get(t), raw, { at: now, authoritative });
  live.lines.set(t, entry);
  if (!authoritative) live.lastEventAt = now;
  if (entry.state !== "wait" && live.firstStartAt == null) live.firstStartAt = now;
  if (transition === "done") {
    live.latestDone = nameOf(t);
    live.journal = pushJournal(live.journal, entry.checked ? journal.lineChecked(nameOf(t), now) : journal.lineDone(nameOf(t), entry.signal, entry.conviction, now));
  }
  if (transition === "retry") live.journal = pushJournal(live.journal, journal.lineRetry(nameOf(t), now));
  if (transition === "fail") live.journal = pushJournal(live.journal, journal.lineFailed(nameOf(t), now));
}

/** Authoritative polled snapshot of every line (run.progress). */
export function renderLivePositions(lineStatus) {
  if (!lineStatus || typeof lineStatus !== "object") return;
  for (const [ticker, raw] of Object.entries(lineStatus)) applyLine(ticker, raw, true);
  schedulePaint();
}

/** One line's push event (line-progress / line-done) — never moves a line back. */
export function updateSingleLineProgress(ticker, lineStatus) {
  applyLine(ticker, lineStatus, false);
  schedulePaint();
}

/**
 * The run progress model (push or poll). The newest `seq` of the run wins;
 * stage transitions are journaled once.
 */
export function applyRunProgress(model) {
  if (live.runId && model?.run_id && model.run_id !== live.runId) return;
  const before = live.progress;
  const next = acceptProgress(before, model);
  if (next === before) return;
  live.progress = next;
  const now = Date.now();
  const was = before?.stage || "collect";
  // Collection is pipelined with the analysis (the watchlist joins mid-run):
  // it is done when every known line is collected, whatever the stage.
  const lines = linesOf(next);
  if (lines.total && collectedOf(lines) === lines.total && live.collectedTotal !== lines.total) {
    live.collectedTotal = lines.total;
    live.collectEndAt = now;
    live.journal = pushJournal(live.journal, journal.collectionDone(lines, now));
  }
  if (next.reprise_lines && next.reprise_lines !== before?.reprise_lines) {
    live.journal = pushJournal(live.journal, journal.repriseStarted(next.reprise_lines, now));
  }
  if (was !== "synthesis" && next.stage === "synthesis") live.journal = pushJournal(live.journal, journal.synthesisStarted(now));
  // A failed run keeps the strip on the stage it stopped in.
  if (next.stage !== "failed") live.stripStage = next.stage;
  schedulePaint();
}

/**
 * One live activity of the engine (`alfred://run-activity`): `line` is a
 * ticker, `__synthesis__`, or "" for batch-level text.
 */
export function noteLiveActivity(line, label) {
  const described = describeActivity(label);
  if (!described) return;
  const now = Date.now();
  const t = String(line || "").toUpperCase();
  live.activity = { line: t, ...described, at: now };
  live.lastEventAt = now;
  if (t && t !== "__SYNTHESIS__") live.lineActivity.set(t, { ...described, at: now });
  scheduleActivityPaint();
}

/** A narration from the run narrator. */
export function addNarration(message) {
  const entry = journal.narration(message, Date.now());
  if (!entry.text) return;
  live.narration = entry;
  live.journal = pushJournal(live.journal, entry);
  schedulePaint();
}

/** The run ended: keep the finished lines, offer « Voir le résultat ». */
export function endLiveRun(kind) {
  if (!live.runId && !live.lines.size) return;
  live.ended = kind;
  stopAgeTimer();
  const now = Date.now();
  if (kind === "completed") {
    live.stripStage = "done";
    live.journal = pushJournal(live.journal, journal.runDone(now));
  } else if (kind === "aborted") {
    live.journal = pushJournal(live.journal, journal.runStopped(now));
  } else {
    live.journal = pushJournal(live.journal, journal.runFailed(now));
  }
  schedulePaint();
}

/** True while the run of `account` is going. */
export function isLiveRunFor(account) {
  return Boolean(account) && activeRunInProgress && live.account === account;
}

/** Amber chip when the narrator degraded (P0-2). */
export function setNarrationDegradedBadge(visible, reason) {
  const node = $("run-narration-status");
  if (!node) return;
  node.textContent = visible ? `Narration en pause${reason ? ` (${reason})` : ""} : l'analyse continue` : "";
  node.classList.toggle("hidden", !visible);
}

// ── Painting ─────────────────────────────────────────────────────────────

function scheduleActivityPaint() {
  if (activityPaintTimer) return;
  activityPaintTimer = setTimeout(() => {
    activityPaintTimer = null;
    paintActivity();
  }, ACTIVITY_PAINT_MS);
}

/** The age of the last event is real time: refresh it every second while the run goes. */
function startAgeTimer() {
  stopAgeTimer();
  ageTimer = setInterval(paintActivity, 1000);
}

function stopAgeTimer() {
  if (ageTimer) clearInterval(ageTimer);
  ageTimer = null;
}

function activityWho(line) {
  if (line === "__SYNTHESIS__") return "Synthèse du plan";
  if (!line) return "Analyse des lignes";
  return live.names.get(line) || line;
}

const IN_FLIGHT = new Set(["collect", "analyze", "retry"]);

/** Activity text of a line in flight (latest of the activity stream and its status label). */
function lineActivityText(ticker, entry) {
  if (!IN_FLIGHT.has(entry.state)) return "";
  const act = live.lineActivity.get(ticker);
  return (act || describeActivity(entry.progress))?.text || "";
}

/** « En direct » strip + per-line activity — only these nodes, no list rebuild. */
function paintActivity() {
  const strip = $("live-activity");
  if (strip) {
    const running = activeRunInProgress && live.ended === null;
    strip.classList.toggle("hidden", !running);
    if (running) {
      const now = Date.now();
      const act = live.activity;
      const quiet = isActivityQuiet(live.lastEventAt, now);
      strip.classList.toggle("quiet", quiet);
      strip.dataset.kind = act?.kind || "";
      strip.querySelector("[data-who]").textContent = act ? activityWho(act.line) : "";
      strip.querySelector("[data-what]").textContent = act ? act.text : "en attente du premier signal du moteur…";
      const age = live.lastEventAt == null ? "" : activityAgeLabel(now - live.lastEventAt);
      strip.querySelector("time").textContent = quiet ? `aucun signal ${age.replace("il y a", "depuis")}` : age;
      if (act && strip.dataset.at !== String(act.at)) {
        strip.dataset.at = String(act.at);
        strip.classList.remove("beat");
        void strip.offsetWidth; // restart the pulse: one beat per real event
        strip.classList.add("beat");
      }
    }
  }
  document.querySelectorAll("#live-lines [data-act-line]").forEach((node) => {
    const t = node.dataset.actLine;
    const entry = live.lines.get(t);
    const text = entry ? lineActivityText(t, entry) : "";
    if (node.textContent !== text) node.textContent = text;
  });
}

function schedulePaint() {
  if (paintQueued) return;
  paintQueued = true;
  requestAnimationFrame(() => {
    paintQueued = false;
    paint();
  });
}

function stageHtml(s) {
  const width = s.indeterminate ? 35 : s.pct;
  return `<div class="stg ${s.source === "data" ? "d" : "a"} ${s.status === "next" ? "" : s.status}">
    <div class="t">${s.source === "data" ? "◧" : "✦"} ${escapeHtml(s.title)} <span>${escapeHtml(s.count)}</span></div>
    <div class="track${s.indeterminate ? " indet" : ""}"><div style="width:${width}%"></div></div>
    <small>${escapeHtml(s.note)}</small></div>`;
}

function lineHtml(ticker, entry) {
  const st = LINE_STATES[entry.state === "done" && entry.checked ? "checked" : entry.state];
  const open = canOpenLineDetail(entry);
  let right;
  if (entry.state === "done") {
    right = `${signalChipHtml(entry.signal) || '<span class="chip quiet">Terminée</span>'}<span class="num">${clockLabel(entry.doneAt)}</span>`;
  } else if (entry.state === "fail") {
    right = `<span title="${escapeHtml(entry.error)}">Échec</span>`;
  } else {
    right = `<span>${escapeHtml(st.label)}</span>`;
  }
  const name = live.names.get(ticker);
  const attrs = open
    ? ` data-open="${escapeHtml(ticker)}" role="button" tabindex="0" title="Voir le détail de ${escapeHtml(name || ticker)}"`
    : "";
  const act = IN_FLIGHT.has(entry.state)
    ? `<div class="act" data-act-line="${escapeHtml(ticker)}">${escapeHtml(lineActivityText(ticker, entry))}</div>`
    : "";
  const tone = entry.state === "done" ? ` tone-${signalTone(entry.signal)}` : "";
  return `<div class="ln st-${entry.state}${tone}${open ? " open" : ""}"${attrs}><span class="ic" aria-hidden="true">${st.icon}</span>
    <div class="nm"><b>${escapeHtml(ticker)}</b>${name ? `<div>${escapeHtml(name)}</div>` : ""}${act}</div>
    <div class="right">${right}</div></div>`;
}

/** Thin bar above the app: the share of finished lines of the running analysis. */
function paintTopBar() {
  const bar = $("top-bar-progress");
  const fill = $("top-bar-progress-fill");
  if (!bar || !fill) return;
  const lines = linesOf(live.progress);
  const running = activeRunInProgress && live.ended === null;
  bar.classList.toggle("hidden", !running);
  fill.style.width = `${running && lines.total ? Math.round((lines.finished / lines.total) * 100) : 0}%`;
}

function paint() {
  const lines = [...live.lines.entries()];
  const stage = live.ended === "completed" ? "done" : live.stripStage;
  const collectionMs = live.collectEndAt && live.startedAt ? live.collectEndAt - live.startedAt : null;
  const strip = buildStageStrip({ stage, progress: live.progress, collectionMs, model: live.model, parallelism: live.parallelism });
  const stagesNode = $("live-stages");
  if (stagesNode) stagesNode.innerHTML = strip.map(stageHtml).join("");

  const countNode = $("live-count");
  if (countNode) countNode.textContent = liveCountText(live.progress);
  $("live-stop")?.classList.toggle("hidden", !activeRunInProgress || live.ended !== null);

  const now = $("live-narr-now");
  if (now && live.narration) {
    now.classList.remove("empty");
    now.querySelector("p").textContent = live.narration.text;
    now.querySelector("small").textContent = `${clockLabel(live.narration.at)} · mise à jour toutes les 30 s`;
  }
  const feed = $("live-journal");
  if (feed) {
    feed.innerHTML = live.journal.map((e) => `<li><time>${clockLabel(e.at)}</time><span class="${e.kind === "narr" ? "" : `evt ${e.tone || ""}`}">${
      e.kind === "narr" ? `✦ ${escapeHtml(e.text)}` : `${e.name ? `<b>${escapeHtml(e.name)}</b> ` : ""}${escapeHtml(e.text)}`}</span></li>`).join("");
  }
  const counts = filterCounts(live.progress);
  const filters = $("live-filters");
  if (filters) {
    filters.innerHTML = LINE_FILTERS.map((f) => `<button type="button" data-f="${f.key}" aria-pressed="${live.filter === f.key}">${f.label} · ${counts[f.key]}</button>`).join("");
  }
  const list = $("live-lines");
  if (list) {
    const shown = lines.filter(([, e]) => matchesFilter(e.state, live.filter));
    list.innerHTML = shown.length
      ? shown.map(([t, e]) => lineHtml(t, e)).join("")
      : `<p class="panel-empty">${lines.length ? "Aucune ligne dans ce filtre." : "Alfred récupère la liste de tes lignes…"}</p>`;
  }
  paintTopBar();
  paintActivity();
  handlers.onChange?.(getLiveSummary());
}
