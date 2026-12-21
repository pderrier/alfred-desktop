/**
 * OAuth-availability proposal banner policy — pure, shared by the splash
 * bootstrap (`app-bootstrap.js`) and the unit tests.
 *
 * A *non-blocking* proposal: it never switches the user. It nudges two
 * paid paths back to the ChatGPT subscription:
 *
 *   1. `llm_backend === "native"` on the API key while the codex CLI holds a
 *      usable ChatGPT login → `propose-native-to-codex`.
 *   2. `llm_backend === "codex"` on an API key the user chose, with the
 *      ChatGPT login kept in `~/.codex/auth.json.oauth.bak` →
 *      `propose-restore-oauth`.
 *
 * Nothing here reacts to a usage limit: a limited plan is shown as « Limite
 * d'usage atteinte » (llm-usage-view.js) and billing only moves to the API
 * key when the user asks for it, for one analysis.
 *
 * Inputs:
 *   - `llmBackend`              current backend setting
 *   - `codexCurrentAuth`        codex CLI's auth.json mode ("chatgpt"|"apikey"|"none")
 *   - `hasOauthBackup`          true iff `~/.codex/auth.json.oauth.bak` exists
 *   - `oauthProbeOk`            native: the codex ChatGPT login is usable
 *                                 (usage status `ok` on credential `chatgpt`);
 *                               codex: the codex connection is usable
 *   - `dismissedUntilMs`        epoch-ms threshold; while `> nowMs`, skip
 *   - `permanentlyDismissed`    true iff the user clicked "Ne plus proposer"
 *   - `nowMs`                   current epoch-ms (injected for testability)
 *
 * @param {{
 *   llmBackend: "codex"|"native",
 *   codexCurrentAuth?: "chatgpt"|"apikey"|"none",
 *   hasOauthBackup?: boolean,
 *   oauthProbeOk?: boolean,
 *   dismissedUntilMs?: number,
 *   permanentlyDismissed?: boolean,
 *   nowMs?: number,
 * }} input
 * @returns {{ kind: "none"|"propose-native-to-codex"|"propose-restore-oauth" }}
 */
export function decideOauthProposal(input) {
  const {
    llmBackend,
    codexCurrentAuth,
    hasOauthBackup,
    oauthProbeOk,
    dismissedUntilMs,
    permanentlyDismissed,
    nowMs,
  } = input || {};

  if (permanentlyDismissed === true) return { kind: "none" };
  if ((Number(dismissedUntilMs) || 0) > (Number(nowMs) || 0)) return { kind: "none" };
  if (oauthProbeOk !== true) return { kind: "none" };

  if (llmBackend === "native") return { kind: "propose-native-to-codex" };

  // codex + API key with the ChatGPT login kept aside: offer to restore it.
  // codex + chatgpt is already optimal; codex + API key without a backup
  // would need a full browser sign-in (Settings), out of scope for a banner.
  if (llmBackend === "codex" && codexCurrentAuth === "apikey" && hasOauthBackup === true) {
    return { kind: "propose-restore-oauth" };
  }
  return { kind: "none" };
}
