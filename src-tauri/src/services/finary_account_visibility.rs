//! Finary account visibility — the single server-side chokepoint deciding which
//! Finary holdings accounts and securities rows enter the snapshot.
//!
//! Two classes of Finary rows are excluded before any snapshot field is built
//! (positions, accounts, totals, global cash, cash mapping / wizard groups,
//! `holdings_accounts`, `portfolio_summary` → cross-account context):
//!
//! 1. **Hidden accounts.** Finary auto-creates a "Compte historique archivé
//!    <date>" account every time a bank connection is removed or replaced and
//!    keeps it forever (the user cannot delete it in Finary). Those frozen
//!    copies double-count the live accounts. They are detected by
//!    [`is_archived_history_account`] and hidden by default. The user can
//!    override any account either way through the `account_visibility`
//!    preference (`{ <account key>: "hidden" | "visible" }`, key = Finary slug).
//! 2. **Deleted empty securities.** Finary keeps "Position supprimée <n>" rows
//!    with no symbol, no ISIN, zero quantity and zero value
//!    ([`is_deleted_empty_position`]). They carry nothing to analyse and broke
//!    enrichment (`technical_snapshot dropped for POSITION`).
//!
//! The Finary API exposes no explicit archived/closed flag on holdings accounts
//! (community schema `lasconic/openapi-finary` HoldingsAccount, and the prod
//! `finary_cash_raw:` dumps: no such key), so detection is the documented
//! structural heuristic below — never the display name alone.

use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

/// user-preferences.json key: `{ <account key>: "hidden" | "visible" }`.
pub(crate) const ACCOUNT_VISIBILITY_PREF_KEY: &str = "account_visibility";
const PREF_HIDDEN: &str = "hidden";
const PREF_VISIBLE: &str = "visible";

/// Finary slugs every archived-history account as
/// `compte-historique-archive-<dd>-<mm>-<yyyy>-<account uuid>`.
const ARCHIVED_HISTORY_SLUG_PREFIX: &str = "compte-historique-archive-";
/// Archived-history accounts are detached from any bank: Finary files them
/// under its placeholder institution.
const ARCHIVED_HISTORY_INSTITUTION: &str = "Default";
/// Name Finary gives a security line whose underlying asset was deleted.
const DELETED_POSITION_NAME_PREFIX: &str = "Position supprimée";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HiddenReason {
    /// Auto-detected Finary archived-history account (no user override).
    ArchivedHistory,
    /// The user hid the account from the account list.
    User,
}

impl HiddenReason {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            HiddenReason::ArchivedHistory => "archived_history",
            HiddenReason::User => "user",
        }
    }
}

fn str_field<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(|v| v.as_str()).unwrap_or_default()
}

