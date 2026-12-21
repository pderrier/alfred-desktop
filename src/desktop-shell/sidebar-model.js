/**
 * Sidebar account rows — pure helpers: the status line under each account
 * (« Analyse en cours · 7/14 », « Analysé il y a 3 h », « Jamais analysé »).
 * No DOM, relative imports only — unit-tested in test/sidebar-model.test.js.
 */

const MONTHS_ABBR = ["janv.", "févr.", "mars", "avr.", "mai", "juin", "juil.", "août", "sept.", "oct.", "nov.", "déc."];

/** « il y a 3 h », « le 22 juil. », « le 22 juil. 2025 » relative to `now`. */
export function relativeWhen(iso, now = Date.now()) {
  const t = new Date(iso).getTime();
  if (!Number.isFinite(t)) return "";
  const diff = Math.max(0, now - t);
  const minutes = Math.floor(diff / 60_000);
  if (minutes < 1) return "à l'instant";
  if (minutes < 60) return `il y a ${minutes} min`;
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return `il y a ${hours} h`;
  const d = new Date(t);
  const sameYear = d.getFullYear() === new Date(now).getFullYear();
  return `le ${d.getDate()} ${MONTHS_ABBR[d.getMonth()]}${sameYear ? "" : ` ${d.getFullYear()}`}`;
}

/**
 * Status of an account row.
 * @param {{runs?: object[]}} account account with its runs (newest first)
 * @param {{activeRunId?: string|null, progress?: {done: number, total: number}|null, now?: number}} live
 * @returns {{kind: "live"|"done"|"failed"|"never", text: string, pct?: number}}
 */
export function describeAccountStatus(account, { activeRunId = null, progress = null, now = Date.now() } = {}) {
  const runs = Array.isArray(account?.runs) ? account.runs : [];
  const live = activeRunId ? runs.find((r) => r.run_id === activeRunId) : null;
  if (live) {
    const total = progress?.total || 0;
    const done = Math.min(progress?.done || 0, total);
    return {
      kind: "live",
      text: total ? `Analyse en cours · ${done}/${total}` : "Analyse en cours",
      pct: total ? Math.round((done / total) * 100) : 0,
    };
  }
  const last = runs.find((r) => r.status !== "running") || null;
  if (!last) return { kind: "never", text: "Jamais analysé" };
  const when = relativeWhen(last.updated_at, now);
  if (last.status === "failed" || last.status === "aborted") {
    return { kind: "failed", text: `Analyse interrompue ${when}`.trim() };
  }
  return { kind: "done", text: `Analysé ${when}`.trim() };
}
