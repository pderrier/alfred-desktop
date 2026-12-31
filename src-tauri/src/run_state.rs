use std::{fs, io::Write};

use anyhow::{anyhow, Result};
use serde_json::json;

use crate::helpers::{
    new_run_id, now_iso_string, parse_timestamp_millis, read_json_env_override,
    safe_portfolio_source, safe_trimmed_option,
};
use crate::local_http::{parse_http_url, request_http_json};
use crate::paths::{
    resolve_audit_log_path, resolve_control_plane_base_url, resolve_latest_report_path,
    resolve_report_history_dir, resolve_runtime_state_dir,
    resolve_source_snapshot_store_path,
};
use crate::storage::{read_json_file, write_json_file};

fn resolve_run_updated_at(payload: &serde_json::Value, metadata: &fs::Metadata) -> String {
    payload
        .get("updated_at")
        .and_then(|v| v.as_str())
        .or_else(|| {
            payload
                .get("orchestration")
                .and_then(|v| v.get("finished_at"))
                .and_then(|v| v.as_str())
        })
        .or_else(|| {
            payload
                .get("orchestration")
                .and_then(|v| v.get("started_at"))
                .and_then(|v| v.as_str())
        })
        .or_else(|| payload.get("created_at").and_then(|v| v.as_str()))
        .map(|v| v.to_string())
        .or_else(|| {
            metadata
                .modified()
                .ok()
                .and_then(|ts| chrono::DateTime::<chrono::Utc>::from(ts).to_rfc3339_opts(chrono::SecondsFormat::Millis, true).into())
        })
        .unwrap_or_default()
}

pub fn build_run_summary(payload: &serde_json::Value, metadata: Option<&fs::Metadata>) -> Option<serde_json::Value> {
    let run_id = payload.get("run_id").and_then(|v| v.as_str())?;
    let orchestration = payload
        .get("orchestration")
        .and_then(|v| v.as_object());
    let pending_recommendations = payload
        .get("pending_recommandations")
        .and_then(|v| v.as_array())
        .map(|rows| rows.len())
        .unwrap_or(0);
    let collected_positions = payload
        .get("portfolio")
        .and_then(|v| v.get("positions"))
        .and_then(|v| v.as_array())
        .map(|rows| rows.len())
        .unwrap_or(0);
    // A run only has "partial artifacts" when it is genuinely incomplete:
    // either the orchestration is still running/failed/aborted, OR the
    // synthesis text is missing/empty. A completed run with non-empty
    // synthese_marche MUST NOT advertise partial artifacts — otherwise the
    // UI shows "Partial latest-run artifact" on successful runs.
    let orch_status = orchestration
        .and_then(|obj| obj.get("status"))
        .and_then(|v| v.as_str())
        .or_else(|| payload.get("status").and_then(|v| v.as_str()))
        .unwrap_or("unknown");
    let is_incomplete_status = matches!(
        orch_status,
        "running" | "failed" | "aborted" | "unknown" | ""
    );
    let synthesis_text = payload
        .get("synthese_marche")
        .and_then(|v| v.as_str())
        .or_else(|| {
            payload
                .get("composed_payload")
                .and_then(|v| v.get("synthese_marche"))
                .and_then(|v| v.as_str())
        })
        .map(str::trim)
        .unwrap_or("");
    let synthesis_present = !synthesis_text.is_empty();
    let has_any_artifacts = pending_recommendations > 0
        || collected_positions > 0
        || payload
            .get("composed_payload")
            .map(|v| v.is_object())
            .unwrap_or(false);
    // Partial = there ARE artifacts AND (run not finished OR no synthesis yet).
    // Completed/completed_degraded runs with synthesis → not partial.
    let has_partial_artifacts =
        has_any_artifacts && (is_incomplete_status || !synthesis_present);
    let updated_at = metadata
        .map(|stats| resolve_run_updated_at(payload, stats))
        .or_else(|| {
            payload
                .get("updated_at")
                .and_then(|v| v.as_str())
                .map(|v| v.to_string())
        })
        .unwrap_or_default();
    // Surface synthesis validation warnings so the UI can show them as a
    // quality indicator (instead of dropping/labeling the run as failed). The
    // `validation_corrections.global` array is persisted by `report.rs` at
    // compose time and lists items like `actions_immediates_too_many`,
    // `actions_immediates_invalid:5:priority_invalid`, etc. We surface just
    // the count + the raw codes so the JS layer can render a non-blocking
    // notice without having to re-read the full corrections object.
    let validation_warnings: Vec<String> = payload
        .get("validation_corrections")
        .and_then(|v| v.get("global"))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let validation_warning_count = validation_warnings.len();
    Some(json!({
        "run_id": run_id,
        "account": payload.get("account").cloned().unwrap_or(serde_json::Value::Null),
        "status": orchestration
            .and_then(|obj| obj.get("status"))
            .and_then(|v| v.as_str())
            .or_else(|| payload.get("status").and_then(|v| v.as_str()))
            .unwrap_or("unknown"),
        "stage": orchestration
            .and_then(|obj| obj.get("stage"))
            .and_then(|v| v.as_str()),
        "updated_at": updated_at,
        "partial_artifacts_available": has_partial_artifacts,
        "collected_positions_count": collected_positions,
        "pending_recommendations_count": pending_recommendations,
        "validation_warnings": validation_warnings,
        "validation_warning_count": validation_warning_count
    }))
}

pub fn load_run_by_id(run_id: &str) -> Result<serde_json::Value> {
    let safe_run_id = run_id.trim();
    if safe_run_id.is_empty() {
        return Err(anyhow!("run_id_required"));
    }
    // Read from disk — the MCP server (separate process) writes recommendations
    // directly to the file. An in-memory cache would miss those writes and
    // its background flush would overwrite them with stale data.
    let path = resolve_runtime_state_dir().join(format!("{safe_run_id}.json"));
    if !path.exists() {
        return Err(anyhow!("run_not_found"));
    }
    read_json_file(&path)
}

/// The MCP results sidecar of a run: recommendations and the synthesis
/// written by the MCP tools, merged into the run state after each batch.
pub fn mcp_results_path(runtime_dir: &std::path::Path, run_id: &str) -> std::path::PathBuf {
    runtime_dir.join(format!("{run_id}_mcp_results.jsonl"))
}

/// Insert or replace the recommendation of `line_id` in
/// `pending_recommandations` (one entry per line).
pub fn upsert_pending_recommendation(state: &mut serde_json::Value, line_id: &str, rec: serde_json::Value) {
    let Some(obj) = state.as_object_mut() else { return };
    let pending = obj.entry("pending_recommandations").or_insert_with(|| json!([]));
    if let Some(rows) = pending.as_array_mut() {
        rows.retain(|r| r.get("line_id").and_then(|v| v.as_str()).unwrap_or("") != line_id);
        rows.push(rec);
    }
}

