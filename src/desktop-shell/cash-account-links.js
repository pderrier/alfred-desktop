/**
 * Investment ↔ cash account links — the single read / ask / save path.
 *
 * The Rust cash mapping (`native_collection::build_cash_mapping`) flags an
 * investment account in `ambiguous_cash_groups` only when it has real
 * candidates (its connection's unpaired cash accounts, or several "espèce"
 * name matches). Each answer is persisted as ONE entry of the
 * `cash_account_links` preference: `{ "<investment name>": "<cash slug>" }`,
 * or `"__none__"` for "Aucun compte espèces". `save_user_preferences_local`
 * merges that map entry by entry (server-side, serialised), so a writer
 * sends only the entries it changes — never a stale copy of the whole file.
 *
 * Every opener (automatic offer after startup, the Alfred overlay's
 * « Lier maintenant », Settings « Re-link », the pre-run check) goes through
 * `createCashLinkPrompter().promptNow`.
 */

export const CASH_NONE = "__none__";

export const CASH_WIZARD_COPY = Object.freeze({
  title: "Lier tes comptes espèces",
  intro:
    "Pour chaque compte d'investissement, indique le compte espèces qui porte ses liquidités. Ton choix est mémorisé : la question ne te sera plus posée.",
  question: (name) => `Compte espèces de « ${name} »`,
  none: "Aucun compte espèces",
  confirm: "Enregistrer",
  cancel: "Plus tard",
  close: "Fermer",
  saved: (count) => (count === 1 ? "Lien enregistré." : `${count} liens enregistrés.`),
  saveFailed: (detail) => `L'enregistrement des liens a échoué : ${detail}`,
  nudge: (count) =>
    count === 1
      ? "Un compte d'investissement attend son compte espèces : sans ce lien, ses liquidités sont inconnues."
      : `${count} comptes d'investissement attendent leur compte espèces : sans ce lien, leurs liquidités sont inconnues.`,
  linkNow: "Lier maintenant",
  later: "Plus tard",
});

function cashKey(cash) {
  return String(cash?.slug || cash?.name || "");
}

/** Whether the user already answered for this investment account. */
export function hasCashAnswer(savedLinks, investmentName) {
  const value = savedLinks?.[investmentName];
  return typeof value === "string" && value.trim().length > 0;
}

/**
 * One row per investment account still to answer: its own candidates only,
 * deduplicated (an account listed by several groups appears once).
 *
 * @param {Array} groups  `ambiguous_cash_groups` from the Finary snapshot
 * @param {object} savedLinks  current `cash_account_links`
 * @returns {Array<{ investment: object, cashAccounts: object[] }>}
 */
export function buildCashWizardRows(groups, savedLinks = {}) {
  const rows = new Map();
  for (const group of Array.isArray(groups) ? groups : []) {
    const cashAccounts = Array.isArray(group?.cash_accounts) ? group.cash_accounts : [];
    for (const investment of Array.isArray(group?.investment_accounts) ? group.investment_accounts : []) {
      const name = String(investment?.name || "");
      if (!name || hasCashAnswer(savedLinks, name)) continue;
      if (!rows.has(name)) rows.set(name, { investment, cashAccounts: [] });
      const row = rows.get(name);
      for (const cash of cashAccounts) {
        const key = cashKey(cash);
        if (key && !row.cashAccounts.some((c) => cashKey(c) === key)) row.cashAccounts.push(cash);
      }
    }
  }
  return [...rows.values()].filter((row) => row.cashAccounts.length > 0);
}

/**
 * `cash_account_links` patch from the wizard answers, restricted to the rows
 * that were asked and to each row's own candidates (or `__none__`).
 *
 * @param {object} answers  `{ investmentName: cashSlug | "__none__" }`
 * @param {Array} rows  rows shown (from `buildCashWizardRows`)
 */
export function cashLinksPatchFromAnswers(answers, rows) {
  const patch = {};
  for (const row of Array.isArray(rows) ? rows : []) {
    const name = row.investment.name;
    const value = answers?.[name];
    if (value === CASH_NONE || row.cashAccounts.some((c) => cashKey(c) === value)) {
      patch[name] = value;
    }
  }
  return patch;
}

/**
 * Persist a `cash_account_links` patch (`null` value = remove that link,
 * `patch === null` = remove every link). Server-side keyed merge.
 */
export async function saveCashAccountLinks(invoke, patch) {
  await invoke("save_user_preferences_local", { prefs: { cash_account_links: patch } });
}

/**
 * Display name for a saved link value (a cash account slug, a legacy name,
 * or `__none__`), resolved against the snapshot's holdings accounts.
 */
export function describeCashLink(value, holdingsAccounts = []) {
  if (value === CASH_NONE) return CASH_WIZARD_COPY.none;
  const match = (Array.isArray(holdingsAccounts) ? holdingsAccounts : []).find((a) => a?.slug === value);
  return match?.name || String(value || "");
}

/**
 * The cash-link opener shared by every entry point.
 *
 * @param {{
 *   invoke: Function,                         Tauri invoke
 *   openWizard: (rows) => Promise<object|null>, the modal (answers or null)
 *   afterSave?: () => Promise<void>,          re-project the snapshot
 *   notify?: (message, tone) => void,         toast
 * }} deps
 */
export function createCashLinkPrompter({ invoke, openWizard, afterSave, notify }) {
  let uiReady = false;
  let pendingOffer = null;
  let offeredThisSession = false;
  let open = null;

  async function readSavedLinks() {
    const prefs = (await invoke("get_user_preferences_local")) || {};
    return prefs.cash_account_links || {};
  }

  /**
   * Ask now for every unanswered investment account in `groups`. Resolves
   * "saved" | "cancelled" | "nothing" (nothing left to ask). A second call
   * while the wizard is open joins the open one.
   */
  function promptNow(groups) {
    if (open) return open;
    open = (async () => {
      try {
        const rows = buildCashWizardRows(groups, await readSavedLinks());
        if (rows.length === 0) return "nothing";
        const answers = await openWizard(rows);
        if (!answers) return "cancelled";
        const patch = cashLinksPatchFromAnswers(answers, rows);
        const count = Object.keys(patch).length;
        if (count === 0) return "cancelled";
        try {
          await saveCashAccountLinks(invoke, patch);
        } catch (error) {
          notify?.(CASH_WIZARD_COPY.saveFailed(error?.message || String(error)), "error");
          return "cancelled";
        }
        notify?.(CASH_WIZARD_COPY.saved(count), "success");
        if (afterSave) await afterSave();
        return "saved";
      } finally {
        open = null;
      }
    })();
    return open;
  }

  /**
   * Automatic offer (dashboard loaded): at most once per session, and only
   * once the main UI is up — an offer that arrives during the splash waits
   * for `markUiReady`.
   */
  async function offer(groups) {
    if (offeredThisSession) return "nothing";
    if (!uiReady) {
      pendingOffer = groups;
      return "nothing";
    }
    const rows = buildCashWizardRows(groups, await readSavedLinks());
    if (rows.length === 0 || offeredThisSession) return "nothing";
    offeredThisSession = true;
    return promptNow(groups);
  }

  async function markUiReady() {
    uiReady = true;
    const groups = pendingOffer;
    pendingOffer = null;
    if (groups) return offer(groups);
    return "nothing";
  }

  return {
    promptNow,
    offer,
    markUiReady,
    /** Whether the automatic offer already happened (or is happening). */
    offeredThisSession: () => offeredThisSession,
    /** The user just reset the links on purpose: no automatic offer. */
    skipOfferThisSession: () => {
      offeredThisSession = true;
      pendingOffer = null;
    },
  };
}
