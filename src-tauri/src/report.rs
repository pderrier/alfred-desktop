use std::fs;

use anyhow::{anyhow, Result};
use serde_json::json;

use crate::helpers::{
    now_iso_string, run_state_update_lock, safe_text, safe_upper,
};
use crate::paths::{
    resolve_report_history_dir, resolve_reports_dir,
    resolve_runtime_state_dir,
};
use crate::run_state::load_run_by_id;
use crate::storage::write_json_file;

// ── Line-id helpers ──

fn as_line_id(value: &serde_json::Value) -> String {
    let direct = safe_text(value.get("line_id"));
    if !direct.is_empty() {
        return direct;
    }
    let ticker = safe_upper(value.get("ticker"));
    if ticker.is_empty() {
        return String::new();
    }
    let line_type = {
        let raw = crate::helpers::safe_lower(value.get("type"));
        if raw.is_empty() {
            "position".to_string()
        } else {
            raw
        }
    };
    format!("{line_type}:{ticker}")
}

fn line_ticker(line_id: &str) -> String {
    let safe = line_id.trim();
    if safe.is_empty() {
        return String::new();
    }
    safe.split(':').last().unwrap_or_default().trim().to_ascii_uppercase()
}

fn push_ticker_issue(
    by_ticker: &mut serde_json::Map<String, serde_json::Value>,
    ticker: &str,
    issue: &str,
) {
    let safe_ticker = ticker.trim().to_ascii_uppercase();
    if safe_ticker.is_empty() || issue.trim().is_empty() {
        return;
    }
    let entry = by_ticker
        .entry(safe_ticker)
        .or_insert_with(|| serde_json::Value::Array(Vec::new()));
    if let Some(items) = entry.as_array_mut() {
        items.push(serde_json::Value::String(issue.trim().to_string()));
    }
}

/// Expected line_ids = the set of lines this run actually dispatched for
/// analysis. Two corroborating sources are unioned so the expected set stays
/// coherent with what was analysed even if the run_state persistence channels
/// race (the in-memory cache and direct-to-disk compose writes can momentarily
/// disagree on `watchlist.items`):
///
/// 1. **Declared inputs** — `portfolio.positions[]` (sold lines excepted) +
///    `watchlist.items[]`. The
///    canonical source: these are the rows fed to the dispatch worker.
/// 2. **Corroborated recommendations** — any `pending_recommandations[]` entry
///    whose bare ticker also has a `line_status` entry. A recommendation only
///    exists for a line the run dispatched, and `line_status[ticker]` is written
///    the moment a line is dispatched (`update_line_status(.., "collecting")`),
///    so the pair proves the line was a real dispatched input — NOT an LLM
///    hallucination. This recovers `type:ticker` ids (e.g. `watchlist:MRN`) when
///    `watchlist.items` was dropped by a flush race, without ever whitelisting a
///    reco for a ticker that was never dispatched.
///
/// The `line_status` corroboration is load-bearing: dropping it would let a
/// reco for an off-portfolio ticker silence the `unexpected_line_recommendation`
/// check that exists to catch exactly that.
pub fn derive_expected_line_ids(run_state: &serde_json::Value) -> Vec<String> {
    let mut ids = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (line_type, rows) in [
        ("position", run_state.get("portfolio").and_then(|v| v.get("positions")).and_then(|v| v.as_array())),
        ("watchlist", run_state.get("watchlist").and_then(|v| v.get("items")).and_then(|v| v.as_array())),
    ] {
        for row in rows.unwrap_or(&Vec::new()) {
            let ticker = safe_upper(row.get("ticker"));
            if ticker.is_empty() || crate::native_collection_helpers::is_sold_line(row) {
                continue;
            }
            let line_id = format!("{line_type}:{ticker}");
            if seen.insert(line_id.clone()) {
                ids.push(line_id);
            }
        }
    }

    // Source 2: recommendations corroborated by a line_status entry for the
    // same ticker. Tickers with a status row were genuinely dispatched.
    let dispatched_tickers: std::collections::HashSet<String> = run_state
        .get("line_status")
        .and_then(|v| v.as_object())
        .map(|map| map.keys().map(|k| k.trim().to_ascii_uppercase()).collect())
        .unwrap_or_default();
    if let Some(recs) = run_state
        .get("pending_recommandations")
        .and_then(|v| v.as_array())
    {
        for rec in recs {
            let line_id = as_line_id(rec);
            if line_id.is_empty() {
                continue;
            }
            let ticker = line_ticker(&line_id);
            if ticker.is_empty() || !dispatched_tickers.contains(&ticker) {
                continue;
            }
            if seen.insert(line_id.clone()) {
                ids.push(line_id);
            }
        }
    }

    ids.sort();
    ids
}