/// Overlay the entries of an MCP results sidecar (`content`, JSONL) onto a
/// run state: `recommendation` entries upsert their line, a `synthesis` entry
/// sets the composed payload.
pub fn overlay_mcp_results(state: &mut serde_json::Value, content: &str) {
    for line in content.lines() {
        let Ok(entry) = serde_json::from_str::<serde_json::Value>(line) else { continue };
        match entry.get("type").and_then(|v| v.as_str()).unwrap_or("") {
            "recommendation" => {
                let line_id = entry.get("line_id").and_then(|v| v.as_str()).unwrap_or("");
                if !line_id.is_empty() {
                    let rec = entry.get("recommendation").cloned().unwrap_or(json!({}));
                    upsert_pending_recommendation(state, line_id, rec);
                }
            }
            "synthesis" => {
                if let (Some(obj), Some(cp)) = (state.as_object_mut(), entry.get("composed_payload")) {
                    obj.insert("composed_payload".to_string(), cp.clone());
                }
            }
            crate::mcp_server::SECTOR_RESULT_TYPE => apply_sector_result(state, &entry),
            _ => {}
        }
    }
}

/// Apply a `sector` sidecar entry (P1-57) to `market[ticker].sector`.
pub(crate) fn apply_sector_result(state: &mut serde_json::Value, entry: &serde_json::Value) {
    let ticker = entry.get("ticker").and_then(|v| v.as_str()).unwrap_or("");
    let sector = entry.get("sector").and_then(|v| v.as_str()).unwrap_or("");
    crate::mcp_server::apply_sector_to_market(state, ticker, sector);
}

/// While a run is going, a line announced done (`alfred://line-done`) is not
/// in the run file yet: its recommendation sits in the MCP results sidecar
/// until the batch merge (`.jsonl`, then `.merging` during the merge), then
/// in the in-memory run cache until the next 2 s flush. Overlay both so the
/// line detail opens as soon as the line is done. No-op for a finished run
/// (no sidecar, not cached).
fn overlay_live_results(run: &mut serde_json::Value, run_id: &str) {
    if let Some(cached) = crate::run_state_cache::read(run_id) {
        let rows = cached.get("pending_recommandations").and_then(|v| v.as_array()).cloned().unwrap_or_default();
        for rec in rows {
            if let Some(line_id) = rec.get("line_id").and_then(|v| v.as_str()).map(str::to_string) {
                upsert_pending_recommendation(run, &line_id, rec);
            }
        }
    }
    let sidecar = mcp_results_path(&resolve_runtime_state_dir(), run_id);
    for path in [sidecar.with_extension("merging"), sidecar] {
        if let Ok(content) = fs::read_to_string(&path) {
            overlay_mcp_results(run, &content);
        }
    }
}

/// The orders of a saved report under today's rules: the idempotent
/// `actions_immediates` backfill (limit price, order type, quantity, amount from
/// the rationale), so a report persisted before a rule existed renders — and
/// exports — the same order fields as a new one.
fn orders_for_view(payload: Option<&mut serde_json::Value>, run: &serde_json::Value) {
    if let Some(actions) = payload.and_then(|p| p.get_mut("actions_immediates")) {
        crate::llm_post_processing::backfill_actions_immediates(actions, run);
    }
}

/// A run as shown to the user, its orders under today's rules
/// ([`orders_for_view`]). Never written back to disk.
pub fn load_run_for_view(run_id: &str) -> Result<serde_json::Value> {
    let mut run = load_run_by_id(run_id)?;
    overlay_live_results(&mut run, run_id);
    if let Some(mut payload) = run.get_mut("composed_payload").map(serde_json::Value::take) {
        orders_for_view(Some(&mut payload), &run);
        run["composed_payload"] = payload;
    }
    Ok(run)
}

/// Mark any orphaned "running" runs as "aborted". Called once at app startup.
///
/// Uses the in-memory run index to identify orphans (instant), then only reads
/// the specific run files that need patching — avoids scanning 200+ large JSON files.
pub fn cleanup_orphaned_runs() {
    let state_dir = resolve_runtime_state_dir();
    if !state_dir.exists() || !state_dir.is_dir() {
        return;
    }

    // Use the run index to find which runs are still marked "running".
    let index = crate::run_index::load_index();
    let orphan_ids: Vec<String> = index
        .iter()
        .filter(|entry| {
            let status = entry.get("status").and_then(|v| v.as_str()).unwrap_or("");
            // Catch explicitly "running" AND missing/empty status (never set)
            status == "running" || status.is_empty()
        })
        .filter_map(|entry| entry.get("run_id").and_then(|v| v.as_str()).map(String::from))
        .collect();

    if orphan_ids.is_empty() {
        return;
    }

    crate::debug_log(&format!(
        "[cleanup] patching {} orphaned running runs",
        orphan_ids.len()
    ));

    for run_id in &orphan_ids {
        let path = state_dir.join(format!("{run_id}.json"));
        let mut payload = match read_json_file(&path) {
            Ok(v) => v,
            Err(_) => continue,
        };
        if let Some(object) = payload.as_object_mut() {
            let orch = object.entry("orchestration").or_insert_with(|| json!({}));
            if let Some(orch_obj) = orch.as_object_mut() {
                // Only patch if not already completed
                let current = orch_obj.get("status").and_then(|v| v.as_str()).unwrap_or("");
                if current != "completed" && current != "completed_degraded" {
                    orch_obj.insert("status".to_string(), json!("aborted"));
                    orch_obj.insert("error_code".to_string(), json!("run_aborted"));
                    orch_obj.insert("error_message".to_string(), json!("Run was interrupted and did not complete."));
                }
            }
            if let Some(ls) = object.get_mut("line_status").and_then(|v| v.as_object_mut()) {
                let active_statuses = ["collecting", "analyzing", "repairing", "waiting"];
                for (_ticker, val) in ls.iter_mut() {
                    let s = val.as_str()
                        .or_else(|| val.get("status").and_then(|v| v.as_str()))
                        .unwrap_or_default();
                    if active_statuses.contains(&s) {
                        *val = json!("aborted");
                    }
                }
            }
            let _ = write_json_file(&path, &serde_json::Value::Object(object.clone()));
        }
        // Update the index entry too
        crate::run_index::upsert(run_id, &crate::run_index::summary_from_run_state(&payload));
    }
}

