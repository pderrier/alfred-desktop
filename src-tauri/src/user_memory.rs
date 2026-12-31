//! What the USER told Alfred — the part of the memory no analysis run writes.
//!
//! Two scopes, both in `runtime-state/line-memory.json`:
//!
//! * a line — `by_ticker[<canonical key>].user_action`;
//! * an account — `account_memory[<account name>].user_action` (remarks made
//!   while discussing that account's synthesis). The former single
//!   `by_ticker["_PORTFOLIO"]` entry mixed every account: it is neither read
//!   nor attributed to an account.
//!
//! One block shape for both, `user_action`:
//!
//! ```json
//! { "note": "…", "date": "YYYY-MM-DD",
//!   "reasoning": "…", "reasoning_date": "YYYY-MM-DD",
//!   "previous_notes": [{ "date": "…", "note": "…" }],
//!   "saved_thesis": "…", "saved_thesis_date": "YYYY-MM-DD",
//!   "followed": true }
//! ```
//!
//! `note` is the user's own statement, `reasoning` the conclusion of a
//! discussion saved with it; both carry the day they were saved. A new note
//! moves the one it replaces to `previous_notes`. Runs only carry the block
//! forward (`sync_line_memory`); every renderer below is shared by both LLM
//! modes. Free text is passed verbatim, never keyword-parsed.
//!
//! A note saved before v0.5.4 may be the AI's third-person account of what he
//! said, not his words ([`is_reworded`]): it is labelled as such everywhere.

use serde_json::{json, Map, Value};

/// Replaced notes kept per line / account (newest first).
pub(crate) const MAX_PREVIOUS_NOTES: usize = 5;

/// Top-level store key of the per-account blocks.
pub(crate) const ACCOUNT_MEMORY_KEY: &str = "account_memory";

/// How the model must treat what the user said — one sentence for every
/// prompt that carries user notes (line analysis, synthesis, chat).
pub(crate) const USER_WORDS_RULE: &str = "Les notes de l'utilisateur sont SES mots (sauf « reformulé » : l'idee est de lui, pas les mots) : tiens-en compte et reponds-y. Tu peux etre d'accord ou argumenter ouvertement contre, mais ne recommande jamais l'inverse d'un souhait exprime sans le reconnaitre et dire pourquoi.";

fn text<'a>(value: Option<&'a Value>) -> &'a str {
    value.and_then(Value::as_str).unwrap_or("").trim()
}

// ── Block operations ────────────────────────────────────────────────────────

/// `(date, note)` of a block, the current note first.
fn notes_of(action: &Value) -> Vec<(String, String)> {
    let current = (text(action.get("date")).to_string(), text(action.get("note")).to_string());
    let previous = action
        .get("previous_notes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|n| (text(n.get("date")).to_string(), text(n.get("note")).to_string()));
    std::iter::once(current).chain(previous).filter(|(_, note)| !note.is_empty()).collect()
}

/// Merge the blocks a line was given under several store keys (bare broker
/// ticker, canonical symbol). No note is lost: the most recent is current,
/// the others become `previous_notes`; the same text is kept once, with its
/// latest date. `Null` when no block says anything.
pub(crate) fn merge<'a>(actions: impl IntoIterator<Item = &'a Value>) -> Value {
    let actions: Vec<&Value> = actions.into_iter().filter(|a| a.is_object()).collect();
    if let [only] = actions.as_slice() {
        return (*only).clone();
    }
    let mut notes: Vec<(String, String)> = actions.iter().flat_map(|a| notes_of(a)).collect();
    notes.sort_by(|a, b| b.0.cmp(&a.0));
    let mut seen = std::collections::HashSet::new();
    notes.retain(|(_, note)| seen.insert(note.clone()));

    // Everything else (`followed`, unknown fields) from the first block that
    // has it; the reasoning with the latest date wins as a pair.
    let mut out = Map::new();
    for action in &actions {
        for (key, value) in action.as_object().into_iter().flatten() {
            if !["note", "date", "previous_notes", "reasoning", "reasoning_date"].contains(&key.as_str()) {
                out.entry(key.clone()).or_insert_with(|| value.clone());
            }
        }
    }
    if let Some(latest) = actions
        .iter()
        .filter(|a| !text(a.get("reasoning")).is_empty())
        .max_by_key(|a| text(a.get("reasoning_date")).to_string())
    {
        out.insert("reasoning".into(), json!(text(latest.get("reasoning"))));
        out.insert("reasoning_date".into(), json!(text(latest.get("reasoning_date"))));
    }
    let mut notes = notes.into_iter();
    if let Some((date, note)) = notes.next() {
        out.insert("note".into(), json!(note));
        out.insert("date".into(), json!(date));
    } else if let Some(date) = actions.iter().map(|a| text(a.get("date"))).find(|d| !d.is_empty()) {
        out.insert("date".into(), json!(date));
    }
    let previous: Vec<Value> =
        notes.take(MAX_PREVIOUS_NOTES).map(|(date, note)| json!({ "date": date, "note": note })).collect();
    if !previous.is_empty() {
        out.insert("previous_notes".into(), Value::Array(previous));
    }
    if out.is_empty() { Value::Null } else { Value::Object(out) }
}

