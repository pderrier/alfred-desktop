import test from "node:test";
import assert from "node:assert/strict";
import {
  CHATGPT_COPY,
  CHATGPT_MANAGE_USAGE_URL,
  chatgptLoginErrorMessage,
  describeChatgptAuth,
  isNativeCredentialReady,
} from "../src/desktop-shell/chatgpt-auth-view.js";
import { createDesktopBridgeClient } from "../src/shared/bridge-client.js";
import { formatBridgeError, isErrorCritical } from "../src/shared/run-operations-controller.js";

// Status shapes emitted by `siwc::Session::status()` (src-tauri/src/siwc/mod.rs).
const status = (state, extra = {}) => ({
  state,
  selected: state !== "signed_out",
  connected: state === "connected",
  email: "user@example.com",
  registered: true,
  manage_usage_url: "https://chatgpt.com/settings/usage",
  detail: null,
  ...extra,
});

test("connected: plan in use, logout + manage usage offered, no login button", () => {
  const view = describeChatgptAuth(status("connected"));
  assert.equal(view.connected, true);
  assert.equal(view.selected, true);
  assert.equal(view.tone, "ok");
  assert.equal(view.label, "Connecté avec ChatGPT (user@example.com)");
  assert.equal(view.showLogin, false);
  assert.equal(view.showLogout, true);
  assert.equal(view.manageUsageUrl, CHATGPT_MANAGE_USAGE_URL);
});

test("signed out (or unknown status): only the sign-in button", () => {
  for (const s of [status("signed_out"), null, undefined, {}, { state: "weird" }]) {
    const view = describeChatgptAuth(s);
    assert.equal(view.state, "signed_out");
    assert.equal(view.selected, s?.selected === true);
    assert.equal(view.showLogin, true);
    assert.equal(view.showLogout, false);
    assert.equal(view.loginLabel, "Se connecter avec ChatGPT");
  }
});

test("plan usage declined: re-authorize or sign out to use the API key", () => {
  const view = describeChatgptAuth(status("plan_usage_disabled"));
  assert.equal(view.connected, false);
  assert.equal(view.tone, "warn");
  assert.equal(view.loginLabel, CHATGPT_COPY.enablePlan);
  assert.equal(view.showLogin && view.showLogout, true);
  assert.match(view.label, /clé API/);
});

test("reauth required: explicit reconnect, never a silent API-key fallback", () => {
  const view = describeChatgptAuth(status("reauth_required"));
  assert.equal(view.loginLabel, "Se reconnecter avec ChatGPT");
  assert.equal(view.showLogout, true);
  assert.equal(isNativeCredentialReady({ chatgptStatus: status("reauth_required"), apiKeyConfigured: true }), false);
});

test("native credential readiness: ChatGPT when selected, else the API key", () => {
  assert.equal(isNativeCredentialReady({ chatgptStatus: status("connected"), apiKeyConfigured: false }), true);
  assert.equal(isNativeCredentialReady({ chatgptStatus: status("signed_out"), apiKeyConfigured: true }), true);
  assert.equal(isNativeCredentialReady({ chatgptStatus: status("signed_out"), apiKeyConfigured: false }), false);
  assert.equal(isNativeCredentialReady({ chatgptStatus: null, apiKeyConfigured: true }), true);
});

test("sign-in errors become French messages, unknown codes keep the raw detail", () => {
  assert.equal(
    chatgptLoginErrorMessage("chatgpt_consent_declined:the ChatGPT authorization was declined in the browser"),
    "Tu as refusé l'autorisation dans le navigateur."
  );
  assert.match(chatgptLoginErrorMessage("chatgpt_signin_timeout:x"), /5 min/);
  assert.match(chatgptLoginErrorMessage({ code: "chatgpt_secure_storage_unavailable" }), /trousseau/);
  assert.equal(chatgptLoginErrorMessage("boom"), "La connexion avec ChatGPT a échoué : boom");
});

test("run failures under ChatGPT carry actionable French hints", () => {
  const usage = formatBridgeError({ code: "chatgpt_usage_limit", message: "limit" });
  assert.match(usage, /chatgpt\.com\/settings\/usage/);
  assert.match(formatBridgeError({ code: "chatgpt_reauth_required", message: "x" }), /reconnecte-toi/);
  assert.match(formatBridgeError({ code: "chatgpt_access_denied", message: "x" }), /clé API/);
  assert.equal(isErrorCritical({ code: "chatgpt_reauth_required" }), true);
});

// ── Bridge action contract (see bridge-action-contract.test.js) ──

function bridgeCapturing(envelope) {
  const calls = [];
  const invoke = async (command) => {
    calls.push(command);
    return envelope;
  };
  return { calls, bridge: createDesktopBridgeClient({ invoke, globalObject: { fetch: null } }) };
}

test("bridge chatgpt methods invoke the Rust commands and accept their actions", async () => {
  const cases = [
    ["chatgptAuthStatus", "chatgpt_auth_status_local", "chatgpt:auth-status-local"],
    ["chatgptLogin", "chatgpt_login_local", "chatgpt:login-local"],
    ["chatgptLogout", "chatgpt_logout_local", "chatgpt:logout-local"],
  ];
  for (const [method, command, action] of cases) {
    const { calls, bridge } = bridgeCapturing({ ok: true, action, result: status("connected") });
    const result = await bridge[method]();
    assert.deepEqual(calls, [command]);
    assert.equal(result.state, "connected");
  }
});

test("bridge chatgpt methods reject a mismatched action", async () => {
  const { bridge } = bridgeCapturing({ ok: true, action: "chatgpt_auth_status_local", result: {} });
  await assert.rejects(bridge.chatgptAuthStatus(), (err) => err.code === "bridge_payload_invalid");
});