/// The account's most recent run accepted by `wanted`, `current_run_id`
/// excepted.
fn latest_run_where(current_run_id: &str, account: &str, wanted: impl Fn(&serde_json::Value) -> bool) -> Option<serde_json::Value> {
    load_run_history(20)
        .unwrap_or_default()
        .iter()
        .filter(|summary| account.is_empty() || summary.get("account").and_then(|v| v.as_str()).unwrap_or("") == account)
        .filter_map(|summary| summary.get("run_id").and_then(|v| v.as_str()))
        .filter(|run_id| !run_id.is_empty() && *run_id != current_run_id)
        .filter_map(|run_id| load_run_by_id(run_id).ok())
        .find(|run| wanted(run))
}

/// The account's most recent run that has recommendations: the cards a run may
/// keep, and the run `retry_failed` completes.
pub fn load_previous_run(current_run_id: &str, account: &str) -> Option<serde_json::Value> {
    let found = latest_run_where(current_run_id, account, |run| {
        run.get("pending_recommandations").and_then(|v| v.as_array()).is_some_and(|recs| !recs.is_empty())
    });
    let source = found.as_ref().and_then(|run| run.get("run_id")).and_then(|v| v.as_str()).unwrap_or("none");
    crate::debug_log(&format!("[load_previous] {current_run_id}: cards of run {source}"));
    found
}

/// The watchlist of the account's most recent run that settled one. A run
/// stopped before that step says nothing about the watchlist, whatever cards
/// it has.
pub(crate) fn latest_watchlist(current_run_id: &str, account: &str) -> Vec<serde_json::Value> {
    let items = |run: &serde_json::Value| run.pointer("/watchlist/items").and_then(|v| v.as_array()).cloned();
    latest_run_where(current_run_id, account, |run| items(run).is_some()).as_ref().and_then(items).unwrap_or_default()
}

pub fn load_run_history(limit: usize) -> Result<Vec<serde_json::Value>> {
    // In production: use the lightweight in-memory run index.
    // In tests: skip index (tests use temp dirs, static index doesn't track them).
    #[cfg(not(test))]
    {
        let index = crate::run_index::load_index();
        if !index.is_empty() {
            return Ok(index.into_iter().take(limit).collect());
        }
        crate::debug_log("[run-history] index empty, rebuilding from disk...");
        let _ = crate::run_index::rebuild_from_disk();
        let index = crate::run_index::load_index();
        if !index.is_empty() {
            return Ok(index.into_iter().take(limit).collect());
        }
    }

    // Fallback / test path: scan files directly
    let state_dir = resolve_runtime_state_dir();
    if !state_dir.exists() || !state_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut candidates: Vec<(std::time::SystemTime, std::path::PathBuf)> = Vec::new();
    for entry in fs::read_dir(&state_dir)? {
        let entry = match entry {
            Ok(value) => value,
            Err(_) => continue,
        };
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
        if stem.contains("memory") || stem.contains("settings") || stem.contains("index")
            || stem.contains("cache") || stem.contains("preferences")
        {
            continue;
        }
        let modified = entry.metadata().ok().and_then(|m| m.modified().ok()).unwrap_or(std::time::UNIX_EPOCH);
        candidates.push((modified, path));
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0));
    let mut runs = Vec::new();
    for (_, path) in candidates.into_iter().take(limit) {
        let payload = match read_json_file(&path) {
            Ok(value) => value,
            Err(_) => continue,
        };
        let Some(run_id) = payload.get("run_id").and_then(|v| v.as_str()) else {
            continue;
        };
        let metadata = fs::metadata(&path).ok();
        let updated_at = metadata.as_ref().map(|m| resolve_run_updated_at(&payload, m))
            .or_else(|| payload.get("updated_at").and_then(|v| v.as_str()).map(|v| v.to_string()))
            .unwrap_or_default();
        runs.push(json!({
            "run_id": run_id,
            "account": payload.get("account").cloned().unwrap_or(serde_json::Value::Null),
            "status": payload.get("orchestration").and_then(|v| v.get("status")).and_then(|v| v.as_str())
                .or_else(|| payload.get("status").and_then(|v| v.as_str()))
                .unwrap_or("unknown"),
            "stage": payload.get("orchestration").and_then(|v| v.get("stage")).and_then(|v| v.as_str()),
            "portfolio_source": payload.get("portfolio_source").and_then(|v| v.as_str()),
            "updated_at": updated_at
        }));
        if runs.len() >= limit {
            break;
        }
    }
    Ok(runs)
}

pub fn load_latest_report() -> Result<serde_json::Value> {
    let path = resolve_latest_report_path();
    if !path.exists() {
        return Err(anyhow!("latest_report_missing"));
    }
    read_json_file(&path)
}

fn compact_historical_run(report: &serde_json::Value) -> Option<serde_json::Value> {
    let run_id = report.get("run_id").and_then(|v| v.as_str())?;
    Some(json!({
        "run_id": run_id,
        "status": "completed",
        "stage": null,
        "portfolio_source": "report_history",
        "updated_at": report.get("saved_at").and_then(|v| v.as_str())
    }))
}

pub fn load_report_history(limit: usize) -> Result<Vec<serde_json::Value>> {
    let history_dir = resolve_report_history_dir();
    if !history_dir.exists() || !history_dir.is_dir() {
        return Err(anyhow!("latest_report_missing"));
    }
    let mut reports: Vec<(i64, String, serde_json::Value)> = Vec::new();
    for entry in fs::read_dir(history_dir)? {
        let entry = match entry {
            Ok(value) => value,
            Err(_) => continue,
        };
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let artifact = match read_json_file(&path) {
            Ok(value) => value,
            Err(_) => continue,
        };
        let filename = entry.file_name().to_string_lossy().to_string();
        let saved_at = artifact.get("saved_at").and_then(|v| v.as_str()).unwrap_or_default();
        reports.push((
            parse_timestamp_millis(Some(saved_at)),
            artifact
                .get("run_id")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
            json!({
                "run_id": artifact.get("run_id").and_then(|v| v.as_str()),
                "saved_at": artifact.get("saved_at").and_then(|v| v.as_str()),
                "history_filename": filename,
                "payload": artifact.get("payload").cloned().unwrap_or(serde_json::Value::Null)
            }),
        ));
    }
    reports.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| right.1.cmp(&left.1)));
    Ok(reports.into_iter().take(limit).map(|(_, _, value)| value).collect())
}

fn summarize_latest_report(report: &serde_json::Value) -> serde_json::Value {
    let payload = report
        .get("payload")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let repartition = payload
        .get("repartition")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let recommandations_count = payload
        .get("recommandations")
        .and_then(|v| v.as_array())
        .map(|rows| rows.len())
        .unwrap_or(0);
    json!({
        "valeur_portefeuille": payload.get("valeur_portefeuille").cloned().unwrap_or(serde_json::Value::Null),
        "plus_value_totale": payload.get("plus_value_totale").cloned().unwrap_or(serde_json::Value::Null),
        "liquidites": payload.get("liquidites").cloned().unwrap_or(serde_json::Value::Null),
        "recommandations_count": recommandations_count,
        "allocation_classes": repartition.into_iter().map(|entry| json!({
            "classe": entry.get("classe").cloned().unwrap_or(serde_json::Value::Null),
            "pourcentage": entry.get("pourcentage").cloned().unwrap_or(serde_json::Value::Null)
        })).collect::<Vec<_>>()
    })
}

