/**
 * "Connexion à OpenAI" — the user-facing choice of how Alfred reaches OpenAI.
 *
 * Four choices map onto the persisted backend facts (never new settings):
 *
 *   Moteur Codex (recommandé) — `llm_backend = "codex"`, the codex CLI drives
 *   the analysis; its own credential (`~/.codex/auth.json`) is either
 *     - codex_chatgpt : the ChatGPT login (`codex login`)
 *     - codex_apikey  : an API key (`codex login --with-api-key`)
 *   Bêta — moteur natif — `llm_backend = "native"`, Alfred calls OpenAI itself
 *     - native_chatgpt : Sign in with ChatGPT (SIWC registration `active`)
 *     - native_apikey  : the saved `openai_api_key`
 *
 * Pure: derivation, copy and the switch plan are side-effect free; the plan
 * is executed by `applyLlmConnectionPlan` with injected bridge calls.
 */

import { describeChatgptAuth } from "/desktop-shell/chatgpt-auth-view.js";

export const LLM_CONNECTION = Object.freeze({
  CODEX_CHATGPT: "codex_chatgpt",
  CODEX_APIKEY: "codex_apikey",
  NATIVE_CHATGPT: "native_chatgpt",
  NATIVE_APIKEY: "native_apikey",
});

const API_KEY_BILLING =
  "Facturée à l'usage sur ton compte développeur OpenAI (platform.openai.com), indépendamment de tout abonnement ChatGPT.";

export const LLM_CONNECTION_COPY = Object.freeze({
  title: "Connexion à OpenAI",
  codexSection: "Moteur Codex (recommandé)",
  codexIntro: "Le moteur éprouvé : l'outil Codex d'OpenAI se connecte et mène l'analyse.",
  betaSection: "Bêta — moteur d'analyse natif d'Alfred",
  betaIntro:
    "Sans dépendance à Codex : Alfred appelle OpenAI directement et apparaît comme sa propre application dans les réglages d'usage de ChatGPT. Encore en évaluation.",
  options: Object.freeze({
    codex_chatgpt: Object.freeze({
      title: "Abonnement ChatGPT",
      note: "Connecte-toi avec ton compte ChatGPT (Plus ou Pro) : les analyses utilisent ton abonnement.",
    }),
    codex_apikey: Object.freeze({ title: "Clé API OpenAI", note: API_KEY_BILLING }),
    native_chatgpt: Object.freeze({
      title: "Abonnement ChatGPT (connexion Alfred)",
      note: "Alfred se connecte lui-même à ton compte ChatGPT (Plus ou Pro).",
    }),
    native_apikey: Object.freeze({ title: "Clé API OpenAI", note: API_KEY_BILLING }),
  }),
  apiKeyMissing: "Saisis ta clé API OpenAI.",
  chatgptSignInFirst: "Connecte-toi d'abord avec « Se connecter avec ChatGPT ».",
  codexRestoreFailed: "Ta connexion ChatGPT n'a pas pu être restaurée : reconnecte-toi.",
  codexLogin: "Se connecter avec ChatGPT",
  codexLoginPending: "Connexion en cours…",
  validateKey: "Valider la clé",
  connected: "connecté",
  notConnected: "non connecté",
  codexConnected: "Connecté à ChatGPT via Codex.",
  codexSignInOnSave:
    "Enregistre ce choix pour te connecter : une fenêtre de ton navigateur va s'ouvrir.",
  savedSwitch: (connection) => `Connexion à OpenAI : ${llmConnectionLabel(connection)}.`,
});

/**
 * Fill the static copy of a "Connexion à OpenAI" block (Settings card or
 * splash selector) from `LLM_CONNECTION_COPY`: `data-llm-copy` (section
 * texts), `data-llm-title` / `data-llm-option` (choice titles),
 * `data-llm-note` (choice notes).
 */
export function fillLlmConnectionCopy(root) {
  if (!root) return;
  for (const node of root.querySelectorAll("[data-llm-copy]")) {
    const text = LLM_CONNECTION_COPY[node.dataset.llmCopy];
    if (typeof text === "string") node.textContent = text;
  }
  for (const node of root.querySelectorAll("[data-llm-title], [data-llm-option]")) {
    const option = LLM_CONNECTION_COPY.options[node.dataset.llmTitle || node.dataset.llmOption];
    if (option) node.textContent = option.title;
  }
  for (const node of root.querySelectorAll("[data-llm-note]")) {
    const option = LLM_CONNECTION_COPY.options[node.dataset.llmNote];
    if (option) node.textContent = option.note;
  }
}

/** `codex` or `native` for a connection choice. */
export function connectionBackend(connection) {
  return String(connection || "").startsWith("native_") ? "native" : "codex";
}

/** Whether the choice authenticates with an API key. */
export function connectionUsesApiKey(connection) {
  return String(connection || "").endsWith("_apikey");
}

/**
 * Current choice from persisted facts.
 *
 * @param {{ llmBackend?: string, codexAuthMode?: "chatgpt"|"apikey"|"none",
 *           chatgptStatus?: object|null }} facts
 */
