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

// Prod 2026-12-21 shape BEFORE the backend fix: account C appears in two
// groups, the second listing every unpaired cash account of every bank.
const cash = (slug, name, fiats_sum) => ({ slug, name, fiats_sum });
const PROD_GROUPS = [
  {
    investment_accounts: [{ name: "Compte titres C" }],
    cash_accounts: [cash("epargne-c", "Épargne C", 300.0), cash("epargne-a", "Épargne A", 10000)],
  },
  {
    investment_accounts: [{ name: "Contrat D" }, { name: "Compte titres C" }],
    cash_accounts: [cash("courant-a", "Compte courant", 1500.0), cash("epargne-c", "Épargne C", 300.0)],
  },
];

test("rows: one per investment account, candidates deduplicated across groups", () => {
  const rows = buildCashWizardRows(PROD_GROUPS, {});
  assert.deepEqual(rows.map((r) => r.investment.name), ["Compte titres C", "Contrat D"]);
  assert.deepEqual(rows[0].cashAccounts.map((c) => c.slug), ["epargne-c", "epargne-a", "courant-a"]);
});

test("rows: an answered account is never asked again, including « Aucun compte espèces »", () => {
  const rows = buildCashWizardRows(PROD_GROUPS, { "Compte titres C": CASH_NONE, "Contrat D": "courant-a" });
  assert.deepEqual(rows, []);
  const partial = buildCashWizardRows(PROD_GROUPS, { "Compte titres C": CASH_NONE });
  assert.deepEqual(partial.map((r) => r.investment.name), ["Contrat D"]);
});

test("patch: keyed by the exact investment name, only own candidates or none", () => {
  const rows = buildCashWizardRows(PROD_GROUPS, {});
  const patch = cashLinksPatchFromAnswers(
    { "Compte titres C": "epargne-a", "Contrat D": CASH_NONE, "Unknown": "epargne-c" },
    rows,
  );
  assert.deepEqual(patch, { "Compte titres C": "epargne-a", "Contrat D": CASH_NONE });
  assert.deepEqual(cashLinksPatchFromAnswers({ "Compte titres C": "not-a-candidate" }, rows), {});
});

test("describe: slug resolved to the account name, none in French", () => {
  assert.equal(describeCashLink("epargne-c", [{ slug: "epargne-c", name: "Épargne C" }]), "Épargne C");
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
  const store = fakePrefs({ tier: "paid", cash_account_links: { titresA: "espece-a" } });
  const opened = [];
  let afterSaveCalls = 0;
  const prompter = createCashLinkPrompter({
    invoke: store.invoke,
    openWizard: async (rows) => { opened.push(rows); return { "Compte titres C": CASH_NONE, "Contrat D": "courant-a" }; },
    afterSave: async () => { afterSaveCalls += 1; },
  });
  assert.equal(await prompter.promptNow(PROD_GROUPS), "saved");
  assert.deepEqual(store.saves, [{ cash_account_links: { "Compte titres C": CASH_NONE, "Contrat D": "courant-a" } }]);
  assert.deepEqual(store.prefs.cash_account_links, { titresA: "espece-a", "Compte titres C": CASH_NONE, "Contrat D": "courant-a" });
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
    openWizard: async () => { await gate; return { "Compte titres C": "epargne-c" }; },
  });
  const pending = prompter.promptNow(PROD_GROUPS.slice(0, 1));
  // While the wizard is open, another feature writes its own preference.
  await store.invoke("save_user_preferences_local", { prefs: { first_run_completed: true } });
  release();
  assert.equal(await pending, "saved");
  assert.equal(store.prefs.first_run_completed, true);
  assert.deepEqual(store.prefs.cash_account_links, { "Compte titres C": "epargne-c" });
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
