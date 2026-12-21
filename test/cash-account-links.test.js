/**
 * Cash account links — single read/ask/save path
 * (src/desktop-shell/cash-account-links.js).
 */
import test from "node:test";
import assert from "node:assert/strict";
import {
  CASH_NONE,
  CASH_WIZARD_COPY,
  buildCashWizardRows,
  cashLinksPatchFromAnswers,
  createCashLinkPrompter,
  describeCashLink,
} from "../src/desktop-shell/cash-account-links.js";

// Prod 2026-12-21 shape BEFORE the backend fix: the CTO appears in two
// groups, the second listing every unpaired cash account of every bank.
const cash = (slug, name, fiats_sum) => ({ slug, name, fiats_sum });
const PROD_GROUPS = [
  {
    investment_accounts: [{ name: "Compte Titre Ordinaire" }],
    cash_accounts: [cash("cel", "REDACTED ( CEL )", 366.92), cash("livret-a", "Livret A", REDACTED)],
  },
  {
    investment_accounts: [{ name: "REDACTED REDACTED" }, { name: "Compte Titre Ordinaire" }],
    cash_accounts: [cash("cheque", "COMPTE CHEQUE", REDACTED), cash("cel", "REDACTED ( CEL )", 366.92)],
  },
];

test("rows: one per investment account, candidates deduplicated across groups", () => {
  const rows = buildCashWizardRows(PROD_GROUPS, {});
  assert.deepEqual(rows.map((r) => r.investment.name), ["Compte Titre Ordinaire", "REDACTED REDACTED"]);
  assert.deepEqual(rows[0].cashAccounts.map((c) => c.slug), ["cel", "livret-a", "cheque"]);
});

test("rows: an answered account is never asked again, including « Aucun compte espèces »", () => {
  const rows = buildCashWizardRows(PROD_GROUPS, { "Compte Titre Ordinaire": CASH_NONE, "REDACTED REDACTED": "cheque" });
  assert.deepEqual(rows, []);
  const partial = buildCashWizardRows(PROD_GROUPS, { "Compte Titre Ordinaire": CASH_NONE });
  assert.deepEqual(partial.map((r) => r.investment.name), ["REDACTED REDACTED"]);
});

test("patch: keyed by the exact investment name, only own candidates or none", () => {
  const rows = buildCashWizardRows(PROD_GROUPS, {});
  const patch = cashLinksPatchFromAnswers(
    { "Compte Titre Ordinaire": "livret-a", "REDACTED REDACTED": CASH_NONE, "Unknown": "cel" },
    rows,
  );
  assert.deepEqual(patch, { "Compte Titre Ordinaire": "livret-a", "REDACTED REDACTED": CASH_NONE });
  assert.deepEqual(cashLinksPatchFromAnswers({ "Compte Titre Ordinaire": "not-a-candidate" }, rows), {});
});

test("describe: slug resolved to the account name, none in French", () => {
  assert.equal(describeCashLink("cel", [{ slug: "cel", name: "REDACTED ( CEL )" }]), "REDACTED ( CEL )");
  assert.equal(describeCashLink(CASH_NONE, []), "Aucun compte espèces");
  assert.equal(describeCashLink("Legacy name", []), "Legacy name");
});

/** Fake Tauri invoke backed by an in-memory preferences file with the
 *  server-side keyed merge of `cash_account_links`. */
function fakePrefs(initial = {}) {
  const prefs = structuredClone(initial);
  const saves = [];
  const invoke = async (cmd, args) => {
    if (cmd === "get_user_preferences_local") return structuredClone(prefs);
    if (cmd === "save_user_preferences_local") {
      saves.push(structuredClone(args.prefs));
      for (const [key, value] of Object.entries(args.prefs)) {
        if (value === null) { delete prefs[key]; continue; }
        if (key === "cash_account_links") {
          prefs[key] = prefs[key] || {};
          for (const [k, v] of Object.entries(value)) {
            if (v === null) delete prefs[key][k]; else prefs[key][k] = v;
          }
        } else {
          prefs[key] = value;
        }
      }
      return { ok: true };
    }
    throw new Error(`unexpected ${cmd}`);
  };
  return { prefs, saves, invoke };
}

