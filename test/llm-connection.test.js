/**
 * "Connexion à OpenAI" — derivation from persisted facts, switch plans and
 * their execution (src/desktop-shell/llm-connection.js).
 */
import test from "node:test";
import assert from "node:assert/strict";
import { register } from "node:module";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const SRC_ROOT = pathToFileURL(
  path.resolve(path.dirname(fileURLToPath(import.meta.url)), "../src/") + "/"
).href;
register(
  "data:text/javascript," +
    encodeURIComponent(
      `export async function resolve(spec, ctx, next){` +
        `if(spec.startsWith("/desktop-shell/")){` +
        `return next(${JSON.stringify(SRC_ROOT)}+spec.slice(1), ctx);}` +
        `return next(spec, ctx);}`
    ),
  import.meta.url
);

const {
  LLM_CONNECTION,
  LLM_CONNECTION_COPY,
  applyLlmConnectionPlan,
  connectionBackend,
  deriveLlmConnection,
  llmConnectionLabel,
  planLlmConnection,
} = await import("../src/desktop-shell/llm-connection.js");

const siwc = (state) => ({ state, selected: state !== "signed_out", connected: state === "connected" });

test("existing codex users land on the codex choice matching their codex credential", () => {
  assert.equal(deriveLlmConnection({ llmBackend: "codex", codexAuthMode: "chatgpt" }), LLM_CONNECTION.CODEX_CHATGPT);
  assert.equal(deriveLlmConnection({ llmBackend: "codex", codexAuthMode: "apikey" }), LLM_CONNECTION.CODEX_APIKEY);
  assert.equal(deriveLlmConnection({ llmBackend: "codex", codexAuthMode: "none" }), LLM_CONNECTION.CODEX_CHATGPT);
  // Unknown / missing backend = the default codex engine.
  assert.equal(deriveLlmConnection({}), LLM_CONNECTION.CODEX_CHATGPT);
});

test("native users land on the beta choice matching their native credential", () => {
  assert.equal(deriveLlmConnection({ llmBackend: "native", chatgptStatus: siwc("connected") }), LLM_CONNECTION.NATIVE_CHATGPT);
  assert.equal(deriveLlmConnection({ llmBackend: "native", chatgptStatus: siwc("reauth_required") }), LLM_CONNECTION.NATIVE_CHATGPT);
  assert.equal(deriveLlmConnection({ llmBackend: "native", chatgptStatus: siwc("signed_out") }), LLM_CONNECTION.NATIVE_APIKEY);
  // A SIWC sign-in does not move a codex user.
  assert.equal(deriveLlmConnection({ llmBackend: "codex", codexAuthMode: "chatgpt", chatgptStatus: siwc("connected") }), LLM_CONNECTION.CODEX_CHATGPT);
});