pub(crate) fn load_latest_finary_snapshot_meta() -> serde_json::Value {
    let unavailable = || json!({
        "available": false,
        "saved_at": serde_json::Value::Null,
        "positions_count": 0
    });
    if !resolve_source_snapshot_store_path().exists() {
        return unavailable();
    }
    let latest = match crate::native_collection::latest_finary_snapshot_entry() {
        Ok(entry) => entry,
        Err(_) => return unavailable(),
    };
    let entry = latest.as_ref();
    let positions_count = entry
        .and_then(|v| v.get("snapshot"))
        .and_then(|v| v.get("positions"))
        .and_then(|v| v.as_array())
        .map(|rows| rows.len())
        .unwrap_or(0);
    // Strip accounts to just name/cash/totals — don't send full position arrays
    let accounts = entry
        .and_then(|v| v.get("snapshot"))
        .and_then(|v| v.get("accounts"))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|acct| {
                    let name = acct.get("name").and_then(|v| v.as_str()).unwrap_or_default();
                    if name.is_empty() { return None; }
                    let positions_count = acct.get("positions").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0);
                    Some(json!({
                        "name": name,
                        "cash": acct.get("cash").and_then(|v| v.as_f64()).unwrap_or(0.0),
                        "total_value": acct.get("total_value").and_then(|v| v.as_f64()).unwrap_or(0.0),
                        "total_gain": acct.get("total_gain").and_then(|v| v.as_f64()).unwrap_or(0.0),
                        "positions_count": positions_count
                    }))
                })
                .collect::<Vec<_>>()
        })
        .map(serde_json::Value::Array)
        .unwrap_or_else(|| json!([]));
    // Forward ambiguous_cash_groups so the dashboard can trigger the cash matching wizard
    let ambiguous_cash_groups = entry
        .and_then(|v| v.get("snapshot"))
        .and_then(|v| v.get("ambiguous_cash_groups"))
        .cloned()
        .unwrap_or_else(|| json!([]));
    let mut meta = json!({
        "available": entry.is_some(),
        "saved_at": entry.and_then(|v| v.get("saved_at")).cloned().unwrap_or(serde_json::Value::Null),
        "positions_count": positions_count,
        "accounts": accounts
    });
    if let Some(arr) = ambiguous_cash_groups.as_array() {
        if !arr.is_empty() {
            if let Some(obj) = meta.as_object_mut() {
                obj.insert(
                    "ambiguous_cash_groups".to_string(),
                    ambiguous_cash_groups,
                );
            }
        }
    }
    forward_account_visibility_meta(entry.and_then(|v| v.get("snapshot")), &mut meta);
    meta
}

/// Accounts the user hides, by name (empty without a Finary snapshot).
pub(crate) fn hidden_account_names() -> std::collections::HashSet<String> {
    crate::finary_account_visibility::hidden_account_names(&load_latest_finary_snapshot_meta())
}

/// Snapshot fields the account list needs to hide / restore Finary accounts.
/// Whitelist — pinned by `finary_meta_forwards_account_visibility_fields`.
const FINARY_META_ACCOUNT_VISIBILITY_FIELDS: [&str; 2] = ["hidden_accounts", "account_keys"];

fn forward_account_visibility_meta(snapshot: Option<&serde_json::Value>, meta: &mut serde_json::Value) {
    let (Some(snapshot), Some(obj)) = (snapshot, meta.as_object_mut()) else { return };
    for key in FINARY_META_ACCOUNT_VISIBILITY_FIELDS {
        if let Some(value) = snapshot.get(key) {
            obj.insert(key.to_string(), value.clone());
        }
    }
}

#[cfg(test)]
mod finary_meta_tests {
    use super::*;

    #[test]
    fn finary_meta_forwards_account_visibility_fields() {
        // Contract: every visibility field normalize_finary_snapshot keeps for
        // the account list reaches the dashboard meta.
        let snapshot = json!({
            "hidden_accounts": [{ "key": "compte-historique-archive-x", "name": "Compte historique archivé 07.01.2026", "reason": "archived_history" }],
            "account_keys": { "PEA": ["pea-1"] }
        });
        let mut meta = json!({ "available": true });
        forward_account_visibility_meta(Some(&snapshot), &mut meta);
        for key in FINARY_META_ACCOUNT_VISIBILITY_FIELDS {
            assert_eq!(meta[key], snapshot[key], "{key} must be forwarded");
        }
        let ui_fields: Vec<&str> = crate::native_collection_helpers::FINARY_SNAPSHOT_PARALLEL_FIELDS
            .iter()
            .copied()
            .filter(|k| *k == "hidden_accounts" || *k == "account_keys")
            .collect();
        assert_eq!(ui_fields, FINARY_META_ACCOUNT_VISIBILITY_FIELDS.to_vec(),
            "normalize whitelist and dashboard meta whitelist must agree");
    }

    #[test]
    fn finary_meta_without_visibility_fields_is_unchanged() {
        let mut meta = json!({ "available": true });
        forward_account_visibility_meta(Some(&json!({ "positions": [] })), &mut meta);
        assert_eq!(meta, json!({ "available": true }));
    }
}

fn compact_audit_event(event: &serde_json::Value) -> serde_json::Value {
    let category = event.get("category").and_then(|v| v.as_str()).unwrap_or_default();
    let action = event.get("action").and_then(|v| v.as_str()).unwrap_or_default();
    let fallback_type = if !category.is_empty() && !action.is_empty() {
        Some(format!("{category}.{action}"))
    } else {
        None
    };
    json!({
        "ts": event.get("ts").or_else(|| event.get("timestamp")).or_else(|| event.get("at")).cloned().unwrap_or(serde_json::Value::Null),
        "type": event.get("type").cloned().unwrap_or_else(|| fallback_type.map(serde_json::Value::String).unwrap_or(serde_json::Value::Null)),
        "run_id": event.get("run_id").or_else(|| event.get("runId")).cloned().unwrap_or(serde_json::Value::Null),
        "status": event.get("status").cloned().unwrap_or(serde_json::Value::Null)
    })
}

