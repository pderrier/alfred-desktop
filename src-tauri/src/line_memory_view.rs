//! LLM-facing view of a line's cross-run memory — what `get_line_data`
//! serves to the model (codex MCP tool and native `dispatch_tool_direct`,
//! one funnel, so both engines see the same view).
//!
//! The persisted line-memory entry (`runtime-state/line-memory.json`) keeps
//! its full history: it feeds `sync_line_memory`, the line modal and the
//! scorecards. The model only needs the thesis and the recent signal trail.
//! Measured on a real 36-line run, the raw entry was ~60 % of each
//! `get_line_data` result, and a codex batch re-sends every tool result on
//! each model round, so this size multiplies across the batch.
//!
//! Every field of the persisted entry is classified [`KEPT_FIELDS`] or
//! [`DROPPED_FIELDS`]; the contract test
//! `line_memory_view_classifies_every_persisted_field` fails when the writer
//! adds a field nobody classified.

use serde_json::{json, Map, Value};

/// Signal-history entries served to the model (newest first).
pub const RECENT_SIGNALS: usize = 3;

/// Max chars of the one-line reason attached to each served signal.
pub const SIGNAL_REASON_MAX_CHARS: usize = 160;

/// Fields served as-is. `signal_history` is served trimmed (see
/// [`recent_signals`]); `memory_narrative` falls back to the legacy
/// `key_reasoning` when empty.
pub const KEPT_FIELDS: &[&str] = &[
    "schema_version",
    "signal",
    "conviction",
    "trend",
    "signal_history",
    "memory_narrative",
    "price_tracking",
    "price_data_unavailable",
    "news_themes",
    "user_action",
    "checks",
    "action_recommandee",
    "reanalyse_after",
    "reanalyse_reason",
    "deep_news_memory_summary",
    "deep_news_selected_url",
    "deep_news_quality_score",
    "deep_news_relevance",
    "deep_news_staleness",
    "structural_news_insights",
];

/// Fields never served, with why the model does not need them (the view is
/// a whitelist; this list exists for the classification contract test).
#[cfg(test)]
pub const DROPPED_FIELDS: &[(&str, &str)] = &[
    ("run_history", "full past syntheses: one-line reasons ride on signal_history"),
    ("last_recommendation", "duplicates signal_history[0] + its reason"),
    ("key_reasoning", "legacy name of memory_narrative"),
    ("deep_news_seen_urls", "already applied: seen articles are filtered out of news"),
    ("deep_news_banned_urls", "already applied: banned articles are filtered out of news"),
    ("deep_news_ban_reasons", "bookkeeping of the ban filter"),
    ("ticker", "the payload carries the line's ticker"),
    ("resolved_symbol", "identity of the entry, not a fact about the line"),
    ("updated_at", "write bookkeeping"),
    ("full_analysis_requests", "read by the stable-line gate"),
    ("run_id_last_update", "write bookkeeping"),
];

/// The model-facing view of a (sanitized) persisted line-memory entry.
/// `Null` / non-object input (no memory yet) passes through unchanged.
pub fn llm_view(entry: &Value) -> Value {
    let Some(source) = entry.as_object() else {
        return entry.clone();
    };
    let mut view = Map::new();
    for &key in KEPT_FIELDS {
        if let Some(value) = source.get(key) {
            view.insert(key.to_string(), value.clone());
        }
    }
    if text(source.get("memory_narrative")).is_empty() {
        if let Some(legacy) = source.get("key_reasoning").filter(|v| !text(Some(v)).is_empty()) {
            view.insert("memory_narrative".to_string(), legacy.clone());
        }
    }
    if source.contains_key("signal_history") {
        view.insert("signal_history".to_string(), recent_signals(source));
    }
    Value::Object(view)
}

/// The last [`RECENT_SIGNALS`] signals `{date, signal, conviction,
/// price_at_signal, reason}`, newest first. `reason` is the opening of the
/// synthesis the run wrote that day (`run_history`), cut at
/// [`SIGNAL_REASON_MAX_CHARS`]; omitted when no synthesis matches.
fn recent_signals(entry: &Map<String, Value>) -> Value {
    let runs = entry.get("run_history").and_then(Value::as_array).cloned().unwrap_or_default();
    let signals = entry.get("signal_history").and_then(Value::as_array).cloned().unwrap_or_default();
    let served = signals
        .iter()
        .take(RECENT_SIGNALS)
        .map(|signal| {
            let date = text(signal.get("date"));
            let mut out = json!({
                "date": date,
                "signal": signal.get("signal").cloned().unwrap_or(Value::Null),
                "conviction": signal.get("conviction").cloned().unwrap_or(Value::Null),
                "price_at_signal": signal.get("price_at_signal").cloned().unwrap_or(Value::Null),
            });
            let reason = runs
                .iter()
                .find(|run| !date.is_empty() && text(run.get("date")).starts_with(date.as_str()))
                .map(|run| one_line(&text(run.get("synthese")), SIGNAL_REASON_MAX_CHARS))
                .filter(|reason| !reason.is_empty());
            if let Some(reason) = reason {
                out["reason"] = json!(reason);
            }
            out
        })
        .collect();
    Value::Array(served)
}

