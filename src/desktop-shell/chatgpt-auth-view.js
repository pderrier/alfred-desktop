/**
 * "Sign in with ChatGPT" (SIWC) — pure view-model for the native backend.
 *
 * The Rust side (`chatgpt_auth_status_local`, `src-tauri/src/siwc/`) reports a
 * local-only status (never a network or model call):
 *   { state: "signed_out"|"connected"|"plan_usage_disabled"|"reauth_required",
 *     selected, connected, email, registered, manage_usage_url, detail }
 *
 * While `selected` is true the native backend authenticates with the user's
 * ChatGPT plan and NEVER silently falls back to the API key; signing out is
 * the explicit way back to the API key.
 *
 * Copy is French, tutoiement (labels recommended by the SIWC UI guidelines:
 * "Continuer avec ChatGPT" / "Se connecter avec ChatGPT", "Gérer l'usage").
 */

export const CHATGPT_MANAGE_USAGE_URL = "https://chatgpt.com/settings/usage";

export const CHATGPT_COPY = Object.freeze({
  login: "Se connecter avec ChatGPT",
  loginPending: "Connexion en cours…",
  loginHint: "Une fenêtre de ton navigateur va s'ouvrir pour te connecter à ChatGPT.",
  relogin: "Se reconnecter avec ChatGPT",
  enablePlan: "Autoriser l'usage de ton forfait ChatGPT",
  logout: "Se déconnecter",
  logoutPending: "Déconnexion…",
  manageUsage: "Gérer l'usage",
  connected: (email) => (email ? `Connecté avec ChatGPT (${email})` : "Connecté avec ChatGPT"),
  signedOut: "Non connecté à ChatGPT",
  planDisabled:
    "Connecté, mais tu n'as pas autorisé Alfred à utiliser ton forfait ChatGPT. Autorise-le, ou déconnecte-toi pour utiliser ta clé API.",
  reauth: "Ta session ChatGPT a expiré ou a été déconnectée. Reconnecte-toi pour continuer.",
  usingPlan:
    "Alfred utilise ton forfait ChatGPT pour les analyses (mode natif). Ta clé API n'est pas utilisée tant que tu es connecté.",
  apiKeyAlternative: "ou utilise ta clé API OpenAI :",
  loginSuccess: "Connecté avec ChatGPT — Alfred utilise maintenant ton forfait ChatGPT.",
  loginFailed: "La connexion avec ChatGPT a échoué",
  logoutDone: "Déconnecté de ChatGPT — Alfred utilisera ta clé API en mode natif.",
  logoutUnconfirmed:
    "Déconnecté localement, mais la révocation côté OpenAI n'a pas pu être confirmée. Tu peux retirer Alfred dans les réglages ChatGPT (Gérer l'usage).",
});

/**
 * @param {object|null|undefined} status — `chatgpt_auth_status_local` result
 * @returns {{
 *   state: string, selected: boolean, connected: boolean, tone: "ok"|"warn"|"idle",
 *   label: string, loginLabel: string, showLogin: boolean, showLogout: boolean,
 *   manageUsageUrl: string
 * }}
 */
export function describeChatgptAuth(status) {
  const state = typeof status?.state === "string" ? status.state : "signed_out";
  const selected = status?.selected === true;
  const manageUsageUrl = status?.manage_usage_url || CHATGPT_MANAGE_USAGE_URL;
  const base = { state, selected, connected: false, manageUsageUrl };
  switch (state) {
    case "connected":
      return {
        ...base,
        connected: true,
        tone: "ok",
        label: CHATGPT_COPY.connected(status?.email || ""),
        loginLabel: CHATGPT_COPY.login,
        showLogin: false,
        showLogout: true,
      };
    case "plan_usage_disabled":
      return {
        ...base,
        tone: "warn",
        label: CHATGPT_COPY.planDisabled,
        loginLabel: CHATGPT_COPY.enablePlan,
        showLogin: true,
        showLogout: true,
      };
    case "reauth_required":
      return {
        ...base,
        tone: "warn",
        label: CHATGPT_COPY.reauth,
        loginLabel: CHATGPT_COPY.relogin,
        showLogin: true,
        showLogout: true,
      };
    default:
      return {
        ...base,
        state: "signed_out",
        tone: "idle",
        label: CHATGPT_COPY.signedOut,
        loginLabel: CHATGPT_COPY.login,
        showLogin: true,
        showLogout: false,
      };
  }
}

const LOGIN_ERROR_COPY = Object.freeze({
  chatgpt_consent_declined: "Tu as refusé l'autorisation dans le navigateur.",
  chatgpt_signin_timeout: "La connexion n'a pas été terminée à temps (5 min). Réessaie.",
  chatgpt_signin_cancelled: "Cette tentative a été remplacée par une nouvelle connexion.",
  chatgpt_state_mismatch: "La réponse de connexion ne correspond pas à cette tentative. Réessaie.",
  chatgpt_account_mismatch:
    "Ce compte ChatGPT ne correspond pas à celui enregistré sur cet ordinateur. Reconnecte-toi avec le même compte.",
  chatgpt_secure_storage_unavailable:
    "Le trousseau sécurisé du système est indisponible : Alfred ne peut pas conserver ta session ChatGPT.",
  chatgpt_signin_unavailable: "Le service de connexion OpenAI est injoignable. Réessaie dans un instant.",
  chatgpt_code_exchange_failed: "OpenAI a refusé de finaliser la connexion. Relance la connexion.",
  chatgpt_registration_incomplete: "L'enregistrement d'Alfred auprès d'OpenAI n'a pas abouti. Réessaie.",
  chatgpt_no_refresh_token: "La connexion n'a pas accordé l'accès hors ligne. Réessaie et accepte toutes les autorisations.",
});

/** Raw error code of a bridge rejection (`"code:detail"` string or `{code}`). */
function errorCodeOf(error) {
  if (error && typeof error === "object" && typeof error.code === "string") return error.code;
  const raw = typeof error === "string" ? error : String(error?.message || error || "");
  const match = raw.match(/^([a-z_]+):/);
  return match ? match[1] : "";
}

/** French, user-facing message for a failed ChatGPT sign-in. */
export function chatgptLoginErrorMessage(error) {
  const code = errorCodeOf(error);
  if (LOGIN_ERROR_COPY[code]) return LOGIN_ERROR_COPY[code];
  const raw = typeof error === "string" ? error : String(error?.message || error || "");
  return `${CHATGPT_COPY.loginFailed} : ${raw}`;
}

/**
 * Whether the native backend has a usable credential, from facts the UI
 * already holds — no network call. ChatGPT, when selected, is authoritative.
 *
 * @param {{ chatgptStatus?: object|null, apiKeyConfigured?: boolean }} input
 */
export function isNativeCredentialReady({ chatgptStatus, apiKeyConfigured }) {
  const view = describeChatgptAuth(chatgptStatus);
  if (view.selected) return view.connected;
  return apiKeyConfigured === true;
}