fn load_recent_audit_events(limit: usize) -> Vec<serde_json::Value> {
    let path = resolve_audit_log_path();
    if !path.exists() {
        return Vec::new();
    }
    let raw = match fs::read_to_string(path) {
        Ok(value) => value,
        Err(_) => return Vec::new(),
    };
    let mut events = raw
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line.trim()).ok())
        .collect::<Vec<_>>();
    if events.len() > limit {
        let keep_from = events.len().saturating_sub(limit);
        events = events.split_off(keep_from);
    }
    events.into_iter().rev().map(|event| compact_audit_event(&event)).collect()
}

pub fn append_audit_event(event: &serde_json::Value) -> Result<()> {
    let path = resolve_audit_log_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = fs::OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(file, "{}", serde_json::to_string(event)?)?;
    Ok(())
}

pub fn load_dashboard_details(runs_limit: usize) -> Result<serde_json::Value> {
    let runs = load_run_history(runs_limit).unwrap_or_default();
    let report_history = match load_report_history(20) {
        Ok(value) => value,
        Err(error) if error.to_string().contains("latest_report_missing") => Vec::new(),
        Err(error) => return Err(error),
    };
    let latest_run = if let Some(run) = runs.first() {
        let run_id = run
            .get("run_id")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        if run_id.is_empty() {
            None
        } else {
            load_run_for_view(&run_id).ok()
        }
    } else {
        None
    };
    let effective_runs = if !runs.is_empty() {
        runs
    } else {
        report_history
            .iter()
            .filter_map(compact_historical_run)
            .take(runs_limit)
            .collect()
    };
    let latest_report = match load_latest_report() {
        Ok(mut report) => {
            // Shown as such when its run is gone: then no price can be checked.
            let run = load_run_by_id(report.get("run_id").and_then(|v| v.as_str()).unwrap_or_default()).unwrap_or(serde_json::Value::Null);
            orders_for_view(report.get_mut("payload"), &run);
            Some(report)
        }
        Err(error) if error.to_string().contains("latest_report_missing") => None,
        Err(error) => return Err(error),
    };
    let latest_run_summary = latest_run
        .as_ref()
        .and_then(|run| {
            let path = resolve_runtime_state_dir().join(format!(
                "{}.json",
                run.get("run_id").and_then(|v| v.as_str()).unwrap_or_default()
            ));
            fs::metadata(path)
                .ok()
                .and_then(|meta| build_run_summary(run, Some(&meta)))
                .or_else(|| build_run_summary(run, None))
        });
    Ok(json!({
        "ok": true,
        "snapshot": {
            "runs": effective_runs,
            "latest_run_summary": latest_run_summary,
            "latest_run": latest_run,
            "latest_report": latest_report,
            "report_history": report_history
        }
    }))
}

pub fn load_dashboard_overview(runs_limit: usize, audit_limit: usize) -> Result<serde_json::Value> {
    let runs = load_run_history(runs_limit).unwrap_or_default();
    let latest_run = match runs.first() {
        Some(run) => run
            .get("run_id")
            .and_then(|v| v.as_str())
            .and_then(|run_id| load_run_by_id(run_id).ok()),
        None => None,
    };
    let report_history = match load_report_history(20) {
        Ok(value) => value,
        Err(error) if error.to_string().contains("latest_report_missing") => Vec::new(),
        Err(error) => return Err(error),
    };
    let effective_runs = if !runs.is_empty() {
        runs
    } else {
        report_history
            .iter()
            .filter_map(compact_historical_run)
            .take(runs_limit)
            .collect()
    };
    let latest_report_summary = match load_latest_report() {
        Ok(value) => Some(summarize_latest_report(&value)),
        Err(error) if error.to_string().contains("latest_report_missing") => None,
        Err(error) => return Err(error),
    };
    Ok(json!({
        "ok": true,
        "snapshot": {
            "runs": effective_runs,
            "latest_run_summary": latest_run.as_ref().and_then(|run| {
                let path = resolve_runtime_state_dir().join(format!("{}.json", run.get("run_id").and_then(|v| v.as_str()).unwrap_or_default()));
                fs::metadata(path).ok().and_then(|meta| build_run_summary(run, Some(&meta))).or_else(|| build_run_summary(run, None))
            }),
            "latest_report_summary": latest_report_summary,
            "latest_finary_snapshot": load_latest_finary_snapshot_meta(),
            "stack_health": crate::health::collect_stack_health(),
            "audit_events": load_recent_audit_events(audit_limit)
        }
    }))
}

pub fn load_dashboard_snapshot(runs_limit: usize, audit_limit: usize) -> Result<serde_json::Value> {
    // Single-pass: load runs from index, then load only the latest run's full state
    let runs = load_run_history(runs_limit).unwrap_or_default();

    let latest_run = runs.first()
        .and_then(|r| r.get("run_id"))
        .and_then(|v| v.as_str())
        .and_then(|rid| load_run_for_view(rid).ok());

    let latest_run_summary = latest_run.as_ref()
        .and_then(|r| build_run_summary(r, None))
        .or_else(|| runs.first().and_then(|r| build_run_summary(r, None)));

    let latest_report = load_latest_report().ok();
    let report_history = load_report_history(20).unwrap_or_default();
    let finary_snapshot = load_latest_finary_snapshot_meta();
    let audit_events = load_recent_audit_events(audit_limit);

    let effective_runs = if !runs.is_empty() {
        runs
    } else {
        report_history.iter()
            .filter_map(compact_historical_run)
            .collect()
    };

    Ok(json!({
        "ok": true,
        "snapshot": {
            "runs": effective_runs,
            "latest_run_summary": latest_run_summary,
            "latest_report_summary": latest_report.as_ref().and_then(|r| {
                Some(json!({
                    "run_id": r.get("run_id"),
                    "saved_at": r.get("saved_at"),
                }))
            }),
            "latest_finary_snapshot": finary_snapshot,
            "stack_health": serde_json::Value::Null,
            "audit_events": audit_events,
            "latest_run": latest_run,
            "latest_report": latest_report,
            "report_history": report_history
        }
    }))
}

pub fn patch_run_state_with<F>(run_id: &str, mutator: F) -> Result<serde_json::Value>
where
    F: FnOnce(&mut serde_json::Value),
{
    // Patch through the in-memory cache so background flush doesn't clobber.
    let data_dir = resolve_runtime_state_dir()
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| resolve_runtime_state_dir());
    let run_state = crate::run_state_cache::patch(&data_dir, run_id, mutator)?;
    // Update lightweight run index (non-blocking, best-effort)
    crate::run_index::upsert(run_id, &crate::run_index::summary_from_run_state(&run_state));
    Ok(run_state)
}

