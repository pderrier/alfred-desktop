/**
 * Live run view model — pure state for « Pendant l'analyse »: per-line status
 * (monotonic), the run progress model (stage + counts, computed in Rust) and
 * what every indicator derives from it (stage strip, counter, filters, ETA),
 * the run journal (narrations + structured events) and the visibility of the
 * run-progress popups.
 *
 * No DOM, relative imports only: unit-tested in test/live-run-model.test.js.
 * The DOM renderer is shell-live-run.js.
 */

import { lineStatusRank } from "./line-status-policy.js";
import { signalLabel, convictionLabel } from "./signal-view.js";

// ── Per-line status ──────────────────────────────────────────────────────

/** View states of a line, in lifecycle order (retry sits with analyze). */
export const LINE_STATES = Object.freeze({
  wait: { icon: "·", label: "En attente" },
  collect: { icon: "◧", label: "Collecte des données" },
  analyze: { icon: "✦", label: "Analyse en cours" },
  retry: { icon: "↻", label: "Nouvelle tentative" },
  done: { icon: "✓", label: "Terminée" },
  checked: { icon: "✓", label: "Vérifiée, analyse conservée" },
  fail: { icon: "!", label: "Échec" },
});

/** Ordering inside the backend's in-flight rank: wait < collect < analyze = retry. */
const IN_FLIGHT_ORDER = { wait: 0, collect: 1, analyze: 2, retry: 2 };

const BACKEND_STATUS = {
  waiting: "wait",
  queued: "wait",
  pending: "wait",
  collecting: "collect",
  analyzing: "analyze",
  repairing: "retry",
  done: "done",
  completed: "done",
  failed: "fail",
  aborted: "fail",
};

const VIEW_TO_BACKEND = { wait: "waiting", collect: "collecting", analyze: "analyzing", retry: "repairing", done: "done", fail: "failed" };

function rawStatus(raw) {
  return typeof raw === "object" && raw !== null ? String(raw.status || "") : String(raw || "");
}

function rawProgress(raw) {
  return typeof raw === "object" && raw !== null ? String(raw.progress || "") : "";
}

/**
 * View state of a backend line status. A batch retry (`analyzing` with a
 * « retry n/N… » progress) is a retry too.
 */
export function toLineState(raw) {
  const status = rawStatus(raw).trim().toLowerCase();
  const state = BACKEND_STATUS[status] || "wait";
  if (state === "analyze" && /^retry\b/i.test(rawProgress(raw).trim())) return "retry";
  return state;
}

/** True when moving a line from view state `from` to `to` goes backwards. */
export function isBackwards(from, to) {
  const a = lineStatusRank(VIEW_TO_BACKEND[from] || "waiting");
  const b = lineStatusRank(VIEW_TO_BACKEND[to] || "waiting");
  if (b !== a) return b < a;
  if (a > 0) return false; // done → done, fail → fail: same rank, not backwards
  return (IN_FLIGHT_ORDER[to] ?? 0) < (IN_FLIGHT_ORDER[from] ?? 0);
}

/**
 * Apply one status observation to a line entry. Monotonic: an out-of-order
 * push event never moves a line backwards (v0.4.18 rank policy). A polled
 * `line_status` snapshot is `authoritative` — it carries explicit backend
 * reopens (targeted re-analysis) and is applied as is.
 *
 * @returns {{entry: object, transition: "done"|"fail"|"retry"|null}}
 */
export function reduceLine(prev, raw, { at = Date.now(), authoritative = false } = {}) {
  const base = prev || { state: "wait", progress: "", error: "", signal: "", conviction: "", startedAt: null, doneAt: null };
  const next = toLineState(raw);
  if (!authoritative && isBackwards(base.state, next)) return { entry: base, transition: null };

  const rec = typeof raw === "object" && raw !== null ? raw.recommendation || null : null;
  const entry = {
    ...base,
    state: next,
    progress: next === "done" || next === "wait" ? "" : rawProgress(raw),
    error: next === "fail" ? String((typeof raw === "object" && raw?.error) || base.error || "") : "",
    startedAt: base.startedAt ?? (next !== "wait" ? at : null),
  };
  // Card kept after a light check (`{status: "done", checked: true}`).
  if (next === "done") entry.checked = base.checked || raw?.checked === true;
  if (rec?.signal) entry.signal = String(rec.signal);
  if (rec?.conviction) entry.conviction = String(rec.conviction);
  let transition = null;
  if (next !== base.state) {
    if (next === "done") { entry.doneAt = at; transition = "done"; }
    else if (next === "fail") { entry.doneAt = at; transition = "fail"; }
    else if (next === "retry") transition = "retry";
    if (next !== "done" && next !== "fail") entry.doneAt = null;
  }
  return { entry, transition };
}