/// Save what the user wants kept from a discussion, dated `today`. The
/// replaced note moves to `previous_notes`; saving the same text again only
/// refreshes its date.
pub(crate) fn record(action: &Value, note: Option<&str>, reasoning: Option<&str>, today: &str) -> Value {
    let mut out = action.as_object().cloned().unwrap_or_default();
    if let Some(note) = note.map(str::trim).filter(|n| !n.is_empty()) {
        let previous: Vec<Value> = notes_of(action)
            .into_iter()
            .filter(|(_, old)| old != note)
            .take(MAX_PREVIOUS_NOTES)
            .map(|(date, old)| json!({ "date": date, "note": old }))
            .collect();
        out.insert("note".into(), json!(note));
        out.insert("date".into(), json!(today));
        if previous.is_empty() {
            out.remove("previous_notes");
        } else {
            out.insert("previous_notes".into(), Value::Array(previous));
        }
    }
    if let Some(reasoning) = reasoning.map(str::trim).filter(|r| !r.is_empty()) {
        out.insert("reasoning".into(), json!(reasoning));
        out.insert("reasoning_date".into(), json!(today));
    }
    Value::Object(out)
}

/// Whether the block carries a statement of the user (a note or a saved
/// discussion), as opposed to a bare `followed` flag.
pub(crate) fn speaks(action: Option<&Value>) -> bool {
    action.is_some_and(|a| !text(a.get("note")).is_empty() || !text(a.get("reasoning")).is_empty())
}

/// Openings of the notes the former discussion summary wrote ABOUT the user
/// (« The user wants to hold… »). A note saved since is in the first person.
const REWORDED_OPENINGS: [&str; 4] = ["the user ", "user ", "l'utilisateur ", "utilisateur "];

/// Whether a note is the AI's wording of what the user said.
fn is_reworded(note: &str) -> bool {
    let note = note.trim().to_lowercase().replace('\u{2019}', "'");
    REWORDED_OPENINGS.iter().any(|opening| note.starts_with(opening))
}

/// The current note for the UI: `{ "note", "date", "reworded" }`.
pub(crate) fn current_note(action: Option<&Value>) -> Value {
    let field = |key: &str| text(action.and_then(|a| a.get(key))).to_string();
    let note = field("note");
    json!({ "reworded": is_reworded(&note), "note": note, "date": field("date") })
}

// ── Rendering (shared by every prompt) ──────────────────────────────────────

fn cut(s: &str, max: usize) -> String {
    let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    let head: String = flat.chars().take(max.saturating_sub(1)).collect();
    format!("{}\u{2026}", head.trim_end())
}

fn dated(date: &str) -> String {
    if date.is_empty() { "date inconnue".to_string() } else { date.to_string() }
}