/// Set of expected line_ids that currently have NO recommendation in
/// `pending_recommandations`. This is the load-bearing coverage gap shared by
/// the MCP `check_coverage` tool (`mcp_server::tool_check_coverage`) and the
/// synthesis-turn targeted re-analysis loop
/// (`native_mcp_analysis::reanalyze_missing_lines`). Returned sorted, matching
/// `derive_expected_line_ids`, so callers get deterministic ordering.
///
/// A recommendation is considered "covering" a line iff its resolved line_id
/// (via `as_line_id` — direct `line_id` or `type:ticker` reconstruction) is in
/// the expected set. Duplicates and unexpected recommendations do not affect
/// the *missing* set (they are surfaced separately by `tool_check_coverage`).
pub fn missing_line_ids(run_state: &serde_json::Value) -> Vec<String> {
    let expected = derive_expected_line_ids(run_state);
    let covered: std::collections::HashSet<String> = run_state
        .get("pending_recommandations")
        .and_then(|v| v.as_array())
        .map(|recs| {
            recs.iter()
                .map(as_line_id)
                .filter(|id| !id.is_empty())
                .collect()
        })
        .unwrap_or_default();
    expected
        .into_iter()
        .filter(|id| !covered.contains(id))
        .collect()
}

// ── Action enrichment from line recommendations ──

// Held-position signals that warrant a portfolio `actions_immediates` entry.
//
// Watchlist Curation v2 (D1): the watchlist verdict vocabulary
// (ENTRER | ACHAT_SUR_REPLI | SURVEILLER | ECARTER) is DELIBERATELY absent
// here. A validated watchlist proposal is an *opportunity*, surfaced in the
// synthesis `opportunites_watchlist` field — never an immediate portfolio
// move (the user holds no position to act on). `enrich_actions_from_*` also
// hard-excludes `type == "watchlist"` rows below, so a verdict like
// ACHAT_SUR_REPLI (which would substring-match "ACHAT") can never leak into
// actions_immediates. The type guard is the load-bearing exclusion; this
// list stays held-only by design.
const ACTIONABLE_SIGNALS: &[&str] = &[
    "ACHAT_FORT", "ACHAT", "RENFORCEMENT", "ALLEGEMENT", "VENTE",
];

fn conviction_priority(conviction: &str) -> u8 {
    match conviction.to_lowercase().as_str() {
        "forte" => 1,
        "moderee" | "modérée" => 2,
        "faible" => 3,
        _ => 4,
    }
}

fn signal_priority(signal: &str) -> u8 {
    let upper = signal.to_uppercase();
    if upper.contains("VENTE") { return 1; }
    if upper.contains("ALLEG") { return 2; }
    if upper.contains("ACHAT_FORT") { return 3; }
    if upper.contains("ACHAT") { return 4; }
    if upper.contains("RENFORC") { return 5; }
    10
}

/// Maximum number of `actions_immediates` in a report (validated by
/// `validate_immediate_actions` and the MCP `validate_synthesis` tool).
pub(crate) const MAX_IMMEDIATE_ACTIONS: usize = 5;