test("every opener saves through one patch; the overlay path persists too", async () => {
  const store = fakePrefs({ tier: "paid", cash_account_links: { PEA: "espece-pea" } });
  const opened = [];
  let afterSaveCalls = 0;
  const prompter = createCashLinkPrompter({
    invoke: store.invoke,
    openWizard: async (rows) => { opened.push(rows); return { "Compte Titre Ordinaire": CASH_NONE, "REDACTED REDACTED": "cheque" }; },
    afterSave: async () => { afterSaveCalls += 1; },
  });
  assert.equal(await prompter.promptNow(PROD_GROUPS), "saved");
  assert.deepEqual(store.saves, [{ cash_account_links: { "Compte Titre Ordinaire": CASH_NONE, "REDACTED REDACTED": "cheque" } }]);
  assert.deepEqual(store.prefs.cash_account_links, { PEA: "espece-pea", "Compte Titre Ordinaire": CASH_NONE, "REDACTED REDACTED": "cheque" });
  assert.equal(store.prefs.tier, "paid", "other preferences untouched");
  assert.equal(afterSaveCalls, 1);
  // Answered: the next opener has nothing to ask and opens nothing.
  assert.equal(await prompter.promptNow(PROD_GROUPS), "nothing");
  assert.equal(opened.length, 1);
});

test("a save racing another writer keeps both (patch, not a stale whole-object copy)", async () => {
  const store = fakePrefs({});
  let release;
  const gate = new Promise((r) => { release = r; });
  const prompter = createCashLinkPrompter({
    invoke: store.invoke,
    openWizard: async () => { await gate; return { "Compte Titre Ordinaire": "cel" }; },
  });
  const pending = prompter.promptNow(PROD_GROUPS.slice(0, 1));
  // While the wizard is open, another feature writes its own preference.
  await store.invoke("save_user_preferences_local", { prefs: { first_run_completed: true } });
  release();
  assert.equal(await pending, "saved");
  assert.equal(store.prefs.first_run_completed, true);
  assert.deepEqual(store.prefs.cash_account_links, { "Compte Titre Ordinaire": "cel" });
});

test("automatic offer: never during the splash, at most once per session", async () => {
  const store = fakePrefs({});
  let opens = 0;
  const prompter = createCashLinkPrompter({ invoke: store.invoke, openWizard: async () => { opens += 1; return null; } });
  assert.equal(await prompter.offer(PROD_GROUPS), "nothing", "UI not ready yet");
  assert.equal(opens, 0);
  assert.equal(await prompter.markUiReady(), "cancelled", "pending offer shown once the UI is ready");
  assert.equal(opens, 1);
  assert.equal(await prompter.offer(PROD_GROUPS), "nothing", "cancelled → not re-offered this session");
  assert.equal(opens, 1);
  assert.ok(prompter.offeredThisSession());
  // An explicit opener still works.
  await prompter.promptNow(PROD_GROUPS);
  assert.equal(opens, 2);
});

test("concurrent openers share one wizard", async () => {
  const store = fakePrefs({});
  let opens = 0;
  let release;
  const gate = new Promise((r) => { release = r; });
  const prompter = createCashLinkPrompter({ invoke: store.invoke, openWizard: async () => { opens += 1; await gate; return null; } });
  const a = prompter.promptNow(PROD_GROUPS);
  const b = prompter.promptNow(PROD_GROUPS);
  release();
  assert.equal(await a, "cancelled");
  assert.equal(await b, "cancelled");
  assert.equal(opens, 1);
});

test("copy is French (tutoiement)", () => {
  assert.equal(CASH_WIZARD_COPY.title, "Lier tes comptes espèces");
  assert.equal(CASH_WIZARD_COPY.none, "Aucun compte espèces");
});