export function deriveLlmConnection({ llmBackend, codexAuthMode, chatgptStatus } = {}) {
  if (llmBackend === "native") {
    return describeChatgptAuth(chatgptStatus).selected
      ? LLM_CONNECTION.NATIVE_CHATGPT
      : LLM_CONNECTION.NATIVE_APIKEY;
  }
  return codexAuthMode === "apikey" ? LLM_CONNECTION.CODEX_APIKEY : LLM_CONNECTION.CODEX_CHATGPT;
}

/** Short label for pills / account rows: "Codex · Abonnement ChatGPT". */
export function llmConnectionLabel(connection) {
  const option = LLM_CONNECTION_COPY.options[connection];
  if (!option) return "OpenAI";
  const engine = connectionBackend(connection) === "native" ? "Natif (bêta)" : "Codex";
  return `${engine} · ${option.title}`;
}

/**
 * What it takes to switch to `target`.
 *
 * @param {{
 *   target: string,
 *   apiKey?: string,              key typed by the user (API-key choices)
 *   savedApiKey?: string,         `openai_api_key` currently saved
 *   codexAuthMode?: string,       codex CLI credential kind
 *   codexLoggedIn?: boolean,      codex session currently usable
 *   codexHasOauthBackup?: boolean,
 *   chatgptStatus?: object|null,  SIWC status
 *   autoFallback?: boolean,       the codex key swap is the automatic
 *                                 rate-limit fallback (auto-restored later)
 * }} input
 * @returns {{ error: string } | { steps: string[], settings: object, apiKey?: string }}
 *   steps (run in order, any failure aborts before `settings` is saved):
 *   "chatgpt-logout" | "codex-apikey" | "codex-oauth" | "codex-login"
 */
export function planLlmConnection(input) {
  const {
    target,
    apiKey,
    savedApiKey,
    codexAuthMode,
    codexLoggedIn,
    codexHasOauthBackup,
    chatgptStatus,
    autoFallback,
  } = input || {};
  const key = String(apiKey || "").trim();
  const chatgpt = describeChatgptAuth(chatgptStatus);

  switch (target) {
    case LLM_CONNECTION.CODEX_CHATGPT: {
      let steps = [];
      if (codexAuthMode === "apikey") {
        steps = [codexHasOauthBackup ? "codex-oauth" : "codex-login"];
      } else if (codexLoggedIn !== true) {
        steps = ["codex-login"];
      }
      return {
        steps,
        settings: { llm_backend: "codex", codex_auth_auto_fallback: 0, codex_auth_oauth_retry_after_ms: 0 },
      };
    }
    case LLM_CONNECTION.CODEX_APIKEY: {
      if (!key) return { error: LLM_CONNECTION_COPY.apiKeyMissing };
      const alreadyActive = codexAuthMode === "apikey" && key === String(savedApiKey || "").trim();
      return {
        steps: alreadyActive ? [] : ["codex-apikey"],
        apiKey: key,
        settings: {
          llm_backend: "codex",
          openai_api_key: key,
          codex_auth_auto_fallback: autoFallback === true ? 1 : 0,
        },
      };
    }
    case LLM_CONNECTION.NATIVE_CHATGPT:
      if (!chatgpt.selected) return { error: LLM_CONNECTION_COPY.chatgptSignInFirst };
      return { steps: [], settings: { llm_backend: "native" } };
    case LLM_CONNECTION.NATIVE_APIKEY:
      if (!key) return { error: LLM_CONNECTION_COPY.apiKeyMissing };
      return {
        // While SIWC is selected it is authoritative for the native backend
        // (never a silent switch to the key): choosing the key signs out.
        steps: chatgpt.selected ? ["chatgpt-logout"] : [],
        apiKey: key,
        settings: { llm_backend: "native", openai_api_key: key },
      };
    default:
      return { error: `unknown_llm_connection:${target}` };
  }
}

/**
 * Execute a plan from `planLlmConnection`. Steps first: a failed credential
 * step throws and leaves the persisted backend untouched.
 *
 * @param {{ steps: string[], settings: object, apiKey?: string }} plan
 * @param {{ invoke: Function, bridge: object }} deps
 * @returns {Promise<{ settings: object }>}
 */
export async function applyLlmConnectionPlan(plan, { invoke, bridge }) {
  for (const step of plan.steps) {
    if (step === "chatgpt-logout") {
      await bridge.chatgptLogout();
    } else if (step === "codex-apikey") {
      await invoke("swap_codex_to_apikey_local", { apiKey: plan.apiKey });
    } else if (step === "codex-oauth") {
      const envelope = await invoke("swap_codex_to_oauth_local");
      const restored = (envelope?.result || envelope)?.restored === true;
      if (!restored) await bridge.codexSessionLogin();
    } else if (step === "codex-login") {
      await bridge.codexSessionLogin();
    } else {
      throw new Error(`unknown_llm_connection_step:${step}`);
    }
  }
  const settings = await bridge.updateRuntimeSettings(plan.settings);
  return { settings };
}