fn rec_text<'a>(rec: &'a serde_json::Value, key: &str) -> &'a str {
    rec.get(key).and_then(|v| v.as_str()).unwrap_or_default()
}

/// An `actions_immediates` entry derived from an actionable line
/// recommendation — valid by construction: the limit price and quantity come
/// from the line's own `action_recommandee` (P2-7 extraction), and the order
/// type follows the price (LIMIT when a limit price exists, else MARKET).
/// `None` when the text depends on a price that cannot be read.
fn action_from_recommendation(rec: &serde_json::Value, run_state: &serde_json::Value) -> Option<serde_json::Value> {
    let signal = rec_text(rec, "signal").to_uppercase();
    let conviction = rec_text(rec, "conviction");
    let action_rec = rec_text(rec, "action_recommandee");
    let mut action = json!({
        "ticker": rec_text(rec, "ticker").to_uppercase(),
        "nom": rec_text(rec, "nom"),
        "action": signal,
        "limit_price": serde_json::Value::Null,
        "quantity": serde_json::Value::Null,
        "estimated_amount_eur": serde_json::Value::Null,
        "rationale": if action_rec.is_empty() {
            format!("Signal {} (conviction {})", signal, conviction)
        } else {
            action_rec.to_string()
        },
        "_source": crate::llm_post_processing::DERIVED_ORDER,
        "_conviction": conviction,
    });
    crate::llm_post_processing::backfill_action_immediate(
        &mut action,
        &crate::card_figures::LineFigures::of(run_state, rec_text(rec, "ticker")),
    );
    (!crate::llm_post_processing::is_unpriced_derived_order(&action)).then_some(action)
}

fn action_sort_key(action: &serde_json::Value) -> (u8, u8) {
    let conviction = action
        .get("_conviction")
        .or_else(|| action.get("conviction"))
        .and_then(|v| v.as_str())
        .unwrap_or("faible");
    (
        conviction_priority(conviction),
        signal_priority(action.get("action").and_then(|v| v.as_str()).unwrap_or("")),
    )
}

/// Complete LLM-generated actions_immediates with actionable line
/// recommendations the LLM missed, up to `MAX_IMMEDIATE_ACTIONS` in total
/// (the strongest candidates — conviction, then signal — fill the free
/// slots), then order everything by conviction (forte first) then signal and
/// renumber priorities.
///
/// `pub(crate)` so the type-guard regression test in `tests.rs` can exercise the
/// `type == "watchlist"` exclusion directly (the load-bearing exclusion below),
/// without driving the whole compose pipeline.
pub(crate) fn enrich_actions_from_recommendations(
    llm_actions: &[serde_json::Value],
    recommendations: &[serde_json::Value],
    run_state: &serde_json::Value,
) -> Vec<serde_json::Value> {
    let mut actions = llm_actions.to_vec();
    let existing_tickers: std::collections::HashSet<String> = actions
        .iter()
        .filter_map(|a| a.get("ticker").and_then(|v| v.as_str()))
        .map(|t| t.to_uppercase())
        .collect();

    let mut candidates: Vec<serde_json::Value> = recommendations
        .iter()
        .filter(|rec| {
            let signal = rec_text(rec, "signal").to_uppercase();
            let ticker = rec_text(rec, "ticker").to_uppercase();
            let rec_type = rec.get("type").and_then(|v| v.as_str()).unwrap_or("position");
            !ticker.is_empty()
                && rec_type != "watchlist"
                && ACTIONABLE_SIGNALS.iter().any(|s| signal.contains(s))
                && !existing_tickers.contains(&ticker)
        })
        .filter_map(|rec| action_from_recommendation(rec, run_state))
        .collect();
    candidates.sort_by_key(action_sort_key);
    let free_slots = MAX_IMMEDIATE_ACTIONS.saturating_sub(actions.len());
    let injected = candidates.len().min(free_slots);
    actions.extend(candidates.into_iter().take(free_slots));

    actions.sort_by_key(action_sort_key);
    for (i, action) in actions.iter_mut().enumerate() {
        if let Some(obj) = action.as_object_mut() {
            obj.insert("priority".to_string(), json!(i + 1));
        }
    }

    if injected > 0 {
        eprintln!(
            "[report] enriched actions_immediates: {} from LLM + {injected} auto-injected from recommendations",
            llm_actions.len(),
        );
    }

    actions
}