/// Orchestrator stage of a run: persisted in `orchestration`, pushed as
/// `alfred://run-stage` (early-run popups) and fed to the run progress model,
/// which owns the stage and the counts every indicator shows.
pub fn set_native_run_stage(run_id: &str, stage: &str) -> Result<()> {
    emit_run_stage(run_id, stage);
    patch_run_state_with(run_id, |run_state| {
        let mut orch = crate::models::RunOrchestration::from_run_state(run_state);
        match stage {
            "completed" => orch.set_completed(),
            "completed_degraded" => {
                orch.set_completed();
                orch.status = "completed_degraded".to_string();
                orch.stage = "completed_degraded".to_string();
                orch.degraded = true;
            }
            "failed" => { orch.status = "failed".to_string(); orch.stage = "failed".to_string(); }
            _ => orch.set_running(stage),
        }
        orch.apply_to(run_state);
    })?;
    Ok(())
}

/// Push an orchestrator stage (also the MCP server's `stage` event, relayed).
pub fn emit_run_stage(run_id: &str, stage: &str) {
    crate::emit_event("alfred://run-stage", json!({ "run_id": run_id, "stage": stage }));
    crate::run_progress::note_stage(run_id, stage);
}

/// Coverage reprise: re-dispatch the lines the first pass left uncovered,
/// before the synthesis. A sub-state of the line stage (never a stage flip):
/// persisted as the `coverage_reprise` orchestrator stage, the lines reopened
/// to `analyzing` and their count carried by the progress model.
pub fn begin_coverage_reprise(run_id: &str, tickers: &[String]) -> Result<()> {
    set_native_run_stage(run_id, crate::run_progress::COVERAGE_REPRISE_STAGE)?;
    for ticker in tickers {
        reopen_line_for_reanalysis(run_id, ticker, "re-analyse couverture\u{2026}");
    }
    crate::run_progress::note_reprise(run_id, tickers.len());
    Ok(())
}

pub fn update_line_status(run_id: &str, ticker: &str, status: &str) -> Result<()> {
    update_line_status_with_error(run_id, ticker, status, None)
}

/// The single entry point for a line's live progress label — used by the
/// in-process callbacks AND by the MCP progress relay (every `line_progress`
/// event of the `_mcp_progress.jsonl` sidecar). LLM telemetry labels
/// (`tokens:…`, `rate_limit:…`) are machine tokens routed to `token_usage` /
/// `rate_limit` events, never a line's progress text: dropped here.
/// The synthesis turn's labels (`__synthesis__`) are activity, not a line.
pub fn update_line_status_with_progress(run_id: &str, ticker: &str, status: &str, progress: &str) -> Result<()> {
    if crate::llm_backend::is_telemetry_label(progress) {
        return Ok(());
    }
    if ticker == crate::run_stats::SYNTHESIS_LINE {
        crate::run_progress::publish_synthesis_activity(run_id, progress);
        return Ok(());
    }
    // Real work, even when the monotonic cache keeps a finished line done
    // (persist tools run after the line's submit).
    crate::run_activity::publish(run_id, ticker, progress);
    publish_line_status(run_id, ticker, json!({ "status": status, "progress": progress }));
    Ok(())
}

pub fn update_line_status_with_error(run_id: &str, ticker: &str, status: &str, error: Option<&str>) -> Result<()> {
    let value = if let Some(err_msg) = error {
        json!({ "status": status, "error": err_msg })
    } else {
        json!(status)
    };
    publish_line_status(run_id, ticker, value);
    Ok(())
}

/// Explicit re-dispatch of a line already closed in this run (coverage
/// reprise, refresh-mode re-analysis): the only path allowed to move a
/// done/failed line back to `analyzing`.
pub fn reopen_line_for_reanalysis(run_id: &str, ticker: &str, progress: &str) {
    let value = json!({ "status": "analyzing", "progress": progress });
    crate::run_state_cache::reopen_line_status(run_id, ticker, value.clone());
    emit_line_status(run_id, ticker, &value);
    crate::run_progress::note_lines(run_id);
}

/// A line whose card was kept after a light check: done (coverage, resume,
/// counters), and `checked` so it is never counted as analysed in this run.
pub fn mark_line_checked(run_id: &str, ticker: &str, recommendation: &serde_json::Value) {
    publish_line_status(run_id, ticker, json!({ "status": "done", "checked": true, "recommendation": recommendation }));
}

/// Cache + push a line status. The cache enforces monotonicity (a done line
/// is never downgraded); a rejected write is not pushed to the UI either.
fn publish_line_status(run_id: &str, ticker: &str, value: serde_json::Value) {
    if crate::run_state_cache::cache_line_status(run_id, ticker, value.clone()) {
        emit_line_status(run_id, ticker, &value);
        crate::run_progress::note_lines(run_id);
    }
}

fn emit_line_status(run_id: &str, ticker: &str, value: &serde_json::Value) {
    crate::emit_event("alfred://line-progress", json!({
        "run_id": run_id,
        "ticker": ticker,
        "line_status": value,
    }));
}

