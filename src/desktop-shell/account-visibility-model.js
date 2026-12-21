/**
 * Account visibility model — pure presentation of which sidebar accounts are
 * hidden. The decision is made server-side (Rust `build_finary_snapshot`):
 * the dashboard meta `latest_finary_snapshot` carries
 *   - `hidden_accounts`: [{ key, name, reason: "archived_history" | "user", total_value }]
 *   - `account_keys`:    { <visible account name>: [<key>, ...] }
 * This module only sorts the sidebar entries into "visible" and "hidden"
 * (the latter rendered under « Comptes masqués » with a restore action).
 */

export const HIDDEN_REASON_LABELS = {
  archived_history: "Archivé par Finary",
  user: "Masqué par toi",
};

function groupHiddenByName(hiddenAccounts) {
  const groups = new Map();
  for (const entry of Array.isArray(hiddenAccounts) ? hiddenAccounts : []) {
    const name = entry?.name || "";
    const key = entry?.key || "";
    if (!name || !key) continue;
    const group = groups.get(name) || { keys: [], reasons: new Set(), total_value: 0 };
    group.keys.push(key);
    group.reasons.add(entry.reason);
    group.total_value += Number(entry.total_value) || 0;
    groups.set(name, group);
  }
  return groups;
}

/**
 * @param {Array<{name: string, runs?: any[]}>} accounts sidebar entries
 * @param {object} finaryMeta `snapshot.latest_finary_snapshot`
 * @returns {{ visible: object[], hidden: object[] }} entries enriched with
 *   `keys` (Finary account keys, empty for non-Finary accounts) and, for
 *   hidden ones, `hidden_reason`.
 */
export function partitionSidebarAccounts(accounts, finaryMeta) {
  const accountKeys = finaryMeta?.account_keys && typeof finaryMeta.account_keys === "object"
    ? finaryMeta.account_keys
    : {};
  const hiddenByName = groupHiddenByName(finaryMeta?.hidden_accounts);
  const isHidden = (name) => hiddenByName.has(name) && !Array.isArray(accountKeys[name]);
  const toHidden = (base, group) => ({
    ...base,
    total_value: group.total_value,
    keys: group.keys,
    // Any user choice in the group wins: it is the one the user can undo.
    hidden_reason: group.reasons.has("user") ? "user" : "archived_history",
  });

  const visible = [];
  const hidden = [];
  const seen = new Set();
  for (const acct of Array.isArray(accounts) ? accounts : []) {
    seen.add(acct.name);
    if (isHidden(acct.name)) {
      hidden.push(toHidden(acct, hiddenByName.get(acct.name)));
    } else {
      const keys = accountKeys[acct.name];
      visible.push({ ...acct, keys: Array.isArray(keys) ? keys : [] });
    }
  }
  // Hidden accounts without runs still need a restore entry.
  for (const [name, group] of hiddenByName) {
    if (seen.has(name) || !isHidden(name)) continue;
    hidden.push(toHidden({ name, cash: 0, total_gain: 0, runs: [] }, group));
  }
  return { visible, hidden };
}