test("copy: codex is the recommended section, native is labelled beta, API keys say pay-per-use", () => {
  assert.match(LLM_CONNECTION_COPY.codexSection, /recommandé/);
  assert.match(LLM_CONNECTION_COPY.betaSection, /^Bêta/);
  for (const c of [LLM_CONNECTION.CODEX_APIKEY, LLM_CONNECTION.NATIVE_APIKEY]) {
    assert.match(LLM_CONNECTION_COPY.options[c].note, /à l'usage/);
    assert.match(LLM_CONNECTION_COPY.options[c].note, /développeur OpenAI/);
  }
  assert.equal(llmConnectionLabel(LLM_CONNECTION.CODEX_CHATGPT), "Codex · Abonnement ChatGPT");
  assert.equal(llmConnectionLabel(LLM_CONNECTION.NATIVE_CHATGPT), "Natif (bêta) · Abonnement ChatGPT (connexion Alfred)");
  assert.equal(connectionBackend(LLM_CONNECTION.NATIVE_APIKEY), "native");
  assert.equal(connectionBackend(LLM_CONNECTION.CODEX_APIKEY), "codex");
});

test("codex + API key: swaps the codex credential, explicit choice clears the auto-fallback flag", () => {
  const plan = planLlmConnection({ target: LLM_CONNECTION.CODEX_APIKEY, apiKey: " sk-1 ", codexAuthMode: "chatgpt" });
  assert.deepEqual(plan.steps, ["codex-apikey"]);
  assert.equal(plan.apiKey, "sk-1");
  assert.deepEqual(plan.settings, { llm_backend: "codex", openai_api_key: "sk-1", codex_auth_auto_fallback: 0 });
  // Rate-limit fallback on the splash: the swap is automatic → flag set.
  const auto = planLlmConnection({ target: LLM_CONNECTION.CODEX_APIKEY, apiKey: "sk-1", autoFallback: true });
  assert.equal(auto.settings.codex_auth_auto_fallback, 1);
  // Same key already active: nothing to swap.
  const same = planLlmConnection({ target: LLM_CONNECTION.CODEX_APIKEY, apiKey: "sk-1", savedApiKey: "sk-1", codexAuthMode: "apikey" });
  assert.deepEqual(same.steps, []);
  assert.equal(planLlmConnection({ target: LLM_CONNECTION.CODEX_APIKEY, apiKey: "  " }).error, LLM_CONNECTION_COPY.apiKeyMissing);
});

test("codex + ChatGPT: restore the backed-up login, else sign in; nothing when already logged in", () => {
  assert.deepEqual(planLlmConnection({ target: LLM_CONNECTION.CODEX_CHATGPT, codexAuthMode: "apikey", codexHasOauthBackup: true }).steps, ["codex-oauth"]);
  assert.deepEqual(planLlmConnection({ target: LLM_CONNECTION.CODEX_CHATGPT, codexAuthMode: "apikey" }).steps, ["codex-login"]);
  assert.deepEqual(planLlmConnection({ target: LLM_CONNECTION.CODEX_CHATGPT, codexAuthMode: "none" }).steps, ["codex-login"]);
  const ok = planLlmConnection({ target: LLM_CONNECTION.CODEX_CHATGPT, codexAuthMode: "chatgpt", codexLoggedIn: true });
  assert.deepEqual(ok.steps, []);
  assert.equal(ok.settings.llm_backend, "codex");
  assert.equal(ok.settings.codex_auth_auto_fallback, 0);
});

test("native + ChatGPT requires the Alfred sign-in first", () => {
  assert.equal(planLlmConnection({ target: LLM_CONNECTION.NATIVE_CHATGPT, chatgptStatus: siwc("signed_out") }).error, LLM_CONNECTION_COPY.chatgptSignInFirst);
  assert.deepEqual(planLlmConnection({ target: LLM_CONNECTION.NATIVE_CHATGPT, chatgptStatus: siwc("connected") }), { steps: [], settings: { llm_backend: "native" } });
});

test("native + API key signs out of ChatGPT first (it is authoritative while selected)", () => {
  const plan = planLlmConnection({ target: LLM_CONNECTION.NATIVE_APIKEY, apiKey: "sk-2", chatgptStatus: siwc("connected") });
  assert.deepEqual(plan.steps, ["chatgpt-logout"]);
  assert.deepEqual(plan.settings, { llm_backend: "native", openai_api_key: "sk-2" });
  assert.deepEqual(planLlmConnection({ target: LLM_CONNECTION.NATIVE_APIKEY, apiKey: "sk-2", chatgptStatus: siwc("signed_out") }).steps, []);
});

function fakeDeps({ restored = true, failStep = null } = {}) {
  const calls = [];
  const bridge = {
    chatgptLogout: async () => calls.push("chatgptLogout"),
    codexSessionLogin: async () => { calls.push("codexSessionLogin"); if (failStep === "login") throw new Error("login failed"); },
    updateRuntimeSettings: async (s) => { calls.push(["settings", s]); return { values: s }; },
  };
  const invoke = async (cmd, args) => {
    calls.push([cmd, args]);
    if (cmd === "swap_codex_to_apikey_local" && failStep === "swap") throw new Error("swap failed");
    if (cmd === "swap_codex_to_oauth_local") return { result: { restored } };
    return {};
  };
  return { calls, deps: { invoke, bridge } };
}

test("apply: credential steps run before the backend is persisted", async () => {
  const { calls, deps } = fakeDeps();
  const plan = planLlmConnection({ target: LLM_CONNECTION.CODEX_APIKEY, apiKey: "sk-3" });
  await applyLlmConnectionPlan(plan, deps);
  assert.deepEqual(calls, [
    ["swap_codex_to_apikey_local", { apiKey: "sk-3" }],
    ["settings", { llm_backend: "codex", openai_api_key: "sk-3", codex_auth_auto_fallback: 0 }],
  ]);
});

test("apply: a failed credential step leaves the persisted backend untouched", async () => {
  const { calls, deps } = fakeDeps({ failStep: "swap" });
  const plan = planLlmConnection({ target: LLM_CONNECTION.CODEX_APIKEY, apiKey: "sk-3" });
  await assert.rejects(applyLlmConnectionPlan(plan, deps), /swap failed/);
  assert.ok(!calls.some((c) => Array.isArray(c) && c[0] === "settings"));
});

test("apply: codex OAuth restore without a usable backup falls through to the codex sign-in", async () => {
  const { calls, deps } = fakeDeps({ restored: false });
  await applyLlmConnectionPlan({ steps: ["codex-oauth"], settings: { llm_backend: "codex" } }, deps);
  assert.deepEqual(calls.slice(0, 2), [["swap_codex_to_oauth_local", undefined], "codexSessionLogin"]);
});