pub fn initialize_with_control_plane_with<F>(
    options: Option<&serde_json::Value>,
    request_fn: F,
) -> Result<serde_json::Value>
where
    F: Fn(&str, &str, u16, &str, Option<&str>, Option<u64>) -> Result<serde_json::Value>,
{
    let safe_options = options.cloned().unwrap_or_else(|| json!({}));
    let portfolio_source = safe_portfolio_source(safe_options.get("portfolio_source"))?;
    let latest_export = safe_trimmed_option(safe_options.get("latest_export"));
    let agent_guidelines = safe_trimmed_option(safe_options.get("agent_guidelines"));
    let account = safe_trimmed_option(safe_options.get("account"));
    let run_mode = safe_options.get("run_mode")
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("full_run");
    let bootstrap = if let Some(payload) = read_json_env_override("ALFRED_CONTROL_PLANE_BOOTSTRAP_JSON")? {
        payload
    } else {
        let base_url = resolve_control_plane_base_url();
        let (host, port, base_path) = parse_http_url(&base_url)?;
        let bootstrap_path = if base_path == "/" {
            "/bootstrap".to_string()
        } else {
            format!("{}{}", base_path.trim_end_matches('/'), "/bootstrap")
        };
        request_fn("GET", &host, port, &bootstrap_path, None, None)
            .map_err(|error| anyhow!("control_plane_bootstrap_failed:{error}"))?
    };
    let llm = if let Some(payload) = read_json_env_override("ALFRED_CONTROL_PLANE_LLM_SESSION_JSON")? {
        payload
    } else {
        let base_url = resolve_control_plane_base_url();
        let (host, port, base_path) = parse_http_url(&base_url)?;
        let llm_session_path = if base_path == "/" {
            "/llm/session".to_string()
        } else {
            format!("{}{}", base_path.trim_end_matches('/'), "/llm/session")
        };
        request_fn("POST", &host, port, &llm_session_path, Some("{}"), None)
            .map_err(|error| anyhow!("control_plane_llm_session_failed:{error}"))?
    };
    let run_id = new_run_id();
    let created_at = now_iso_string();
    let run_state = json!({
        "run_id": run_id,
        "created_at": created_at,
        "updated_at": created_at,
        "portfolio_source": portfolio_source,
        "account": account,
        "latest_export": latest_export,
        "agent_guidelines": agent_guidelines,
        "run_mode": run_mode,
        // The user asked for every line to be analysed in full.
        "force_full_analysis": safe_options.get("force_full_analysis").and_then(|v| v.as_bool()).unwrap_or(false),
        "market": {},
        "news": {},
        "codex_enrichments": {},
        "pending_recommandations": [],
        "validation_corrections": serde_json::Value::Null,
        "composed_payload": serde_json::Value::Null,
        "composed_payload_updated_at": serde_json::Value::Null,
        "report_artifacts": serde_json::Value::Null,
        "control_plane": {
            "user_id": bootstrap.get("user").and_then(|v| v.get("id")).cloned().unwrap_or(serde_json::Value::Null),
            "device_id": bootstrap.get("device").and_then(|v| v.get("id")).cloned().unwrap_or(serde_json::Value::Null),
            "entitlements": bootstrap.get("entitlements").cloned().unwrap_or_else(|| json!({}))
        },
        "runtime_llm": {
            "provider_base_url": llm.get("provider_base_url").cloned().unwrap_or(serde_json::Value::Null),
            "allowed_models": llm.get("allowed_models").cloned().unwrap_or_else(|| json!([])),
            "expires_at": llm.get("expires_at").cloned().unwrap_or(serde_json::Value::Null)
        }
    });
    let run_path = resolve_runtime_state_dir().join(format!("{run_id}.json"));
    write_json_file(&run_path, &run_state)?;
    let user_id = bootstrap.get("user").and_then(|v| v.get("id")).cloned().unwrap_or(serde_json::Value::Null);
    let device_id = bootstrap.get("device").and_then(|v| v.get("id")).cloned().unwrap_or(serde_json::Value::Null);
    let platform = bootstrap.get("device").and_then(|v| v.get("platform")).cloned().unwrap_or(serde_json::Value::Null);
    let audit_events = [
        json!({
            "ts": created_at,
            "category": "auth",
            "action": "bootstrap_loaded",
            "user_id": user_id,
            "status": "ok",
            "data": { "device_id": device_id }
        }),
        json!({
            "ts": created_at,
            "category": "device",
            "action": "session_initialized",
            "user_id": user_id,
            "status": "ok",
            "data": { "device_id": device_id, "platform": platform }
        }),
        json!({
            "ts": created_at,
            "category": "run",
            "action": "created",
            "user_id": user_id,
            "run_id": run_id,
            "status": "ok",
            "data": { "portfolio_source": portfolio_source }
        }),
    ];
    for event in audit_events {
        let _ = append_audit_event(&event);
    }
    Ok(json!({
        "ok": true,
        "run_id": run_id,
        "bootstrap": bootstrap,
        "llm": llm
    }))
}

fn local_bootstrap_payload() -> serde_json::Value {
    json!({
        "user": { "id": "usr_local_001", "email": "local@example.com", "display_name": "Local User" },
        "device": { "id": "dev_local_001", "platform": std::env::consts::OS },
        "entitlements": { "plan": "dev", "features": ["analysis", "reports", "sources"] }
    })
}

fn local_llm_session_payload() -> serde_json::Value {
    json!({
        "provider_base_url": std::env::var("ALFRED_LITELLM_BASE_URL")
            .unwrap_or_else(|_| "http://127.0.0.1:4401".to_string()),
        "allowed_models": ["gpt-5-mini"],
        "expires_at": now_iso_string()
    })
}

pub fn initialize_with_control_plane(
    options: Option<&serde_json::Value>,
) -> Result<serde_json::Value> {
    initialize_with_control_plane_with(options, |method, host, port, path, body, timeout| {
        // Try HTTP first (if control-plane-api sidecar is running), fall back to local payloads
        match request_http_json(method, host, port, path, body, timeout) {
            Ok(response) => Ok(response),
            Err(_) => {
                if method == "GET" && path.ends_with("/bootstrap") {
                    Ok(local_bootstrap_payload())
                } else if method == "POST" && path.ends_with("/llm/session") {
                    Ok(local_llm_session_payload())
                } else {
                    Ok(json!({}))
                }
            }
        }
    })
}

/// Orchestration state of the running analysis, for the status poll. The
/// progress (stage, counts) the UI shows is `run_progress`, not this.
pub struct RunningStage {
    pub run_id: String,
    pub status: String,
    pub stage: String,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    /// Disk `line_status` overlaid with the in-memory cache (fresher).
    pub line_status: serde_json::Value,
}

/// The run `run_id` (or, before the worker reported it, the most recently
/// written running/completed/failed run).
pub fn discover_running_stage(run_id: Option<&String>) -> Option<RunningStage> {
    let state_dir = resolve_runtime_state_dir();
    if !state_dir.is_dir() {
        return None;
    }
    let paths: Vec<std::path::PathBuf> = match run_id {
        Some(id) => vec![state_dir.join(format!("{id}.json"))],
        None => fs::read_dir(&state_dir)
            .ok()?
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"))
            .collect(),
    };
    let mut candidates: Vec<(std::time::SystemTime, RunningStage)> = Vec::new();
    for path in paths {
        let Ok(raw) = fs::read_to_string(&path) else { continue };
        let Ok(payload) = serde_json::from_str::<serde_json::Value>(&raw) else { continue };
        let Some(payload_run_id) = payload.get("run_id").and_then(|v| v.as_str()).map(str::to_string) else { continue };
        let orchestration = payload.get("orchestration").and_then(|v| v.as_object());
        let text = |key: &str| orchestration.and_then(|obj| obj.get(key)).and_then(|v| v.as_str()).map(str::to_string);
        let status = text("status").unwrap_or_else(|| "unknown".to_string());
        if status != "running" && status != "completed" && status != "failed" {
            continue;
        }
        let mut line_status = payload.get("line_status").cloned().unwrap_or_else(|| json!({}));
        if let Some(cached_ls) = crate::run_state_cache::read_cached_line_status(&payload_run_id) {
            if let (Some(disk_map), Some(cache_map)) = (line_status.as_object_mut(), cached_ls.as_object()) {
                for (ticker, value) in cache_map {
                    disk_map.insert(ticker.clone(), value.clone());
                }
            }
        }
        let modified = fs::metadata(&path).and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH);
        candidates.push((
            modified,
            RunningStage {
                run_id: payload_run_id,
                stage: text("stage").unwrap_or_else(|| status.clone()),
                status,
                error_code: text("error_code"),
                error_message: text("error_message"),
                line_status,
            },
        ));
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0));
    candidates.into_iter().next().map(|(_, running)| running)
}