/// The block as prompt lines, every statement dated. `max_chars` bounds each
/// statement; `previous` is how many replaced notes to show.
pub(crate) fn render(action: Option<&Value>, max_chars: usize, previous: usize) -> Vec<String> {
    let Some(action) = action.filter(|a| a.is_object()) else {
        return Vec::new();
    };
    let mut lines = Vec::new();
    if let Some(followed) = action.get("followed").and_then(Value::as_bool) {
        let label = if followed { "suivi" } else { "non suivi" };
        lines.push(format!("- Action utilisateur: {label} {}", text(action.get("date"))).trim_end().to_string());
    }
    let notes = notes_of(action);
    let has_current = !text(action.get("note")).is_empty();
    for (i, (date, note)) in notes.iter().take(previous + usize::from(has_current)).enumerate() {
        let label = match (is_reworded(note), i == 0 && has_current) {
            (true, _) => "Ce qu'il avait dit (reformulé)",
            (false, true) => "Note de l'utilisateur",
            (false, false) => "Note precedente de l'utilisateur",
        };
        lines.push(format!("- {label} ({}): {}", dated(date), cut(note, max_chars)));
    }
    let reasoning = text(action.get("reasoning"));
    if !reasoning.is_empty() {
        lines.push(format!(
            "- Conclusion de votre derniere discussion ({}): {}",
            dated(text(action.get("reasoning_date"))),
            cut(reasoning, max_chars)
        ));
    }
    let thesis = text(action.get("saved_thesis"));
    if !thesis.is_empty() {
        lines.push(format!(
            "- These gardee en memoire apres une discussion ({}): {}",
            dated(text(action.get("saved_thesis_date"))),
            cut(thesis, max_chars)
        ));
    }
    lines
}

// ── Account scope ───────────────────────────────────────────────────────────

/// The block of `account` (`None`: nothing said about that account).
pub(crate) fn account_action<'a>(store: &'a Value, account: &str) -> Option<&'a Value> {
    let account = account.trim();
    if account.is_empty() {
        return None;
    }
    store.get(ACCOUNT_MEMORY_KEY)?.get(account)?.get("user_action")
}

/// Record a statement about `account` in the store.
pub(crate) fn record_account(
    store: &mut Value,
    account: &str,
    note: Option<&str>,
    reasoning: Option<&str>,
    now_iso: &str,
) {
    let account = account.trim();
    let action = record(account_action(store, account).unwrap_or(&Value::Null), note, reasoning, &now_iso[..10]);
    if !store.get(ACCOUNT_MEMORY_KEY).is_some_and(Value::is_object) {
        store[ACCOUNT_MEMORY_KEY] = json!({});
    }
    store[ACCOUNT_MEMORY_KEY][account] = json!({ "user_action": action, "updated_at": now_iso });
}

// ── Healing of notes written under a bare ticker ────────────────────────────