// ── Action normalization ──

/// Normalize `order_type` on a single action to the canonical {MARKET, LIMIT}
/// contract before validation. The LLM frequently omits `order_type` (or emits
/// a French/empty value) while still expressing intent through `limit_price`.
///
/// Rule (matches the order-placement default at `command_handlers.rs` and the
/// LIMIT⇒`limit_price`>0 / MARKET⇒no `limit_price` invariants):
///   * order_type already MARKET or LIMIT → leave untouched.
///   * otherwise, infer: a populated positive `limit_price` ⇒ "LIMIT",
///     else ⇒ "MARKET".
///
/// This is a deterministic enrichment of incomplete LLM output to the canonical
/// shape (parallel to the P2-7 `limit_price` backfill), NOT a validation-error
/// suppressor: a LIMIT with no price still fails `price_limit_required_for_limit`,
/// and a MARKET that carries a stray price still fails the forbidden-price check.
/// Returns `true` when `order_type` was written/changed (for audit logging).
pub(crate) fn normalize_action_order_type(action: &mut serde_json::Value) -> bool {
    let Some(obj) = action.as_object_mut() else {
        return false;
    };
    let has_camel = obj.contains_key("orderType");
    let current = safe_upper(obj.get("order_type").or_else(|| obj.get("orderType")));
    let already_canonical = current == safe_text(obj.get("order_type"))
        && matches!(current.as_str(), "MARKET" | "LIMIT")
        && !has_camel;
    if already_canonical {
        // Single canonical `order_type` already holds MARKET/LIMIT — nothing to do.
        return false;
    }

    let canonical = if matches!(current.as_str(), "MARKET" | "LIMIT") {
        // Valid value but wrong spelling/case (e.g. camelCase or lowercase) —
        // converge to the uppercase snake_case key.
        current
    } else {
        // Missing/invalid value — infer from a populated positive limit_price.
        let has_limit_price = obj
            .get("limit_price")
            .or_else(|| obj.get("limitPrice"))
            .and_then(|v| v.as_f64())
            .map(|v| v > 0.0)
            .unwrap_or(false);
        if has_limit_price { "LIMIT".to_string() } else { "MARKET".to_string() }
    };
    // Remove the stray camelCase variant so validation reads a single canonical key.
    obj.remove("orderType");
    obj.insert(
        "order_type".to_string(),
        serde_json::Value::String(canonical),
    );
    true
}

/// Apply `normalize_action_order_type` to every element of an actions array.
/// Returns the number of actions whose `order_type` was written/changed.
pub(crate) fn normalize_actions_order_type(actions: &mut serde_json::Value) -> usize {
    let Some(arr) = actions.as_array_mut() else {
        return 0;
    };
    let mut count = 0;
    for action in arr.iter_mut() {
        if normalize_action_order_type(action) {
            count += 1;
        }
    }
    count
}

// ── Validation ──

fn validate_synthesis_quality(synthese: &str) -> Vec<String> {
    let mut errors = Vec::new();
    if synthese.trim().chars().count() < 100 {
        errors.push("synthese_marche_too_short".to_string());
    }
    errors
}

