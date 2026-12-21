/**
 * ChatGPT plan usage limit — state, copy, run gate and limit modal
 * (src/desktop-shell/llm-usage-view.js, app-usage-limit-modal.js).
 *
 * Times are built with the local `Date` constructor: the UI shows the reset
 * in local time, so the tests hold in any timezone.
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
  USAGE_COPY,
  decideRunStart,
  describeUsage,
  formatResetWhen,
  isUsageLimitError,
  runCredentialOption,
  usageRecheckDelayMs,
} = await import("../src/desktop-shell/llm-usage-view.js");
const { buildUsageLimitModalHtml } = await import("../src/desktop-shell/app-usage-limit-modal.js");

const NOW = new Date(2031, 2, 14, 16, 5).getTime(); // 14/03 16:05 local
const AT_1949 = new Date(2031, 2, 14, 19, 49).getTime();
const limited = (resets_at_ms) => ({ state: "limited", engine: "codex", credential: "chatgpt", resets_at_ms, reason: null });

test("reset time reads in local time: today, tomorrow, later", () => {
  assert.equal(formatResetWhen(AT_1949, NOW), "vers 19:49");
  assert.equal(formatResetWhen(new Date(2031, 2, 15, 8, 0).getTime(), NOW), "demain vers 08:00");
  assert.equal(formatResetWhen(new Date(2031, 2, 20, 21, 27).getTime(), NOW), "le 20/03 vers 21:27");
  assert.equal(formatResetWhen(null, NOW), "");
  assert.equal(formatResetWhen(0, NOW), "");
});

test("limited with a known reset: « Limite d'usage atteinte · de retour vers HH:MM »", () => {
  const view = describeUsage(limited(AT_1949), NOW);
  assert.equal(view.limited, true);
  assert.equal(view.back, "de retour vers 19:49");
  assert.equal(view.label, "Limite d'usage atteinte · de retour vers 19:49");
  assert.match(view.detail, /restent consultables/);
});

test("limited without a reset time: no « de retour » clause", () => {
  const view = describeUsage(limited(null), NOW);
  assert.equal(view.limited, true);
  assert.equal(view.label, USAGE_COPY.limited);
  assert.equal(view.back, "");
});

test("ok, signed out, unavailable, unknown and a passed reset are not « limited »", () => {
  for (const status of [
    { state: "ok", resets_at_ms: null },
    { state: "signed_out" },
    { state: "unavailable", reason: "network" },
    null,
    limited(NOW - 1000),
  ]) {
    assert.equal(describeUsage(status, NOW).limited, false, JSON.stringify(status));
  }
});

test("run gate: usage available → start on the account", () => {
  assert.deepEqual(decideRunStart({ usage: describeUsage({ state: "ok" }, NOW), savedApiKey: "" }), {
    canStart: true,
    credential: "account",
  });
});

test("run gate: limited + saved key → offer the key for this analysis (never automatic)", () => {
  const usage = describeUsage(limited(AT_1949), NOW);
  const gate = decideRunStart({ usage, savedApiKey: "sk-fictional" });
  assert.equal(gate.canStart, false);
  assert.equal(gate.offer, "use-api-key");
  assert.match(gate.message, /pourra démarrer vers 19:49/);
  // Only the explicit choice starts it, billed to the key.
  assert.deepEqual(decideRunStart({ usage, savedApiKey: "sk-fictional", apiKeyChosen: true }), {
    canStart: true,
    credential: "api_key",
  });
});

test("run gate: limited + no key → offer to add one in Settings", () => {
  const usage = describeUsage(limited(null), NOW);
  const gate = decideRunStart({ usage, savedApiKey: "  ", apiKeyChosen: true });
  assert.equal(gate.canStart, false);
  assert.equal(gate.offer, "add-api-key");
  assert.match(gate.message, /quand elle sera rétablie/);
});

test("run option: only the explicit API-key choice adds llm_credential", () => {
  assert.deepEqual(runCredentialOption("api_key"), { llm_credential: "api_key" });
  assert.deepEqual(runCredentialOption("account"), {});
});

test("recheck: just after a known reset, capped at 1 h; 15 min when unknown; none when ok", () => {
  assert.equal(usageRecheckDelayMs(describeUsage({ state: "ok" }, NOW), NOW), null);
  const soon = describeUsage(limited(NOW + 10 * 60_000), NOW);
  assert.equal(usageRecheckDelayMs(soon, NOW), 10 * 60_000 + 30_000);
  const weekly = describeUsage(limited(NOW + 5 * 24 * 3600_000), NOW);
  assert.equal(usageRecheckDelayMs(weekly, NOW), 3600_000);
  assert.equal(usageRecheckDelayMs(describeUsage(limited(null), NOW), NOW), 15 * 60_000);
});

test("usage-limit run errors (codex / native) re-read the usage", () => {
  assert.equal(isUsageLimitError("codex_usage_limit"), true);
  assert.equal(isUsageLimitError("chatgpt_usage_limit"), true);
  assert.equal(isUsageLimitError("codex_rate_limited"), false);
  assert.equal(isUsageLimitError(undefined), false);
});

test("limit modal: offers the key for this analysis, or adding one — never a sign-in", () => {
  const usage = describeUsage(limited(AT_1949), NOW);
  const withKey = buildUsageLimitModalHtml(decideRunStart({ usage, savedApiKey: "sk-fictional" }));
  assert.match(withKey, /Limite d'usage atteinte/);
  assert.match(withKey, /pourra démarrer vers 19:49/);
  assert.ok(withKey.includes("Utiliser ma clé API pour cette analyse (facturé à l'usage)"));
  assert.doesNotMatch(withKey, /non connecté|Se connecter/);
  const noKey = buildUsageLimitModalHtml(decideRunStart({ usage, savedApiKey: "" }));
  assert.match(noKey, /Ajouter une clé API dans les réglages/);
});