/** Line filters of the live list. */
export const LINE_FILTERS = Object.freeze([
  { key: "all", label: "Toutes" },
  { key: "active", label: "En cours" },
  { key: "done", label: "Terminées" },
  { key: "wait", label: "En attente" },
]);

const ACTIVE = new Set(["collect", "analyze", "retry"]);

/** Does a line in view state `state` show under `filter`? */
export function matchesFilter(state, filter) {
  if (filter === "active") return ACTIVE.has(state);
  if (filter === "done") return state === "done" || state === "fail";
  if (filter === "wait") return state === "wait";
  return true;
}

// ── Run progress (the one model, computed in Rust) ───────────────────────
//
// `alfred://run-progress` and the status poll carry the same object, built by
// `run_progress.rs`: `{ run_id, seq, stage, reprise_lines, lines }` with
// stage `collect → lines → synthesis → done | failed` (monotonic) and
// `lines = { total, positions, watchlist, waiting, collecting, analyzing,
// finished, failed, checked }`. Every indicator reads it; none derives its own stage
// or count from raw line events.

/** Stages of the strip, in order (+ `failed`, terminal). */
export const STAGES = Object.freeze(["collect", "lines", "synthesis", "done"]);

const EMPTY_LINES = Object.freeze({ total: 0, positions: 0, watchlist: 0, waiting: 0, collecting: 0, analyzing: 0, finished: 0, failed: 0, checked: 0 });

/** Line counts of a model (zeros when none yet). */
export function linesOf(progress) {
  return { ...EMPTY_LINES, ...(progress?.lines || {}) };
}

/**
 * Keep the newest model of a run: a model of another run replaces it, an
 * older `seq` (a poll answer computed before a push event) never rolls the
 * view back.
 */
export function acceptProgress(current, next) {
  if (!next || typeof next !== "object" || !STAGES.concat("failed").includes(next.stage)) return current;
  if (!current || current.run_id !== next.run_id) return next;
  return Number(next.seq) > Number(current.seq) ? next : current;
}

/** « 36 lignes (31 positions + 5 watchlist) », « 12 lignes » — mirror of `run_progress::line_count_label`. */
export function lineCountLabel(lines) {
  const l = { ...EMPTY_LINES, ...(lines || {}) };
  const total = `${l.total} ligne${l.total > 1 ? "s" : ""}`;
  return l.watchlist ? `${total} (${l.positions} position${l.positions > 1 ? "s" : ""} + ${l.watchlist} watchlist)` : total;
}

/** Lines collected so far (past `waiting` / `collecting`). */
export function collectedOf(lines) {
  return Math.max(0, lines.total - lines.waiting - lines.collecting);
}

/** « 23/36 lignes (31 positions + 5 watchlist) · 12 vérifiées · 1 en échec » — the live counter ("" before any line). */
export function liveCountText(progress) {
  const l = linesOf(progress);
  if (!l.total) return "";
  const checked = l.checked ? ` · ${l.checked} vérifiée${l.checked > 1 ? "s" : ""}` : "";
  return `${l.finished}/${lineCountLabel(l)}${checked}${l.failed ? ` · ${l.failed} en échec` : ""}`;
}

/** Counts of the line filters (`LINE_FILTERS` keys), from the model. */
export function filterCounts(progress) {
  const l = linesOf(progress);
  return { all: l.total, active: l.collecting + l.analyzing, done: l.finished, wait: l.waiting };
}

// ── ETA ──────────────────────────────────────────────────────────────────

/** Allowance for the synthesis turn once every line is done (ms). */
export const SYNTHESIS_ALLOWANCE_MS = 90_000;

/**
 * Remaining time of the run, from the observed line throughput (lines
 * finished per elapsed ms since the first line started — parallelism is
 * already in the throughput). `null` until the first line finishes.
 */