pub(crate) fn validate_immediate_actions(actions: &[serde_json::Value]) -> (Vec<String>, serde_json::Map<String, serde_json::Value>) {
    let mut errors = Vec::new();
    let mut by_ticker = serde_json::Map::new();
    if actions.len() > MAX_IMMEDIATE_ACTIONS {
        errors.push("actions_immediates_too_many".to_string());
    }
    let mut seen_priorities = std::collections::HashSet::new();
    for (index, action) in actions.iter().enumerate() {
        let prefix = format!("actions_immediates_invalid:{index}");
        let ticker = safe_upper(action.get("ticker"));
        let label = safe_upper(action.get("action"));
        let order_type = safe_upper(action.get("order_type").or_else(|| action.get("orderType")));
        let rationale = safe_text(action.get("rationale"));
        let priority = action.get("priority").and_then(|v| v.as_i64());
        let quantity = action.get("quantity").and_then(|v| v.as_f64());
        // Canonical limit-price field is `limit_price` (emitted by the LLM, by
        // the auto-injection path, and filled by the P2-7 backfill). The legacy
        // `price_limit`/`priceLimit` spellings are tolerated only as a read
        // fallback so an older draft still validates.
        let limit_price = action
            .get("limit_price")
            .or_else(|| action.get("limitPrice"))
            .or_else(|| action.get("price_limit"))
            .or_else(|| action.get("priceLimit"))
            .and_then(|v| v.as_f64());
        let estimated_amount = action
            .get("estimated_amount_eur")
            .or_else(|| action.get("estimatedAmountEur"))
            .and_then(|v| v.as_f64());
        let mut action_errors = Vec::new();
        if ticker.is_empty() {
            action_errors.push(format!("{prefix}:ticker_required"));
        }
        if label.is_empty() {
            action_errors.push(format!("{prefix}:action_required"));
        }
        if !matches!(order_type.as_str(), "MARKET" | "LIMIT") {
            action_errors.push(format!("{prefix}:order_type_invalid"));
        }
        if rationale.is_empty() {
            action_errors.push(format!("{prefix}:rationale_required"));
        }
        if !matches!(priority, Some(value) if (1..=MAX_IMMEDIATE_ACTIONS as i64).contains(&value)) {
            action_errors.push(format!("{prefix}:priority_invalid"));
        } else if !seen_priorities.insert(priority.unwrap()) {
            action_errors.push(format!("actions_immediates_duplicate_priority:{}", priority.unwrap()));
        }
        let is_transactional = matches!(label.as_str(), "ACHETER" | "RENFORCER" | "ALLEGER" | "VENDRE");
        if is_transactional && !matches!(quantity, Some(value) if value > 0.0) {
            action_errors.push(format!("{prefix}:quantity_invalid"));
        }
        if is_transactional && !matches!(estimated_amount, Some(value) if value > 0.0) {
            action_errors.push(format!("{prefix}:estimated_amount_invalid"));
        }
        if !is_transactional && matches!(estimated_amount, Some(value) if value < 0.0) {
            action_errors.push(format!("{prefix}:estimated_amount_invalid"));
        }
        if order_type == "LIMIT" && !matches!(limit_price, Some(value) if value > 0.0) {
            action_errors.push(format!("{prefix}:price_limit_required_for_limit"));
        }
        if order_type == "MARKET" && matches!(limit_price, Some(value) if value > 0.0) {
            action_errors.push(format!("{prefix}:price_limit_forbidden_for_market"));
        }
        for issue in action_errors {
            if !ticker.is_empty() {
                push_ticker_issue(&mut by_ticker, &ticker, &issue);
            }
            errors.push(issue);
        }
    }
    (errors, by_ticker)
}