/// Fold the entries the « Enregistrer dans la mémoire » panel used to create
/// under the bare broker ticker (`CAP`) next to the line's canonical entry
/// (`CAP.PA`) into the canonical one. Such a stub was never written by a run
/// (no `signal_history`). Its `memory_narrative` becomes the block's
/// `reasoning` when a note was saved with it. Alone, it may be the RUN's own
/// narrative (the panel pre-filled that field): it is kept as `saved_thesis`,
/// which is never taken for the user's words. Its themes join the line's.
/// A bare ticker shared by several canonical entries is left alone. Returns
/// whether the store changed.
pub(crate) fn fold_bare_ticker_stubs(store: &mut Value) -> bool {
    let Some(by_ticker) = store.get_mut("by_ticker").and_then(Value::as_object_mut) else {
        return false;
    };
    let is_stub = |entry: &Value| {
        entry.get("signal_history").and_then(Value::as_array).is_none_or(|h| h.is_empty())
    };
    let folds: Vec<(String, String)> = by_ticker
        .iter()
        .filter(|(key, entry)| !key.starts_with('_') && is_stub(entry))
        .filter_map(|(key, _)| {
            let mut targets = by_ticker.iter().filter(|(other, entry)| {
                *other != key && !is_stub(entry) && text(entry.get("ticker")).eq_ignore_ascii_case(key)
            });
            match (targets.next(), targets.next()) {
                (Some((target, _)), None) => Some((key.clone(), target.clone())),
                _ => None,
            }
        })
        .collect();
    for (stub_key, target_key) in &folds {
        let Some(stub) = by_ticker.remove(stub_key) else { continue };
        let Some(target) = by_ticker.get_mut(target_key) else { continue };
        let saved_on: String = text(stub.get("updated_at")).chars().take(10).collect();
        let action = stub.get("user_action").unwrap_or(&Value::Null);
        let noted = !text(action.get("note")).is_empty();
        let narrative = text(stub.get("memory_narrative"));
        let mut said = record(action, None, noted.then_some(narrative), &saved_on);
        if !noted && !narrative.is_empty() && narrative != text(target.get("memory_narrative")) {
            said["saved_thesis"] = json!(narrative);
            said["saved_thesis_date"] = json!(saved_on);
        }
        if said.as_object().is_some_and(|block| !block.is_empty()) {
            let merged = merge([target.get("user_action").unwrap_or(&Value::Null), &said]);
            target["user_action"] = merged;
        }
        let themes = |entry: &Value| -> Vec<String> {
            let list = entry.get("news_themes").and_then(Value::as_array).into_iter().flatten();
            list.filter_map(Value::as_str).map(String::from).collect()
        };
        let (known, followed) = (themes(target), themes(&stub));
        if !followed.is_empty() {
            let all = followed.iter().chain(&known).map(String::as_str);
            target["news_themes"] =
                json!(crate::native_mcp_analysis::merge_string_list(all, crate::native_mcp_analysis::MAX_NEWS_THEMES));
        }
        crate::debug_log(&format!("user_memory: folded {stub_key} into {target_key}"));
    }
    !folds.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_note_is_dated_today_and_keeps_the_replaced_one() {
        let old = json!({ "followed": true, "note": "Je garde.", "date": "2026-04-17" });
        let new = record(&old, Some(" Je vise 2 EUR. "), Some("Position securisee."), "2026-12-31");
        assert_eq!(new["note"], "Je vise 2 EUR.");
        assert_eq!(new["date"], "2026-12-31");
        assert_eq!(new["reasoning_date"], "2026-12-31");
        assert_eq!(new["followed"], true);
        assert_eq!(new["previous_notes"], json!([{ "date": "2026-04-17", "note": "Je garde." }]));
        // The same text again only refreshes the date.
        let again = record(&new, Some("Je vise 2 EUR."), None, "2027-01-02");
        assert_eq!(again["date"], "2027-01-02");
        assert_eq!(again["previous_notes"].as_array().unwrap().len(), 1);
        // Nothing to save: unchanged.
        assert_eq!(record(&new, Some("  "), None, "2027-01-02"), new);
    }

    #[test]
    fn previous_notes_are_bounded() {
        let mut action = Value::Null;
        for i in 0..12 {
            action = record(&action, Some(&format!("note {i}")), None, &format!("2026-01-{:02}", i + 1));
        }
        assert_eq!(action["note"], "note 11");
        assert_eq!(action["previous_notes"].as_array().unwrap().len(), MAX_PREVIOUS_NOTES);
        assert_eq!(action["previous_notes"][0]["note"], "note 10");
    }

    #[test]
    fn merge_keeps_every_note_latest_first() {
        let canonical = json!({ "note": "Ancienne.", "date": "2026-05-01", "followed": false });
        let bare = json!({ "note": "Recente.", "date": "2026-12-21", "reasoning": "R", "reasoning_date": "2026-12-21" });
        let merged = merge([&canonical, &bare]);
        assert_eq!(merged["note"], "Recente.");
        assert_eq!(merged["date"], "2026-12-21");
        assert_eq!(merged["previous_notes"][0]["note"], "Ancienne.");
        assert_eq!(merged["reasoning"], "R");
        assert_eq!(merged["followed"], false);
        assert_eq!(merge([&Value::Null, &Value::Null]), Value::Null);
        assert_eq!(merge([&canonical, &Value::Null]), canonical);
        // The same note on both sides is not duplicated.
        assert!(merge([&canonical, &json!({ "note": "Ancienne.", "date": "2026-04-01" })]).get("previous_notes").is_none());
    }

    #[test]
    fn render_dates_every_statement_even_without_the_followed_flag() {
        let action = json!({
            "note": "Je vise 2 EUR.", "date": "2026-12-21",
            "reasoning": "Position deja securisee.", "reasoning_date": "2026-12-22",
            "previous_notes": [{ "date": "2026-05-01", "note": "Je garde." }],
        });
        let lines = render(Some(&action), 500, 1);
        assert_eq!(lines[0], "- Note de l'utilisateur (2026-12-21): Je vise 2 EUR.");
        assert_eq!(lines[1], "- Note precedente de l'utilisateur (2026-05-01): Je garde.");
        assert_eq!(lines[2], "- Conclusion de votre derniere discussion (2026-12-22): Position deja securisee.");
        assert_eq!(render(Some(&action), 500, 0).len(), 2);
        assert!(render(None, 500, 1).is_empty() && render(Some(&Value::Null), 500, 1).is_empty());
        assert!(!speaks(Some(&json!({ "followed": true }))) && speaks(Some(&action)));
    }

    #[test]
    fn a_note_the_ai_worded_is_never_presented_as_his_own_words() {
        let action = json!({ "note": "The user wants to hold.", "date": "2026-04-17",
            "previous_notes": [{ "date": "2026-04-02", "note": "L\u{2019}utilisateur veut garder." }, { "date": "2026-04-01", "note": "Je garde." }] });
        assert_eq!(render(Some(&action), 200, 2), [
            "- Ce qu'il avait dit (reformulé) (2026-04-17): The user wants to hold.",
            "- Ce qu'il avait dit (reformulé) (2026-04-02): L\u{2019}utilisateur veut garder.",
            "- Note precedente de l'utilisateur (2026-04-01): Je garde.",
        ]);
        assert_eq!(current_note(Some(&action)), json!({ "note": "The user wants to hold.", "date": "2026-04-17", "reworded": true }));
        assert_eq!(current_note(None), json!({ "note": "", "date": "", "reworded": false }));
    }

    #[test]
    fn account_memory_is_scoped_and_ignores_the_legacy_portfolio_entry() {
        let mut store = json!({ "by_ticker": { "_PORTFOLIO": {
            "memory_narrative": "Remarque melangee.", "user_action": { "note": "Ailleurs.", "date": "2026-04-17" } } } });
        assert!(account_action(&store, "Compte Demo A").is_none());
        record_account(&mut store, "Compte Demo A", Some("Peu de risque ici."), None, "2026-12-31T10:00:00Z");
        assert_eq!(account_action(&store, " Compte Demo A ").unwrap()["note"], "Peu de risque ici.");
        assert!(account_action(&store, "Compte Demo B").is_none(), "no leak between accounts");
        assert!(account_action(&store, "").is_none());
        assert_eq!(store["by_ticker"]["_PORTFOLIO"]["user_action"]["note"], "Ailleurs.", "legacy entry untouched");
    }

    #[test]
    fn a_bare_stub_is_folded_into_its_canonical_entry() {
        let run_entry = |ticker: &str| json!({ "ticker": ticker, "signal_history": [{ "signal": "ACHAT" }], "memory_narrative": "Run." });
        let mut store = json!({ "by_ticker": {
            "ACME": { "ticker": "ACME", "memory_narrative": "Je crois au rebond.", "updated_at": "2026-12-31T15:40:05Z",
                      "user_action": { "note": "Je garde.", "date": "2026-12-31" } },
            "ACME.PA": run_entry("ACME"),
            // Saved without a note: maybe the run's own text, pre-filled.
            "ZED": { "ticker": "ZED", "memory_narrative": "Texte du run.", "news_themes": ["Dividende", "energie"], "updated_at": "2026-12-31T15:40:05Z" },
            "ZED.PA": { "ticker": "ZED", "signal_history": [{ "signal": "ACHAT" }], "memory_narrative": "Run.", "news_themes": ["Energie", "Dette"] },
            // A bare entry written by runs, and an ambiguous stub: untouched.
            "FOO": run_entry("FOO"), "FOO.PA": run_entry("FOO"),
            "BAR": { "ticker": "BAR", "memory_narrative": "x" }, "BAR.PA": run_entry("BAR"), "BAR.DE": run_entry("BAR"),
        } });
        assert!(fold_bare_ticker_stubs(&mut store));
        let by_ticker = store["by_ticker"].as_object().unwrap();
        assert!(!by_ticker.contains_key("ACME"));
        assert_eq!(by_ticker["ACME.PA"]["memory_narrative"], "Run.", "the run's thesis is untouched");
        assert_eq!(by_ticker["ACME.PA"]["user_action"]["reasoning"], "Je crois au rebond.");
        assert_eq!(by_ticker["ACME.PA"]["user_action"]["reasoning_date"], "2026-12-31");
        assert_eq!(by_ticker["ACME.PA"]["user_action"]["note"], "Je garde.");
        // Nothing of the stub is lost, and a text that may be the run's own is
        // never taken for the user's words.
        let zed = &by_ticker["ZED.PA"];
        assert!(!by_ticker.contains_key("ZED") && !speaks(zed.get("user_action")));
        assert_eq!(zed["news_themes"], json!(["Dividende", "energie", "Dette"]));
        assert_eq!(render(zed.get("user_action"), 200, 1), ["- These gardee en memoire apres une discussion (2026-12-31): Texte du run."]);
        assert!(by_ticker.contains_key("FOO") && by_ticker.contains_key("BAR"));
        assert!(!fold_bare_ticker_stubs(&mut store), "idempotent");
    }
}
