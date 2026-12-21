/**
 * ChatGPT plan usage limit — what the splash row, the account pill/popover,
 * Settings and « Lancer une analyse » show and offer.
 *
 * The state comes from `llm_usage_status_local` (Rust `llm_usage`, never a
 * model call): `{ state: "ok"|"limited"|"signed_out"|"unavailable",
 * engine, credential, resets_at_ms, reason }`.
 *
 * A limited plan is NOT a lost connection: the connection stays
 * « connecté », the limit is its own amber state, and nothing switches
 * billing on its own. When an analysis cannot start, the user may bill that
 * one analysis to the saved API key (explicit choice), or add a key in
 * Settings.
 *
 * Pure: no DOM, no bridge; `nowMs` is injected for tests.
 */

export const USAGE_COPY = Object.freeze({
  limited: "Limite d'usage atteinte",
  /** « de retour vers 19:49 » / « de retour le 27/12 vers 21:27 ». */
  backAt: (when) => `de retour ${when}`,
  limitedHint:
    "Ton abonnement ChatGPT a atteint sa limite d'usage. Tes analyses passées, la synthèse et les ordres restent consultables.",
  runBlockedTitle: "Limite d'usage atteinte",
  runBlockedBody: (when) =>
    when
      ? `Ton abonnement ChatGPT a atteint sa limite d'usage : une nouvelle analyse pourra démarrer ${when}.`
      : "Ton abonnement ChatGPT a atteint sa limite d'usage : une nouvelle analyse pourra démarrer quand elle sera rétablie.",
  runBlockedButton: (back) => (back ? `Limite d'usage atteinte · ${back}` : "Limite d'usage atteinte"),
  useApiKey: "Utiliser ma clé API pour cette analyse (facturé à l'usage)",
  useApiKeyNote: "Seule cette analyse est facturée sur ta clé API OpenAI ; ton abonnement ChatGPT reste ta connexion.",
  addApiKey: "Ajouter une clé API dans les réglages",
  addApiKeyNote: "Une clé API OpenAI (facturée à l'usage) permet de lancer une analyse sans attendre.",
  close: "Fermer",
  apiKeyRunStatus: "Cette analyse sera facturée à l'usage sur ta clé API OpenAI.",
  startupToast: (back) =>
    back
      ? `Limite d'usage ChatGPT atteinte — ${back}. Tes analyses passées restent consultables.`
      : "Limite d'usage ChatGPT atteinte. Tes analyses passées restent consultables.",
});

const pad = (n) => String(n).padStart(2, "0");

/**
 * When the limit lifts, in local time: « vers 19:49 » today, « demain vers
 * 08:10 », else « le 27/12 vers 21:27 ». Empty when unknown.
 */
export function formatResetWhen(resetsAtMs, nowMs = Date.now()) {
  const at = Number(resetsAtMs);
  if (!Number.isFinite(at) || at <= 0) return "";
  const reset = new Date(at);
  const now = new Date(nowMs);
  const hhmm = `${pad(reset.getHours())}:${pad(reset.getMinutes())}`;
  const dayKey = (d) => `${d.getFullYear()}-${d.getMonth()}-${d.getDate()}`;
  if (dayKey(reset) === dayKey(now)) return `vers ${hhmm}`;
  const tomorrow = new Date(now);
  tomorrow.setDate(now.getDate() + 1);
  if (dayKey(reset) === dayKey(tomorrow)) return `demain vers ${hhmm}`;
  return `le ${pad(reset.getDate())}/${pad(reset.getMonth() + 1)} vers ${hhmm}`;
}

/**
 * View of a usage status.
 *
 * @param {object|null} status `llm_usage_status_local` result (unwrapped)
 * @param {number} [nowMs]
 * @returns {{ limited: boolean, resetsAtMs: number|null, when: string,
 *             back: string, label: string, detail: string }}
 *   `when`: « vers HH:MM » ("" when unknown); `back`: « de retour vers
 *   HH:MM »; `label`: the short
 *   state text (« Limite d'usage atteinte · de retour vers 19:49 »).
 */
export function describeUsage(status, nowMs = Date.now()) {
  const resetsAtMs = Number(status?.resets_at_ms) || null;
  // A known reset that has passed: the limit is over (a re-read confirms).
  const limited = status?.state === "limited" && !(resetsAtMs && resetsAtMs <= nowMs);
  if (!limited) return { limited: false, resetsAtMs: null, when: "", back: "", label: "", detail: "" };
  const when = formatResetWhen(resetsAtMs, nowMs);
  const back = when ? USAGE_COPY.backAt(when) : "";
  return {
    limited: true,
    resetsAtMs,
    when,
    back,
    label: back ? `${USAGE_COPY.limited} · ${back}` : USAGE_COPY.limited,
    detail: USAGE_COPY.limitedHint,
  };
}

/**
 * Can « Lancer une analyse » start one now?
 *
 * @param {{ usage: ReturnType<typeof describeUsage>, savedApiKey?: string,
 *           apiKeyChosen?: boolean }} input
 *   `apiKeyChosen`: the user already chose to bill this analysis to the key.
 * @returns {{ canStart: true, credential: "account"|"api_key" }
 *          | { canStart: false, offer: "use-api-key"|"add-api-key", message: string }}
 */
export function decideRunStart({ usage, savedApiKey, apiKeyChosen } = {}) {
  if (!usage?.limited) return { canStart: true, credential: "account" };
  const hasKey = String(savedApiKey || "").trim().length > 0;
  if (apiKeyChosen === true && hasKey) return { canStart: true, credential: "api_key" };
  return {
    canStart: false,
    offer: hasKey ? "use-api-key" : "add-api-key",
    message: USAGE_COPY.runBlockedBody(usage.when),
  };
}

/** Run failures that mean the ChatGPT plan's usage limit (codex / native). */
const USAGE_LIMIT_ERROR_CODES = new Set(["codex_usage_limit", "chatgpt_usage_limit"]);

/** Whether a run error code is the plan's usage limit (→ re-read the usage). */
export function isUsageLimitError(code) {
  return USAGE_LIMIT_ERROR_CODES.has(String(code || ""));
}

/** Run option billing one analysis to the saved API key (Rust `llm_usage`). */
export function runCredentialOption(credential) {
  return credential === "api_key" ? { llm_credential: "api_key" } : {};
}

/**
 * Delay before re-reading a limited status: just after the known reset
 * (+30 s), capped at 1 h so a long weekly limit still refreshes; 15 min
 * when the reset is unknown. `null` when not limited.
 */
export function usageRecheckDelayMs(usage, nowMs = Date.now()) {
  if (!usage?.limited) return null;
  const hour = 60 * 60 * 1000;
  if (!usage.resetsAtMs) return 15 * 60 * 1000;
  return Math.min(Math.max(usage.resetsAtMs - nowMs + 30_000, 30_000), hour);
}