pub(crate) fn validate_recommendation_coverage(
    recommendations: &[serde_json::Value],
    expected_line_ids: &[String],
) -> (Vec<String>, serde_json::Map<String, serde_json::Value>) {
    let mut errors = Vec::new();
    let mut by_ticker = serde_json::Map::new();
    let mut by_line = std::collections::HashMap::new();
    for rec in recommendations {
        let line_id = as_line_id(rec);
        let ticker = {
            let direct = safe_upper(rec.get("ticker"));
            if direct.is_empty() {
                line_ticker(&line_id)
            } else {
                direct
            }
        };
        if line_id.is_empty() {
            let issue = "recommendation_line_id_missing".to_string();
            push_ticker_issue(&mut by_ticker, &ticker, &issue);
            errors.push(issue);
            continue;
        }
        if by_line.insert(line_id.clone(), true).is_some() {
            let issue = format!("duplicate_line_result:{line_id}");
            push_ticker_issue(&mut by_ticker, &ticker, &issue);
            errors.push(issue);
            continue;
        }
        let synthese = safe_text(rec.get("synthese"));
        if synthese.chars().count() < 80 {
            let issue = format!("line_synthese_too_short:{line_id}");
            push_ticker_issue(&mut by_ticker, &ticker, &issue);
            errors.push(issue);
        }
        if rec
            .get("line_validation")
            .and_then(|v| v.get("ok"))
            .and_then(|v| v.as_bool())
            == Some(false)
        {
            let issue = format!("line_incomplete:{line_id}");
            push_ticker_issue(&mut by_ticker, &ticker, &issue);
            errors.push(issue);
        }
    }
    let expected: std::collections::HashSet<String> = expected_line_ids.iter().cloned().collect();
    for line_id in expected.iter() {
        if !by_line.contains_key(line_id) {
            let issue = format!("missing_line_recommendation:{line_id}");
            push_ticker_issue(&mut by_ticker, &line_ticker(line_id), &issue);
            errors.push(issue);
        }
    }
    for line_id in by_line.keys() {
        if !expected.contains(line_id) {
            let issue = format!("unexpected_line_recommendation:{line_id}");
            push_ticker_issue(&mut by_ticker, &line_ticker(line_id), &issue);
            errors.push(issue);
        }
    }
    (errors, by_ticker)
}

fn merge_ticker_issue_maps(
    left: serde_json::Map<String, serde_json::Value>,
    right: serde_json::Map<String, serde_json::Value>,
) -> serde_json::Map<String, serde_json::Value> {
    let mut merged = left;
    for (ticker, issues) in right {
        let entry = merged
            .entry(ticker)
            .or_insert_with(|| serde_json::Value::Array(Vec::new()));
        if let (Some(target), Some(source)) = (entry.as_array_mut(), issues.as_array()) {
            target.extend(source.iter().cloned());
        }
    }
    merged
}

// ── Report persistence (every synthesis path) ──

fn save_report_artifact(
    run_id: &str,
    account: &str,
    payload: &serde_json::Value,
) -> Result<(String, String, String, String)> {
    let saved_at = now_iso_string();
    let timestamp_file_part = saved_at
        .replace('-', "")
        .replace(':', "")
        .split('.')
        .next()
        .unwrap_or_default()
        .replace('T', "_");
    let reports_dir = resolve_reports_dir();
    let history_dir = resolve_report_history_dir();
    fs::create_dir_all(&reports_dir)?;
    fs::create_dir_all(&history_dir)?;
    let latest_path = reports_dir.join("latest.json");
    let history_filename = format!("{timestamp_file_part}_{run_id}.json");
    let history_path = history_dir.join(&history_filename);
    let artifact = json!({
        "run_id": run_id,
        "account": account,
        "saved_at": saved_at,
        "payload": payload
    });
    write_json_file(&latest_path, &artifact)?;
    write_json_file(&history_path, &artifact)?;
    Ok((
        saved_at,
        history_filename,
        latest_path.to_string_lossy().to_string(),
        history_path.to_string_lossy().to_string(),
    ))
}