/// String form of an identifier that Finary may send as a string or a number.
fn id_string(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn is_null_or_absent(value: Option<&Value>) -> bool {
    value.map(Value::is_null).unwrap_or(true)
}

/// Stable identity of a Finary holdings account: its slug (unique per account
/// and embedding the account uuid), else its id.
pub(crate) fn account_key(acct: &Value) -> Option<String> {
    id_string(acct.get("slug")).or_else(|| id_string(acct.get("id")))
}

/// Detect a Finary "Compte historique archivé <date>" account.
///
/// All of the following must hold (prod evidence 2026-12-21 sync, 34 holdings
/// accounts: 8/8 archived-history accounts match, 0/26 others):
/// - slug starts with `compte-historique-archive-` (Finary-generated, stable);
/// - no bank connection: `connection_id` and `institution_connection` null/absent;
/// - institution is Finary's placeholder `Default`.
///
/// Manual assets (real estate, manual funds) also sit under `Default` with no
/// connection, which is why the slug marker is required; a live account the
/// user renamed "Compte historique archivé" keeps its own slug and connection.
pub(crate) fn is_archived_history_account(acct: &Value) -> bool {
    str_field(acct, "slug").starts_with(ARCHIVED_HISTORY_SLUG_PREFIX)
        && is_null_or_absent(acct.get("connection_id"))
        && is_null_or_absent(acct.get("institution_connection"))
        && acct
            .get("institution")
            .map(|inst| str_field(inst, "name") == ARCHIVED_HISTORY_INSTITUTION)
            .unwrap_or(false)
}

/// Explicit per-account choices from user preferences: key → hidden?
pub(crate) fn visibility_overrides(prefs: &Value) -> HashMap<String, bool> {
    prefs
        .get(ACCOUNT_VISIBILITY_PREF_KEY)
        .and_then(|v| v.as_object())
        .map(|obj| {
            obj.iter()
                .filter_map(|(key, v)| match v.as_str() {
                    Some(PREF_HIDDEN) => Some((key.clone(), true)),
                    Some(PREF_VISIBLE) => Some((key.clone(), false)),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Preference value recording an explicit user choice.
pub(crate) fn visibility_pref_value(hidden: bool) -> &'static str {
    if hidden { PREF_HIDDEN } else { PREF_VISIBLE }
}

/// Why `acct` is hidden, or `None` when it stays in the snapshot.
fn hidden_reason(acct: &Value, overrides: &HashMap<String, bool>) -> Option<HiddenReason> {
    let archived = is_archived_history_account(acct);
    let explicit = account_key(acct).and_then(|key| overrides.get(&key).copied());
    match (explicit, archived) {
        (Some(true), true) | (None, true) => Some(HiddenReason::ArchivedHistory),
        (Some(true), false) => Some(HiddenReason::User),
        (Some(false), _) | (None, false) => None,
    }
}

/// Holdings accounts split into the ones the snapshot is built from and the
/// ones it excludes, plus the identities needed to drop their securities rows.
pub(crate) struct AccountPartition {
    pub visible: Vec<Value>,
    /// `{ key, name, reason, institution_name, total_value, securities_count }`
    /// per hidden account — surfaced as `snapshot.hidden_accounts`.
    pub hidden: Vec<Value>,
    /// Slugs and ids of hidden accounts.
    hidden_ids: HashSet<String>,
    /// Names carried ONLY by hidden accounts. A name shared with a visible
    /// account is never used to drop a securities row (identity is ambiguous).
    hidden_names: HashSet<String>,
}

pub(crate) fn partition_holdings_accounts(
    holdings_accounts: &[Value],
    overrides: &HashMap<String, bool>,
) -> AccountPartition {
    let mut visible = Vec::new();
    let mut hidden = Vec::new();
    let mut hidden_ids = HashSet::new();
    let mut hidden_names = HashSet::new();
    let mut visible_names = HashSet::new();
    for acct in holdings_accounts {
        let name = str_field(acct, "name").to_string();
        match hidden_reason(acct, overrides) {
            Some(reason) => {
                hidden_ids.extend(id_string(acct.get("slug")));
                hidden_ids.extend(id_string(acct.get("id")));
                hidden.push(json!({
                    "key": account_key(acct),
                    "name": name,
                    "reason": reason.as_str(),
                    "institution_name": acct.get("institution").map(|i| str_field(i, "name")).unwrap_or_default(),
                    "total_value": acct.get("total_value").and_then(|v| v.as_f64()).unwrap_or(0.0),
                    "securities_count": acct.get("securities").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0),
                }));
                hidden_names.insert(name);
            }
            None => {
                visible_names.insert(name);
                visible.push(acct.clone());
            }
        }
    }
    hidden_names.retain(|name| !visible_names.contains(name));
    AccountPartition { visible, hidden, hidden_ids, hidden_names }
}

impl AccountPartition {
    /// Does this `/users/me/securities` row belong to a hidden account?
    /// Matched by the row's account id/slug, else by an unambiguous name.
    pub(crate) fn hides_security_row(&self, row: &Value) -> bool {
        let Some(account) = row.get("account").or_else(|| row.get("bank_account")) else {
            return false;
        };
        [account.get("slug"), account.get("id")]
            .into_iter()
            .filter_map(id_string)
            .any(|id| self.hidden_ids.contains(&id))
            || self.hidden_names.contains(str_field(account, "name"))
    }

    /// `{ <account name>: [<account key>, ...] }` for visible accounts — lets
    /// the account list hide an entry (several Finary accounts can share a
    /// display name; hiding the entry hides all of them).
    pub(crate) fn visible_account_keys(&self) -> Value {
        let mut by_name: std::collections::BTreeMap<String, Vec<String>> = Default::default();
        for acct in &self.visible {
            if let Some(key) = account_key(acct) {
                by_name.entry(str_field(acct, "name").to_string()).or_default().push(key);
            }
        }
        json!(by_name)
    }
}

/// Names of the accounts the user does not see, from the snapshot's
/// `hidden_accounts` / `account_keys` — same rule as the account list
/// (account-visibility-model.js): a name also carried by a visible account is
/// shown.
pub(crate) fn hidden_account_names(snapshot: &Value) -> HashSet<String> {
    let shown = snapshot.get("account_keys").and_then(Value::as_object);
    snapshot
        .get("hidden_accounts")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|account| str_field(account, "name"))
        .filter(|name| !name.is_empty() && !shown.is_some_and(|s| s.contains_key(*name)))
        .map(String::from)
        .collect()
}

/// Finary "Position supprimée <n>" line: deleted asset, nothing held.
/// Evaluated on a mapped `Position` (`nom`/`isin`/`quantite`/`valeur_actuelle`).
/// The name marker alone never drops a row — it must also be empty.
pub(crate) fn is_deleted_empty_position(position: &Value) -> bool {
    let number = |key: &str| position.get(key).and_then(|v| v.as_f64()).unwrap_or(0.0);
    str_field(position, "nom").starts_with(DELETED_POSITION_NAME_PREFIX)
        && id_string(position.get("isin")).is_none()
        && number("quantite") == 0.0
        && number("valeur_actuelle") == 0.0
}

#[cfg(test)]
mod tests {
    use super::*;

    // Prod-shaped fixtures (anonymised): field layout copied from the
    // 2026-12 `finary_cash_raw:` dumps and source-snapshots.json.
    fn archived(date: &str, uuid: &str) -> Value {
        json!({
            "id": uuid,
            "name": format!("Compte historique archivé {date}"),
            "slug": format!("compte-historique-archive-{}-{uuid}", date.replace('.', "-")),
            "connection_id": null,
            "correlation_id": "727f1cc1-0000-4000-8000-000000000000",
            "institution": { "name": "Default" },
            "institution_connection": null,
            "provider_connection": null,
            "total_value": 15000.0,
            "securities": [{ "id": 1 }, { "id": 2 }],
            "fiats": []
        })
    }

    fn live(name: &str, slug: &str) -> Value {
        json!({
            "id": format!("id-{slug}"),
            "name": name,
            "slug": slug,
            "institution": { "name": "Boursorama" },
            "institution_connection": { "id": "conn-1", "correlation_id": "c-1" },
            "total_value": 28000.0,
            "securities": [{ "id": 3 }],
            "fiats": []
        })
    }

    fn manual_default(name: &str, slug: &str) -> Value {
        json!({
            "id": format!("id-{slug}"), "name": name, "slug": slug,
            "institution": { "name": "Default" },
            "institution_connection": null, "connection_id": null,
            "total_value": 300000.0, "securities": [], "fiats": []
        })
    }

    #[test]
    fn detects_prod_shaped_archived_history_account() {
        assert!(is_archived_history_account(&archived("07.01.2026", "aaaa0000-0000-4000-8000-000000000001")));
    }

    #[test]
    fn live_and_manual_default_accounts_are_not_archived() {
        assert!(!is_archived_history_account(&live("Plan Epargne en Action", "plan-epargne-en-action-1")));
        // Manual real-estate asset: Default institution + no connection, no slug marker.
        assert!(!is_archived_history_account(&manual_default("1 rue Exemple, 75000 Paris", "1-rue-exemple")));
    }

    #[test]
    fn archived_name_alone_is_never_enough() {
        // A live account the user renamed: still connected, own slug.
        let renamed = live("Compte historique archivé 01.01.2025", "mon-pea-1");
        assert!(!is_archived_history_account(&renamed));
        // Archived slug but still attached to a connection → not the Finary archive shape.
        let mut connected = archived("01.01.2025", "u-1");
        connected["institution_connection"] = json!({ "id": "conn-9" });
        assert!(!is_archived_history_account(&connected));
        let mut other_inst = archived("01.01.2025", "u-2");
        other_inst["institution"] = json!({ "name": "Boursorama" });
        assert!(!is_archived_history_account(&other_inst));
    }

    #[test]
    fn archived_accounts_hidden_by_default_live_kept() {
        let holdings = vec![
            live("PEA", "pea-1"),
            archived("07.01.2026", "u-a"),
            archived("07.01.2026", "u-b"),
            manual_default("Appartement", "appartement"),
        ];
        let p = partition_holdings_accounts(&holdings, &HashMap::new());
        let visible: Vec<&str> = p.visible.iter().map(|a| str_field(a, "name")).collect();
        assert_eq!(visible, vec!["PEA", "Appartement"]);
        assert_eq!(p.hidden.len(), 2);
        assert!(p.hidden.iter().all(|h| h["reason"] == "archived_history"));
        assert_eq!(p.hidden[0]["key"], "compte-historique-archive-07-01-2026-u-a");
    }

    #[test]
    fn user_override_unhides_archived_and_hides_live() {
        let holdings = vec![live("PEA", "pea-1"), archived("07.01.2026", "u-a")];
        let prefs = json!({ "account_visibility": {
            "compte-historique-archive-07-01-2026-u-a": "visible",
            "pea-1": "hidden"
        }});
        let p = partition_holdings_accounts(&holdings, &visibility_overrides(&prefs));
        assert_eq!(p.visible.len(), 1);
        assert_eq!(str_field(&p.visible[0], "slug"), "compte-historique-archive-07-01-2026-u-a");
        assert_eq!(p.hidden.len(), 1);
        assert_eq!(p.hidden[0]["key"], "pea-1");
        assert_eq!(p.hidden[0]["reason"], "user");
    }

    #[test]
    fn unknown_override_values_are_ignored() {
        let prefs = json!({ "account_visibility": { "pea-1": "maybe", "x": null } });
        assert!(visibility_overrides(&prefs).is_empty());
    }

    #[test]
    fn security_rows_follow_their_account_by_id_or_unambiguous_name() {
        let holdings = vec![
            live("PEA", "pea-1"),
            archived("07.01.2026", "u-a"),
            archived("07.01.2026", "u-b"),
            live("CTO", "cto-1"),
            live("CTO", "cto-2"),
        ];
        let prefs = json!({ "account_visibility": { "cto-2": "hidden" } });
        let p = partition_holdings_accounts(&holdings, &visibility_overrides(&prefs));
        // Name shared only by archived accounts → dropped by name.
        assert!(p.hides_security_row(&json!({ "account": { "name": "Compte historique archivé 07.01.2026" } })));
        // Live account → kept.
        assert!(!p.hides_security_row(&json!({ "account": { "name": "PEA" } })));
        // Name shared by a visible and a hidden account → only the id decides.
        assert!(!p.hides_security_row(&json!({ "account": { "name": "CTO" } })));
        assert!(p.hides_security_row(&json!({ "account": { "name": "CTO", "id": "id-cto-2" } })));
        assert!(!p.hides_security_row(&json!({ "account": { "name": "CTO", "id": "id-cto-1" } })));
        assert!(p.hides_security_row(&json!({ "bank_account": { "slug": "cto-2" } })));
        assert!(!p.hides_security_row(&json!({ "security": {} })));
    }

    #[test]
    fn visible_account_keys_group_same_named_accounts() {
        let holdings = vec![live("CTO", "cto-1"), live("CTO", "cto-2"), archived("01.01.2025", "u")];
        let p = partition_holdings_accounts(&holdings, &HashMap::new());
        assert_eq!(p.visible_account_keys(), json!({ "CTO": ["cto-1", "cto-2"] }));
        // The same decision by name, for a run (it only carries its account's name).
        let prefs = json!({ "account_visibility": { "cto-2": "hidden" } });
        let p = partition_holdings_accounts(&holdings, &visibility_overrides(&prefs));
        let snapshot = json!({ "hidden_accounts": p.hidden, "account_keys": p.visible_account_keys() });
        assert_eq!(hidden_account_names(&snapshot), HashSet::from(["Compte historique archivé 01.01.2025".to_string()]));
        assert!(hidden_account_names(&json!({})).is_empty());
    }

    #[test]
    fn deleted_empty_position_detected_only_when_empty() {
        let deleted = json!({ "ticker": "POSITION", "nom": "Position supprimée 71", "isin": null,
            "quantite": 0.0, "valeur_actuelle": 0.0, "prix_actuel": 30.8, "compte": "PEA-PME" });
        assert!(is_deleted_empty_position(&deleted));
        let mut holding = deleted.clone();
        holding["quantite"] = json!(12.0);
        holding["valeur_actuelle"] = json!(370.0);
        assert!(!is_deleted_empty_position(&holding), "still-held line is kept");
        let sold = json!({ "ticker": "DDOG", "nom": "Datadog Inc", "isin": "US23804L1035",
            "quantite": 0.0, "valeur_actuelle": 0.0 });
        assert!(!is_deleted_empty_position(&sold), "no deleted marker → kept");
    }
}
