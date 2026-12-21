/**
 * Live run view model — pure state for « Pendant l'analyse »: per-line status
 * (monotonic), filters and counts, the three-stage strip with its ETA, and the
 * run journal (narrations + structured events).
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

/** Counts per filter + failures, for the filter chips and the header. */
export function countLines(lines) {
  const counts = { all: 0, active: 0, done: 0, wait: 0, fail: 0, finished: 0 };
  for (const line of lines) {
    counts.all += 1;
    if (ACTIVE.has(line.state)) counts.active += 1;
    if (line.state === "wait") counts.wait += 1;
    if (line.state === "done" || line.state === "fail") counts.done += 1;
    if (line.state === "fail") counts.fail += 1;
    if (line.state === "done") counts.finished += 1;
  }
  return counts;
}

// ── Stages ───────────────────────────────────────────────────────────────

/** Run stages of the strip, in order (+ terminal `end`). */
export const STAGES = Object.freeze(["collect", "analyze", "synth", "end"]);

const BACKEND_STAGE = {
  starting: "collect",
  finary_fetching: "collect",
  snapshot_received: "collect",
  enriching_market: "collect",
  collecting_data: "collect",
  collecting_market_data: "collect",
  collection: "collect",
  analyzing_lines: "analyze",
  analyzing_stale: "analyze",
  generating_watchlist: "analyze",
  line_analysis: "analyze",
  llm_generating: "synth",
  composing_report: "synth",
  synthesis: "synth",
  syncing_line_memory: "end",
  completed: "end",
  completed_degraded: "end",
  done: "end",
};

/** Strip stage of a backend orchestration stage ("" when unknown). */
export function toStage(backendStage) {
  return BACKEND_STAGE[String(backendStage || "").trim().toLowerCase()] || "";
}

/** Monotonic stage: never move the strip backwards within a run. */
export function advanceStage(current, next) {
  if (!next) return current || "collect";
  if (!current) return next;
  return STAGES.indexOf(next) > STAGES.indexOf(current) ? next : current;
}

/** Stage implied by the line statuses (any line analysing ⇒ analyze…). */
export function stageFromLines(lines, synthesisActive = false) {
  if (synthesisActive) return "synth";
  if (lines.some((l) => l.state !== "wait" && l.state !== "collect")) return "analyze";
  return lines.length > 0 ? "collect" : "";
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
  if (stage === "end") return 0;
  if (stage === "synth") return SYNTHESIS_ALLOWANCE_MS;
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
 * Descriptors of the three stage cards.
 * @param {{stage: string, lines: object[], collection: {completed?: number, total?: number}|null,
 *   collectionMs: number|null, model: string, parallelism: number|null}} input
 */
export function buildStageStrip({ stage, lines, collection, collectionMs = null, model = "", parallelism = null }) {
  const idx = STAGES.indexOf(stage || "collect");
  const status = (i) => (idx > i ? "done" : idx === i ? "cur" : "next");
  const counts = countLines(lines);
  const total = counts.all || collection?.total || 0;
  const collected = idx > 0 ? total : Math.min(collection?.completed ?? 0, total);
  const pct = (a, b) => (b > 0 ? Math.round((a / b) * 100) : 0);
  const analysisNote = [model, parallelism ? `${parallelism} en parallèle` : ""].filter(Boolean).join(" · ");
  return [
    {
      key: "collect", source: "data", title: "Collecte", status: status(0),
      count: total ? `${collected}/${total}` : "",
      pct: idx > 0 ? 100 : pct(collected, total),
      note: ["Cours, fondamentaux, technique, news", idx > 0 && collectionMs >= 1000 ? formatDuration(collectionMs) : ""].filter(Boolean).join(" · "),
    },
    {
      key: "analyze", source: "ai", title: "Analyse des lignes", status: status(1),
      count: total ? `${counts.done}/${total}` : "",
      pct: idx > 1 ? 100 : pct(counts.done, total),
      note: analysisNote || "Une analyse par ligne",
    },
    {
      key: "synth", source: "ai", title: "Synthèse du plan", status: status(2),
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
  lineRetry: (name, at) => ({ at, kind: "evt", tone: "warn", name, text: "nouvelle tentative après une réponse incomplète" }),
  lineFailed: (name, at) => ({ at, kind: "evt", tone: "bad", name, text: "en échec · la ligne sera reprise à la prochaine analyse" }),
  collectionDone: (lines, at) => ({ at, kind: "evt", tone: "data", text: `◧ Collecte terminée · ${lines} ligne${lines > 1 ? "s" : ""}` }),
  synthesisStarted: (at) => ({ at, kind: "evt", tone: "ai", text: "✦ Toutes les lignes sont analysées · synthèse du plan en cours" }),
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