pub fn persist_retry_global_synthesis(run_id: &str, generated_draft: &serde_json::Value) -> Result<serde_json::Value> {
    let run_path = resolve_runtime_state_dir().join(format!("{run_id}.json"));
    let mut run_state = load_run_by_id(run_id)?;
    let pending_recommendations = run_state
        .get("pending_recommandations")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if pending_recommendations.is_empty() {
        return Err(anyhow!("global_synthesis_retry_not_available:{run_id}"));
    }
    let synthese = safe_text(generated_draft.get("synthese_marche"));
    let llm_actions = generated_draft
        .get("actions_immediates")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut actions = enrich_actions_from_recommendations(&llm_actions, &pending_recommendations, &run_state);
    // P2-7 — backfill `limit_price` and `estimated_amount_eur` from rationale.
    // This is the SECOND funnel point (the first is `tool_validate_synthesis`
    // in the MCP path). All non-MCP synthesis flows converge here:
    //   - synthesis fallback in native_mcp_analysis.rs (LLM failed validation)
    //   - MCP finalize_report (already-backfilled actions pass through idempotent)
    // Calling the helper twice in the MCP success path is intentional and safe:
    // `backfill_action_immediate` is idempotent (never overwrites populated values).
    {
        let mut actions_value = serde_json::Value::Array(actions);
        let mutated_count =
            crate::llm_post_processing::backfill_actions_immediates(&mut actions_value, &run_state);
        if mutated_count > 0 {
            crate::debug_log(&format!(
                "[p2-7] backfilled {mutated_count} action_immediate(s) at persist for run {run_id}"
            ));
        }
        // Normalize `order_type` AFTER the limit_price backfill so an action
        // that just gained a limit_price is correctly inferred as LIMIT, and a
        // missing/non-canonical order_type defaults to MARKET (the backfill
        // has already made LIMIT of a text that depends on a price). This is what
        // keeps a perfectly valid LLM action (e.g. RENFORCEMENT with a price but
        // no order_type) from tripping `order_type_invalid`.
        let normalized_count = normalize_actions_order_type(&mut actions_value);
        if normalized_count > 0 {
            crate::debug_log(&format!(
                "[order-type] normalized {normalized_count} action_immediate(s) at persist for run {run_id}"
            ));
        }
        // Last gate of every path (validated draft, text of an unfinished
        // turn, order derived from a line): never sell more than is held.
        let ordered = actions_value.as_array().cloned().unwrap_or_default();
        actions = crate::strategy_context::drop_oversold_actions(&run_state, ordered);
    }
    let expected_line_ids = derive_expected_line_ids(&run_state);
    let synthesis_errors = validate_synthesis_quality(&synthese);
    let (action_errors, action_by_ticker) = validate_immediate_actions(&actions);
    let recommendation_values = pending_recommendations.clone();
    let (recommendation_errors, recommendation_by_ticker) =
        validate_recommendation_coverage(&recommendation_values, &expected_line_ids);
    let mut global_errors = Vec::new();
    global_errors.extend(synthesis_errors);
    global_errors.extend(action_errors);
    global_errors.extend(recommendation_errors);
    let corrections = json!({
        "global": global_errors,
        "by_ticker": serde_json::Value::Object(merge_ticker_issue_maps(action_by_ticker, recommendation_by_ticker))
    });
    // Log validation issues but don't reject the draft — a slightly imperfect
    // synthesis is much better than the generic degraded fallback text.
    let has_issues = !corrections
        .get("global")
        .and_then(|v| v.as_array())
        .map(|rows| rows.is_empty())
        .unwrap_or(true);
    if has_issues {
        let issue_summary = corrections["global"]
            .as_array()
            .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join(", "))
            .unwrap_or_default();
        crate::debug_log(&format!("report: synthesis validation warnings (kept): {issue_summary}"));
    }
    // Phase 2b: theme concentration data
    let theme_concentration = crate::native_mcp_analysis::compute_theme_concentration(run_id);

    // P1-57 — backfill `sector` on each reco from `run_state.market[ticker]`.
    // The LLM does not reliably copy the slug from its tool context into reco
    // output (0/15 in run `019e3c8cce63`), so we enrich authoritatively here
    // before the recos land in `composed_payload`. Pure additive field per the
    // snapshot UI contract — never modifies existing reco fields.
    let mut enriched_recommendations = serde_json::Value::Array(pending_recommendations.clone());
    let market_view = run_state.get("market").cloned().unwrap_or(serde_json::Value::Null);
    let enriched_count = crate::mcp_server::enrich_recommendations_with_sector(
        &mut enriched_recommendations,
        &market_view,
    );
    if enriched_count > 0 {
        crate::debug_log(&format!(
            "[p1-57] backfilled sector on {enriched_count}/{} reco(s) for run {run_id}",
            pending_recommendations.len()
        ));
    }

    // P1-61 — attach `current_weight_pct` (Rust-computed from positions) and
    // `weight_delta_pct` (target − current) to every recommendation. The LLM
    // is responsible for `target_weight_pct`; everything else is server-side.
    // Pure additive per the snapshot UI contract — `target_weight_pct` is
    // never mutated, only consulted.
    let positions_view = run_state
        .get("portfolio")
        .and_then(|p| p.get("positions"))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let weighted_count = crate::mcp_server::enrich_recommendations_with_weight(
        &mut enriched_recommendations,
        &positions_view,
    );
    if weighted_count > 0 {
        crate::debug_log(&format!(
            "[p1-61] attached weight fields on {weighted_count}/{} reco(s) for run {run_id}",
            pending_recommendations.len()
        ));
    }

    let payload = json!({
        "date": now_iso_string(),
        "valeur_portefeuille": run_state.get("portfolio").and_then(|v| v.get("valeur_totale")).and_then(|v| v.as_f64()).unwrap_or(0.0),
        "plus_value_totale": run_state.get("portfolio").and_then(|v| v.get("plus_value_totale")).and_then(|v| v.as_f64()).unwrap_or(0.0),
        "liquidites": run_state.get("portfolio").and_then(|v| v.get("liquidites")).and_then(|v| v.as_f64()).unwrap_or(0.0),
        "synthese_marche": synthese,
        "actions_immediates": actions,
        // A2 — structured envelope allocation (additive; absent → null).
        "allocation_enveloppe": generated_draft.get("allocation_enveloppe").cloned().unwrap_or(serde_json::Value::Null),
        "llm_utilise": generated_draft.get("llm_utilise").cloned().unwrap_or_else(|| json!("litellm")),
        "recommandations": enriched_recommendations,
        "theme_concentration": theme_concentration
    });
    let account = run_state.get("account").and_then(|v| v.as_str()).unwrap_or("");
    let (saved_at, history_filename, latest_path_str, history_path_str) =
        save_report_artifact(run_id, account, &payload)?;
    if let Some(object) = run_state.as_object_mut() {
        object.insert("validation_corrections".to_string(), corrections.clone());
        object.insert("composed_payload".to_string(), payload.clone());
        object.insert("composed_payload_updated_at".to_string(), serde_json::Value::String(now_iso_string()));
        object.insert("report_artifacts".to_string(), json!({
            "run_id": run_id,
            "saved_at": saved_at,
            "history_filename": history_filename,
            "latest_path": latest_path_str,
            "history_path": history_path_str
        }));
    }
    let mut orch = crate::models::RunOrchestration::from_run_state(&run_state);
    orch.set_completed();
    orch.apply_to(&mut run_state);
    {
        let _lock = run_state_update_lock();
        write_json_file(&run_path, &run_state)?;
    }
    Ok(json!({
        "ok": true,
        "run_id": run_id,
        "generated_draft": generated_draft,
        "report": {
            "ok": true,
            "run_id": run_id,
            "num_recommandations": recommendation_values.len(),
            "composed_payload_updated_at": run_state.get("composed_payload_updated_at").cloned().unwrap_or(serde_json::Value::Null),
            "latest_report_path": latest_path_str,
            "history_report_path": history_path_str,
            "errors": corrections.get("global").cloned().unwrap_or_else(|| json!([])),
            "corrections": corrections
        }
    }))
}