#[cfg(test)]
mod summary_tests {
    use super::*;
    use serde_json::json;

    fn flag(payload: &serde_json::Value) -> bool {
        build_run_summary(payload, None)
            .and_then(|s| s.get("partial_artifacts_available").and_then(|v| v.as_bool()))
            .unwrap_or(false)
    }

    #[test]
    fn completed_run_with_synthesis_is_not_partial() {
        // Bug repro: a successful run with 33 lines, synthesis present, must NOT
        // advertise partial artifacts. Was the symptom in 0.2.14.
        let payload = json!({
            "run_id": "r1",
            "orchestration": {"status": "completed", "stage": "completed"},
            "portfolio": {"positions": [{"ticker": "MC"}, {"ticker": "VZ"}]},
            "pending_recommandations": [{"ticker": "MC"}, {"ticker": "VZ"}],
            "synthese_marche": "Le portefeuille presente une exposition tech equilibree...",
        });
        assert!(!flag(&payload));
    }

    #[test]
    fn completed_degraded_run_with_synthesis_is_not_partial() {
        let payload = json!({
            "run_id": "r1",
            "orchestration": {"status": "completed_degraded", "stage": "completed_degraded"},
            "portfolio": {"positions": [{"ticker": "MC"}]},
            "pending_recommandations": [{"ticker": "MC"}],
            "synthese_marche": "Synthese disponible malgre quelques lignes manquantes.",
        });
        assert!(!flag(&payload));
    }

    #[test]
    fn completed_run_without_synthesis_is_partial() {
        // Edge case: status says completed but synthesis text never landed
        // (shouldn't happen, but we want to flag it loudly).
        let payload = json!({
            "run_id": "r1",
            "orchestration": {"status": "completed"},
            "pending_recommandations": [{"ticker": "MC"}],
        });
        assert!(flag(&payload));
    }

    #[test]
    fn running_run_with_collected_positions_is_partial() {
        let payload = json!({
            "run_id": "r1",
            "orchestration": {"status": "running", "stage": "collecting"},
            "portfolio": {"positions": [{"ticker": "MC"}]},
        });
        assert!(flag(&payload));
    }

    #[test]
    fn failed_run_with_recs_is_partial() {
        let payload = json!({
            "run_id": "r1",
            "orchestration": {"status": "failed"},
            "pending_recommandations": [{"ticker": "MC"}],
        });
        assert!(flag(&payload));
    }

    #[test]
    fn aborted_run_with_recs_is_partial() {
        let payload = json!({
            "run_id": "r1",
            "orchestration": {"status": "aborted"},
            "pending_recommandations": [{"ticker": "MC"}],
        });
        assert!(flag(&payload));
    }

    #[test]
    fn empty_run_is_not_partial() {
        // No artifacts at all → nothing partial to show.
        let payload = json!({
            "run_id": "r1",
            "orchestration": {"status": "running"},
        });
        assert!(!flag(&payload));
    }

    #[test]
    fn missing_status_with_artifacts_is_partial() {
        // Defensive: an orchestration without a status field but with
        // partial data must still be flagged as partial.
        let payload = json!({
            "run_id": "r1",
            "pending_recommandations": [{"ticker": "MC"}],
        });
        assert!(flag(&payload));
    }

    #[test]
    fn synthesis_in_composed_payload_counts() {
        // Some flows persist synthesis only under composed_payload.synthese_marche
        // before lifting it to the top level. Either path means "complete".
        let payload = json!({
            "run_id": "r1",
            "orchestration": {"status": "completed"},
            "pending_recommandations": [{"ticker": "MC"}],
            "composed_payload": {
                "synthese_marche": "Synthese composee disponible.",
            },
        });
        assert!(!flag(&payload));
    }

    #[test]
    fn whitespace_only_synthesis_does_not_count_as_complete() {
        let payload = json!({
            "run_id": "r1",
            "orchestration": {"status": "completed"},
            "pending_recommandations": [{"ticker": "MC"}],
            "synthese_marche": "   \n  ",
        });
        // Empty/whitespace synthesis on a "completed" run is suspicious — flag it.
        assert!(flag(&payload));
    }
}

#[cfg(test)]
mod live_results_tests {
    use super::*;

    fn tickers(state: &serde_json::Value) -> Vec<String> {
        state["pending_recommandations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["ticker"].as_str().unwrap_or("").to_string())
            .collect()
    }

    #[test]
    fn sidecar_lines_are_upserted_by_line_id_and_synthesis_sets_the_payload() {
        let mut state = json!({ "pending_recommandations": [{ "line_id": "pea:MC", "ticker": "MC", "signal": "CONSERVER" }] });
        let sidecar = [
            json!({ "type": "recommendation", "line_id": "pea:MC", "recommendation": { "line_id": "pea:MC", "ticker": "MC", "signal": "ALLEGEMENT" } }),
            json!({ "type": "recommendation", "line_id": "pea:VU", "recommendation": { "line_id": "pea:VU", "ticker": "VU" } }),
            json!({ "type": "recommendation", "line_id": "", "recommendation": { "ticker": "NOID" } }),
            json!({ "type": "synthesis", "composed_payload": { "synthese_marche": "ok" } }),
        ]
        .iter()
        .map(|v| v.to_string())
        .chain(["not json".to_string()])
        .collect::<Vec<_>>()
        .join("\n");
        overlay_mcp_results(&mut state, &sidecar);
        assert_eq!(tickers(&state), vec!["MC", "VU"], "one entry per line, a line id is required");
        assert_eq!(state["pending_recommandations"][0]["signal"], json!("ALLEGEMENT"), "the sidecar is newer");
        assert_eq!(state["composed_payload"]["synthese_marche"], json!("ok"));
    }

    #[test]
    fn upsert_creates_the_list_on_a_fresh_run() {
        let mut state = json!({ "run_id": "r" });
        upsert_pending_recommendation(&mut state, "pea:MC", json!({ "line_id": "pea:MC", "ticker": "MC" }));
        assert_eq!(tickers(&state), vec!["MC"]);
    }

    #[test]
    fn sidecar_path_is_the_one_the_mcp_server_appends_to() {
        let p = mcp_results_path(std::path::Path::new("/x/runtime-state"), "run-1");
        assert_eq!(p, std::path::PathBuf::from("/x/runtime-state/run-1_mcp_results.jsonl"));
        assert_eq!(p.with_extension("merging"), std::path::PathBuf::from("/x/runtime-state/run-1_mcp_results.merging"));
    }
}