export function estimateRemainingMs({ total, finished, firstStartAt, now, stage }) {
  if (stage === "done" || stage === "failed") return 0;
  if (stage === "synthesis") return SYNTHESIS_ALLOWANCE_MS;
  if (!total || !finished || !Number.isFinite(firstStartAt) || now <= firstStartAt) return null;
  const perLine = (now - firstStartAt) / finished;
  return Math.max(0, total - finished) * perLine + SYNTHESIS_ALLOWANCE_MS;
}

/** « ≈ 4 min restantes », « moins d'une minute »… ("" when unknown). */
export function formatEta(ms) {
  if (ms === null || ms === undefined || !Number.isFinite(ms)) return "";
  if (ms <= 0) return "terminée";
  if (ms < 60_000) return "moins d'une minute";
  return `≈ ${Math.round(ms / 60_000)} min restantes`;
}

/** « 1 min 50 », « 45 s » — duration of a finished stage. */
export function formatDuration(ms) {
  if (!Number.isFinite(ms) || ms < 0) return "";
  const s = Math.round(ms / 1000);
  if (s < 60) return `${s} s`;
  const m = Math.floor(s / 60);
  const rest = s % 60;
  return rest ? `${m} min ${String(rest).padStart(2, "0")}` : `${m} min`;
}

/**
 * Descriptors of the three stage cards, from the run progress model. One
 * stage is current; the collection card keeps its own count (the watchlist
 * is collected while lines are analysed) without becoming current again.
 * @param {{stage: string, progress: object|null, collectionMs?: number|null,
 *   model?: string, parallelism?: number|null}} input — `stage` is the strip
 *   stage (`failed` shows the stage the run stopped in)
 */
export function buildStageStrip({ stage, progress, collectionMs = null, model = "", parallelism = null }) {
  const idx = Math.max(0, STAGES.indexOf(stage || "collect"));
  const status = (i) => (idx > i ? "done" : idx === i ? "cur" : "next");
  const l = linesOf(progress);
  const collected = collectedOf(l);
  const pct = (a, b) => (b > 0 ? Math.round((a / b) * 100) : 0);
  const collectingOn = idx > 0 && collected < l.total;
  const reprise = idx === 1 && progress?.reprise_lines ? progress.reprise_lines : 0;
  const analysisNote = [model, parallelism ? `${parallelism} en parallèle` : ""].filter(Boolean).join(" · ");
  return [
    {
      key: "collect", source: "data", title: "Collecte", status: status(0),
      count: l.total ? `${collected}/${l.total}` : "",
      pct: pct(collected, l.total),
      note: [
        "Cours, fondamentaux, technique, news",
        collectingOn ? "se poursuit pendant l'analyse" : "",
        idx > 0 && !collectingOn && collectionMs >= 1000 ? formatDuration(collectionMs) : "",
      ].filter(Boolean).join(" · "),
    },
    {
      key: "lines", source: "ai", title: "Analyse des lignes", status: status(1),
      count: l.total ? `${l.finished}/${l.total}` : "",
      pct: idx > 1 ? 100 : pct(l.finished, l.total),
      note: reprise ? `Reprise de ${reprise} ligne${reprise > 1 ? "s" : ""} non couverte${reprise > 1 ? "s" : ""}` : analysisNote || "Une analyse par ligne",
    },
    {
      key: "synthesis", source: "ai", title: "Synthèse du plan", status: status(2),
      count: idx > 2 ? "prête" : idx === 2 ? "en cours" : "à venir",
      pct: idx > 2 ? 100 : 0,
      indeterminate: idx === 2,
      note: "Après la dernière ligne",
    },
  ];
}

// ── Journal ──────────────────────────────────────────────────────────────

export const JOURNAL_MAX = 200;