/// The persisted position row as served to the model: without the
/// `memoire_ligne` collection hydration (the run-state copy the line modal
/// reads). The payload's `line_memory` is the model's memory.
pub fn position_for_llm(row: &Value) -> Value {
    let mut row = row.clone();
    if let Some(object) = row.as_object_mut() {
        object.remove("memoire_ligne");
    }
    row
}

fn text(value: Option<&Value>) -> String {
    value.and_then(Value::as_str).unwrap_or("").trim().to_string()
}

/// `s` on one line, cut at `max` chars on a char boundary (with `…`).
fn one_line(s: &str, max: usize) -> String {
    let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    let cut: String = flat.chars().take(max.saturating_sub(1)).collect();
    format!("{}\u{2026}", cut.trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry() -> Value {
        json!({
            "schema_version": 2,
            "ticker": "ACME",
            "signal": "CONSERVER",
            "conviction": "moderee",
            "trend": "stable",
            "memory_narrative": "",
            "key_reasoning": "Legacy thesis.",
            "signal_history": [
                {"date": "2026-03-04", "signal": "CONSERVER", "conviction": "moderee", "price_at_signal": 12.5, "run_id": "r4"},
                {"date": "2026-03-03", "signal": "ACHAT", "conviction": "forte", "price_at_signal": 11.0, "run_id": "r3"},
                {"date": "2026-03-02", "signal": "ACHAT", "conviction": "forte", "price_at_signal": 10.0, "run_id": "r2"},
                {"date": "2026-03-01", "signal": "SURVEILLANCE", "conviction": "faible", "price_at_signal": 9.0, "run_id": "r1"},
            ],
            "run_history": [
                {"date": "2026-03-04T10:00:00Z", "signal": "CONSERVER", "synthese": format!("Hold.\n  {}", "x".repeat(400))},
                {"date": "2026-03-03T10:00:00Z", "signal": "ACHAT", "synthese": "Buy the dip."},
            ],
            "last_recommendation": {"date": "2026-03-04T10:00:00Z", "signal": "CONSERVER"},
            "deep_news_seen_urls": ["https://example.test/a"],
            "deep_news_memory_summary": "Evolving news memory.",
        })
    }

    #[test]
    fn view_serves_recent_signals_with_one_line_reasons() {
        let view = llm_view(&entry());
        let signals = view["signal_history"].as_array().unwrap();
        assert_eq!(signals.len(), RECENT_SIGNALS);
        assert_eq!(signals[0]["date"], "2026-03-04");
        assert_eq!(signals[0]["price_at_signal"], 12.5);
        let reason = signals[0]["reason"].as_str().unwrap();
        assert!(reason.starts_with("Hold. xxx"), "whitespace flattened: {reason}");
        assert_eq!(reason.chars().count(), SIGNAL_REASON_MAX_CHARS);
        assert_eq!(signals[1]["reason"], "Buy the dip.");
        assert!(signals[2].get("reason").is_none(), "no synthesis that day → no reason");
        assert!(signals[0].get("run_id").is_none());
    }

    #[test]
    fn view_drops_history_dumps_and_bookkeeping() {
        let view = llm_view(&entry());
        for (field, _) in DROPPED_FIELDS {
            assert!(view.get(field).is_none(), "{field} must not be served");
        }
        assert_eq!(view["memory_narrative"], "Legacy thesis.", "legacy key_reasoning fallback");
        assert_eq!(view["deep_news_memory_summary"], "Evolving news memory.");
    }

    #[test]
    fn kept_and_dropped_fields_are_disjoint() {
        for (field, _) in DROPPED_FIELDS {
            assert!(!KEPT_FIELDS.contains(field), "{field} is both kept and dropped");
        }
    }

    #[test]
    fn view_passes_absent_memory_through() {
        assert_eq!(llm_view(&Value::Null), Value::Null);
        assert_eq!(llm_view(&json!({})), json!({}));
    }

    #[test]
    fn view_keeps_the_memory_section_rendering_identical() {
        // The native prompt renders `line_memory` through the shared
        // MEMOIRE LIGNE renderer: the view must not change a single line.
        let mut full = entry();
        full["memory_narrative"] = json!("Thesis holds.");
        full["price_tracking"] = json!({"last_signal": "ACHAT", "last_signal_date": "2026-03-03", "price_at_signal": 11.0, "return_since_signal_pct": 13.6});
        full["news_themes"] = json!(["margins", "guidance"]);
        full["user_action"] = json!({"followed": true, "date": "2026-03-05", "note": "bought"});
        assert_eq!(
            crate::llm_prompts::build_memory_section(Some(&llm_view(&full))),
            crate::llm_prompts::build_memory_section(Some(&full)),
        );
    }

    #[test]
    fn position_for_llm_strips_only_the_hydrated_memory() {
        let row = json!({"ticker": "ACME", "quantite": 3, "memoire_ligne": {"run_history": []}});
        assert_eq!(position_for_llm(&row), json!({"ticker": "ACME", "quantite": 3}));
        assert_eq!(position_for_llm(&Value::Null), Value::Null);
    }
}