/** Journal entry builders — `name` is rendered bold, `text` follows it. */
export const journal = {
  narration: (message, at) => ({ at, kind: "narr", text: String(message || "").trim() }),
  lineDone: (name, signal, conviction, at) => {
    const conv = convictionLabel(conviction);
    const sig = signalLabel(signal);
    return { at, kind: "evt", tone: "ai", name, text: sig ? `terminé · ✦ ${sig}${conv ? ` (${conv})` : ""}` : "terminé" };
  },
  lineChecked: (name, at) => ({ at, kind: "evt", tone: "ai", name, text: "vérifiée · rien de neuf, son analyse est conservée" }),
  lineRetry: (name, at) => ({ at, kind: "evt", tone: "warn", name, text: "nouvelle tentative après une réponse incomplète" }),
  lineFailed: (name, at) => ({ at, kind: "evt", tone: "bad", name, text: "en échec · la ligne sera reprise à la prochaine analyse" }),
  collectionDone: (lines, at) => ({ at, kind: "evt", tone: "data", text: `◧ Collecte terminée · ${lineCountLabel(lines)}` }),
  repriseStarted: (count, at) => ({ at, kind: "evt", tone: "warn", text: `↻ Reprise de ${count} ligne${count > 1 ? "s" : ""} non couverte${count > 1 ? "s" : ""} avant la synthèse` }),
  synthesisStarted: (at) => ({ at, kind: "evt", tone: "ai", text: "✦ Toutes les lignes sont prêtes · synthèse du plan en cours" }),
  runStopped: (at) => ({ at, kind: "evt", tone: "warn", text: "Analyse arrêtée par toi · les lignes terminées sont conservées" }),
  runFailed: (at) => ({ at, kind: "evt", tone: "bad", text: "L'analyse s'est arrêtée sur une erreur · les lignes terminées sont conservées" }),
  runDone: (at) => ({ at, kind: "evt", tone: "ai", text: "✦ Synthèse prête · résultat disponible" }),
};

/** Prepend an entry (newest first), dropping consecutive duplicates. */
export function pushJournal(entries, entry) {
  if (!entry || (entry.kind === "narr" && !entry.text)) return entries;
  const last = entries[0];
  if (last && last.kind === entry.kind && last.text === entry.text && last.name === entry.name) return entries;
  return [entry, ...entries].slice(0, JOURNAL_MAX);
}

/** « 09:41 » clock label of a timestamp (local time). */
export function clockLabel(at) {
  const d = new Date(at);
  if (!Number.isFinite(d.getTime())) return "";
  return `${String(d.getHours()).padStart(2, "0")}:${String(d.getMinutes()).padStart(2, "0")}`;
}

// ── Live activity (alfred://run-activity, line progress labels) ─────────

/** No backend event for this long ⇒ the activity strip says so (ms). */
export const ACTIVITY_QUIET_MS = 45_000;

const quote = (s) => `« ${s} »`;

/**
 * What each Alfred tool does, in the user's words. A tool name never reaches
 * the screen; every tool of `tool_definitions()` (mcp_server.rs) has an entry
 * (pinned by test/live-activity.test.js).
 */
export const TOOL_LABELS = {
  get_run_context: "consulte le portefeuille",
  get_line_data: "charge les données de la ligne",
  get_line_dossier: "relit le dossier de la ligne",
  validate_recommendation: "vérifie la recommandation",
  validate_synthesis: "vérifie la synthèse",
  check_coverage: "vérifie qu'aucune ligne ne manque",
  finalize_report: "enregistre le rapport",
  persist_extracted_fundamentals: "met en mémoire les fondamentaux",
  persist_shared_insights: "retient ce qu'il a appris",
  persist_deep_news: "met en mémoire une actualité",
  ban_deep_news: "écarte une actualité hors sujet",
};
const UNKNOWN_TOOL_LABEL = "poursuit son travail";

/**
 * Backend progress labels (codex and native LLM clients, MCP tools) → the
 * live view's French wording, with a kind for the icon/tone:
 * `step` (a pipeline step), `think` (reasoning), `search` (web search),
 * `tool` (tool call), `write` (the model writes its answer), `stream`
 * (streamed text tail), `retry`. Unknown labels are shown as they are.
 * @returns {{kind: string, text: string}|null} null for an empty label
 */
export function describeActivity(label) {
  let s = String(label || "").trim().replace(/\.\.\./g, "…");
  if (!s) return null;
  const tail = s.match(/^…\s*(.+)$/s);
  if (tail) return { kind: "stream", text: quote(`…${tail[1].trim()}`) };
  s = s.replace(/…$/, "").trim();
  let m;
  if ((m = s.match(/^thinking:\s*(.*)$/s))) return { kind: "think", text: m[1] ? `réfléchit : ${quote(`…${m[1].trim()}`)}` : "réfléchit" };
  if ((m = s.match(/^writing \(([\d.]+)kB\)$/))) return { kind: "write", text: `rédige sa réponse (${m[1].replace(".", ",")} ko)` };
  if ((m = s.match(/^searching:\s*(.+)$/))) return { kind: "search", text: `recherche web : ${quote(m[1])}` };
  if ((m = s.match(/^web search \((\d+)\)$/))) return { kind: "search", text: `recherche web n° ${m[1]}` };
  if ((m = s.match(/^(?:calling |tool:)(.+)$/))) return { kind: "tool", text: TOOL_LABELS[m[1].trim()] || UNKNOWN_TOOL_LABEL };
  if ((m = s.match(/^refining analysis \(step (\d+)\)$/))) return { kind: "think", text: `affine l'analyse (étape ${m[1]})` };
  if ((m = s.match(/^round (\d+)$/))) return { kind: "step", text: `échange n° ${m[1]} avec le modèle` };
  if ((m = s.match(/^retry (\d+)\/(\d+)$/))) return { kind: "retry", text: `nouvelle tentative ${m[1]}/${m[2]}` };
  if (/^fixing:/.test(s)) return { kind: "retry", text: "corrige sa fiche" };
  if ((m = s.match(/^banning noise:\s*(.+)$/))) return { kind: "step", text: `écarte une actualité hors sujet (${m[1]})` };
  const STEPS = {
    "writing recommendation": ["write", "rédige la recommandation"],
    "analyzing data": ["think", "analyse les données"],
    "evaluating fundamentals": ["think", "évalue les fondamentaux"],
    "assessing risks": ["think", "évalue les risques"],
    "searching the web": ["search", "recherche sur le web"],
    "loading context": ["step", "charge les données de la ligne"],
    "validating recommendation": ["step", "vérifie la recommandation"],
    "checking coverage": ["step", "vérifie qu'aucune ligne ne manque"],
    "synthesis validated — composing report": ["write", "synthèse validée, rédaction du rapport"],
    "persisting fundamentals": ["step", "enregistre les fondamentaux"],
    "sharing insights": ["step", "retient ce qu'il a appris"],
    "caching deep news": ["step", "met en mémoire l'actualité"],
    composing: ["write", "rédige"],
    "relit les nouvelles": ["step", "relit les nouvelles"],
  };
  const known = STEPS[s];
  return known ? { kind: known[0], text: known[1] } : { kind: "step", text: s };
}

/** « à l'instant », « il y a 12 s », « il y a 1 min 05 » — age of the last event. */
export function activityAgeLabel(ms) {
  if (!Number.isFinite(ms) || ms < 3000) return "à l'instant";
  const s = Math.floor(ms / 1000);
  if (s < 60) return `il y a ${s} s`;
  return `il y a ${Math.floor(s / 60)} min ${String(s % 60).padStart(2, "0")}`;
}

/** True when no backend event arrived for `ACTIVITY_QUIET_MS`. */
export function isActivityQuiet(lastAt, now) {
  return Number.isFinite(lastAt) && now - lastAt >= ACTIVITY_QUIET_MS;
}

/** A line of the live list opens its detail once its analysis is done. */
export function canOpenLineDetail(entry) {
  return entry?.state === "done";
}

// ── Workspace mode ───────────────────────────────────────────────────────

/**
 * Which view the workspace shows — decided by the run, never by the user:
 * the live view while the run of the account on screen is going and the run
 * on screen is that run; the result otherwise (the finished run, or an
 * earlier run picked from the history while a new one is going).
 * @param {{runActive: boolean, liveAccount: string, liveRunId: string|null,
 *   selectedAccount: string|null, selectedRunId: string|null}} input
 * @returns {"live"|"result"}
 */
export function workspaceModeFor({ runActive, liveAccount, liveRunId, selectedAccount, selectedRunId }) {
  if (!runActive || !liveAccount || selectedAccount !== liveAccount) return "result";
  if (selectedRunId && liveRunId && selectedRunId !== liveRunId) return "result";
  return "live";
}

/**
 * The run-progress popups of the Alfred overlay (narration, « N/M lignes
 * analysées », early-run stage toasts) repeat what the live view shows: they
 * appear only when the user does not see that view — another account, a
 * past run, the settings or a dialog over it, or the window minimised.
 * @param {{liveRunOnScreen: boolean, windowVisible: boolean}} input
 */
export function runProgressPopupAllowed({ liveRunOnScreen, windowVisible }) {
  return !(liveRunOnScreen && windowVisible);
}
