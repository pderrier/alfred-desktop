//! MCP (Model Context Protocol) server — stdio-based JSON-RPC 2.0.
//!
//! Entry point: `run_stdio_server(data_dir)`.
//! Reads newline-delimited JSON-RPC from stdin, writes responses to stdout.
//! Logs to stderr for debugging.
//!
//! Self-contained: no imports from Tauri-dependent modules.

use std::collections::HashSet;

use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};


use anyhow::{anyhow, Result};
use serde_json::{json, Value};

// ── Helpers (local, no crate:: dependencies) ────────────────────────────────

fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn as_text(v: Option<&Value>) -> String {
    v.and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn as_upper(v: Option<&Value>) -> String {
    as_text(v).to_ascii_uppercase()
}

fn log(msg: &str) {
    eprintln!("[mcp-server {}] {}", now_iso(), msg);
}

/// Insert `sector` into `run_state.market[ticker]`. Pure mutator — no I/O.
///
/// Used by `tool_get_line_data` to persist the GICS slug computed during per-
/// line enrichment so the UI can surface it (P1-57). Behaviour :
///   - Idempotent : repeated calls with the same slug are a no-op.
///   - No-op when `sector_slug` is empty.
///   - No-op when `market` is missing or not an object (caller path can't
///     surface sector without market data anyway).
///   - No-op when `market[ticker]` is missing or not an object (graceful : the
///     ticker may not be in market yet — sector will be re-persisted next
///     enrichment cycle).
/// Additive per snapshot UI contract : never touches existing market keys.
pub(crate) fn apply_sector_to_market(rs: &mut Value, ticker: &str, sector_slug: &str) {
    if sector_slug.is_empty() || ticker.is_empty() {
        return;
    }
    let Some(rs_obj) = rs.as_object_mut() else { return; };
    let Some(market) = rs_obj.get_mut("market").and_then(|v| v.as_object_mut()) else { return; };
    let Some(ticker_entry) = market.get_mut(ticker).and_then(|v| v.as_object_mut()) else { return; };
    ticker_entry.insert("sector".to_string(), Value::String(sector_slug.to_string()));
}

/// Walk `pending_recommandations[]` and inject `sector` from
/// `run_state.market[ticker].sector` for each reco. Returns the count of recos
/// that were enriched (newly populated `sector`).
///
/// Used by `report::persist_retry_global_synthesis` as the post-processing step
/// (P1-57 — option B in the audit). The LLM does not reliably copy `sector`
/// from its tool context into reco output (0/15 in production run
/// `019e3c8cce63`), so we backfill from authoritative run_state data.
/// Pure function — no I/O, no global state. Easy to unit-test.
///
/// Behaviour :
///   - Preserves existing `sector` on a reco (never overwrites — caller
///     wins if the LLM did populate it).
///   - Skips recos with no `ticker` (no key to look up).
///   - Skips recos when no `sector` exists in `market[ticker]`.
///   - Returns 0 when `recos` or `market` are not arrays/objects.
pub(crate) fn enrich_recommendations_with_sector(
    recos: &mut Value,
    market: &Value,
) -> usize {
    let Some(market_obj) = market.as_object() else { return 0; };
    let Some(recos_arr) = recos.as_array_mut() else { return 0; };
    let mut count = 0usize;
    for reco in recos_arr.iter_mut() {
        let Some(reco_obj) = reco.as_object_mut() else { continue; };
        // Preserve existing sector — never overwrite.
        if reco_obj.get("sector").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).is_some() {
            continue;
        }
        let ticker = reco_obj.get("ticker").and_then(|v| v.as_str()).unwrap_or("").to_ascii_uppercase();
        if ticker.is_empty() {
            continue;
        }
        let sector_opt = market_obj
            .get(&ticker)
            .or_else(|| market_obj.get(&ticker.to_lowercase()))
            .and_then(|t| t.get("sector"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty());
        if let Some(slug) = sector_opt {
            reco_obj.insert("sector".to_string(), Value::String(slug.to_string()));
            count += 1;
        }
    }
    count
}

/// P1-61 — enrich each recommendation with `current_weight_pct` (computed
/// from `positions`) and `weight_delta_pct` (computed against the LLM-supplied
/// `target_weight_pct`).
///
/// **Always-additive** per `feedback_snapshot_ui_contract`: never touches
/// `target_weight_pct` (LLM output), only ADDS `current_weight_pct` and (when
/// computable) `weight_delta_pct`.
///
/// Behaviour:
///   - Recos for watchlist tickers (no matching position): `current_weight_pct = 0.0`
///     and `weight_delta_pct = target_weight_pct` (delta == target).
///   - Recos where `target_weight_pct` is absent or null: `current_weight_pct`
///     is still attached; `weight_delta_pct` stays absent (CONSERVER /
///     SURVEILLANCE case — no allocation intent to compare against).
///   - Returns the number of recommendations that received any weight field
///     (useful for logging).
///
/// Reuses `compute_weight_pct` from `services::native_collection_helpers`
/// so the formula has exactly one source of truth — see the helper docstring.
pub(crate) fn enrich_recommendations_with_weight(
    recos: &mut Value,
    positions: &[Value],
) -> usize {
    let Some(recos_arr) = recos.as_array_mut() else { return 0; };

    // Total over the valued lines (`position_eur_value`): a line without an
    // EUR price (foreign quote not converted) is out of the total and gets
    // no weight below.
    let total_value = crate::native_collection_helpers::valued_positions_total(positions);

    let mut count = 0usize;
    for reco in recos_arr.iter_mut() {
        let Some(reco_obj) = reco.as_object_mut() else { continue; };
        let ticker = reco_obj
            .get("ticker")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_ascii_uppercase();
        if ticker.is_empty() {
            continue;
        }
        // Look up the position with the matching ticker (case-insensitive).
        // Recos for watchlist tickers have no position → current = 0.0.
        let position = positions.iter().find(|p| {
            p.get("ticker")
                .and_then(|v| v.as_str())
                .map(|t| t.eq_ignore_ascii_case(&ticker))
                .unwrap_or(false)
        });
        let position_value = match position.map(crate::native_collection_helpers::position_eur_value) {
            Some(None) => continue, // held but unvalued: no weight, never 0 %
            Some(Some(value)) => value,
            None => 0.0,
        };

        let current = crate::native_collection_helpers::compute_weight_pct(
            position_value,
            total_value,
        );
        reco_obj.insert("current_weight_pct".to_string(), json!(current));

        // weight_delta_pct only when target_weight_pct is a finite number.
        // The LLM emits `null` for CONSERVER/SURVEILLANCE — we skip delta then.
        if let Some(target) = reco_obj
            .get("target_weight_pct")
            .and_then(|v| v.as_f64())
            .filter(|f| f.is_finite())
        {
            let raw_delta = target - current;
            let delta = (raw_delta * 10.0).round() / 10.0;
            reco_obj.insert("weight_delta_pct".to_string(), json!(delta));
        }
        count += 1;
    }
    count
}

// ── File I/O with simple lock ───────────────────────────────────────────────

fn read_json(path: &Path) -> Result<Value> {
    let raw = fs::read_to_string(path)
        .map_err(|e| anyhow!("read_failed:{}:{e}", path.display()))?;
    serde_json::from_str(&raw).map_err(|e| anyhow!("parse_failed:{}:{e}", path.display()))
}

/// Append a JSONL line to a progress file.
fn append_progress(data_dir: &Path, run_id: &str, event: &Value) {
    let path = data_dir
        .join("runtime-state")
        .join(format!("{run_id}_mcp_progress.jsonl"));
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&path) {
        let line = serde_json::to_string(event).unwrap_or_default();
        let _ = writeln!(f, "{}", line);
    }
}

/// Sidecar entry type written by `finalize_report`: carries the draft the
/// desktop process composes and persists after the synthesis turn.
pub(crate) const FINALIZE_RESULT_TYPE: &str = "finalize";

/// Sidecar entry type carrying a line's sector slug (P1-57), applied to
/// `run_state.market[ticker].sector` by the desktop merge.
pub(crate) const SECTOR_RESULT_TYPE: &str = "sector";

/// Append a result entry to the MCP results sidecar file.
/// The main process merges these into the run state after each batch.
fn append_mcp_result(data_dir: &Path, run_id: &str, result: &Value) {
    let path = crate::run_state::mcp_results_path(&data_dir.join("runtime-state"), run_id);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&path) {
        let line = serde_json::to_string(result).unwrap_or_default();
        let _ = writeln!(f, "{}", line);
    }
}

/// Merge new recommendation into existing: new values win UNLESS they are empty/null
/// and the existing value is non-empty. Prevents overwriting good data with blanks.
/// Merge two recommendations: never overwrite non-empty with empty.
pub fn merge_recommendation(existing: &Value, new: &Value) -> Value {
    let mut merged = existing.clone();
    if let (Some(base), Some(update)) = (merged.as_object_mut(), new.as_object()) {
        for (key, new_val) in update {
            let is_empty = new_val.is_null()
                || (new_val.is_string() && new_val.as_str().unwrap_or_default().trim().is_empty())
                || (new_val.as_array().is_some_and(|a| a.is_empty()));
            let existing_has_value = base.get(key).is_some_and(|v| {
                !v.is_null()
                    && !(v.is_string() && v.as_str().unwrap_or_default().trim().is_empty())
                    && !(v.as_array().is_some_and(|a| a.is_empty()))
            });
            if is_empty && existing_has_value {
                continue;
            }
            base.insert(key.clone(), new_val.clone());
        }
    }
    merged
}

// ── Run state (via in-memory cache) ──────────────────────────────────────────

fn load_run_state(data_dir: &Path, run_id: &str) -> Result<Value> {
    let mut state = crate::run_state_cache::load(data_dir, run_id)?;
    // Overlay sidecar results so tools like finalize_report see recommendations
    let results_path = crate::run_state::mcp_results_path(&data_dir.join("runtime-state"), run_id);
    if let Ok(content) = std::fs::read_to_string(&results_path) {
        crate::run_state::overlay_mcp_results(&mut state, &content);
    }
    Ok(state)
}

/// Run state as the desktop (its single writer) has it: the run file on disk
/// plus BOTH sidecar generations (`.merging` while a merge is in flight, then
/// the live `.jsonl`) — the same overlay the desktop's own readers apply.
/// Never this process' run-state cache: in codex mode the tools run in a
/// long-lived `--mcp-server` child whose cached copy predates every merge the
/// desktop did since, so coverage read from it called finished lines
/// "missing" and line batches re-analysed them (run 01a2b270f2fd: 48 analyses
/// for 36 lines).
fn load_authoritative_run_state(data_dir: &Path, run_id: &str) -> Result<Value> {
    let state_dir = data_dir.join("runtime-state");
    let mut state = read_json(&state_dir.join(format!("{run_id}.json")))
        .map_err(|e| anyhow!("run_not_found:{run_id}:{e}"))?;
    let sidecar = crate::run_state::mcp_results_path(&state_dir, run_id);
    for path in [sidecar.with_extension("merging"), sidecar] {
        if let Ok(content) = std::fs::read_to_string(&path) {
            crate::run_state::overlay_mcp_results(&mut state, &content);
        }
    }
    Ok(state)
}

fn line_memory_path(data_dir: &Path) -> PathBuf {
    data_dir.join("runtime-state").join("line-memory.json")
}

// ── Line-id helpers ─────────────────────────────────────────────────────────

fn make_line_id(value: &Value) -> String {
    let direct = as_text(value.get("line_id"));
    if !direct.is_empty() {
        return direct;
    }
    let ticker = as_upper(value.get("ticker"));
    if ticker.is_empty() {
        return String::new();
    }
    let line_type = {
        let raw = as_text(value.get("type")).to_ascii_lowercase();
        if raw.is_empty() {
            "position".to_string()
        } else {
            raw
        }
    };
    format!("{line_type}:{ticker}")
}

// The expected-line-id set is derived by the single source of truth in
// `report.rs` (`crate::report::derive_expected_line_ids`), which computes the
// same position+watchlist line-id set and additionally sorts it for
// deterministic ordering. The duplicate that previously lived here was removed
// to keep the coverage contract DRY — `tool_check_coverage` now delegates to
// the shared helper.

// ── Collective-memory writes ────────────────────────────────────────────────

/// Record the outcome of one collective-memory write (`stored` = the Alfred
/// API accepted it) for the run statistics, which count only stored writes.
fn record_memory_write(data_dir: &Path, run_id: &str, kind: &str, ticker: &str, stored: bool) {
    if !run_id.is_empty() {
        append_progress(data_dir, run_id, &crate::run_stats::memory_write_event(kind, ticker, stored));
    }
}

// ── JSON-RPC 2.0 helpers ────────────────────────────────────────────────────

fn rpc_ok(id: &Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn rpc_error(id: &Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        },
    })
}

// ── MCP Tool Definitions ────────────────────────────────────────────────────

fn tool_definitions() -> Value {
    json!([
        {
            "name": "get_run_context",
            "description": "Get the current run context: portfolio summary, line IDs, agent guidelines, watchlist.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "run_id": { "type": "string", "description": "The run ID" }
                },
                "required": ["run_id"]
            }
        },
        {
            "name": "get_line_data",
            "description": "Get all data for a specific position/watchlist line: position row, market data, news, shared insights, line memory, quality indicators.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "run_id": { "type": "string", "description": "The run ID" },
                    "line_id": { "type": "string", "description": "Line ID in format type:TICKER (e.g. position:MC, watchlist:ASML)" }
                },
                "required": ["run_id", "line_id"]
            }
        },
        {
            "name": "validate_recommendation",
            "description": "Validate and persist a line recommendation. Returns validation issues or confirms storage.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "run_id": { "type": "string", "description": "The run ID" },
                    "recommendation": { "type": "string", "description": "JSON string of the recommendation object" }
                },
                "required": ["run_id", "recommendation"]
            }
        },
        {
            "name": "validate_synthesis",
            "description": "Validate and store the global synthesis (market summary, immediate actions, next analysis, watchlist opportunities).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "run_id": { "type": "string", "description": "The run ID" },
                    "synthese_marche": { "type": "string", "description": "Market synthesis text (>= 100 chars)" },
                    "actions_immediates": { "type": "string", "description": "JSON string of actions array (max 5)" },
                    "prochaine_analyse": { "type": "string", "description": "Next analysis schedule/notes" },
                    "opportunites_watchlist": { "type": "string", "description": "Watchlist opportunities summary" },
                    "allocation_enveloppe": { "type": "string", "description": "JSON string {enveloppe_eur, lignes:[{ticker, montant_eur, limit_price}], justification_cash} — required when cash is available" }
                },
                "required": ["run_id", "synthese_marche", "actions_immediates", "prochaine_analyse", "opportunites_watchlist"]
            }
        },
        {
            "name": "check_coverage",
            "description": "Synthesis only: check recommendation coverage of the whole run (missing, duplicated, unexpected lines). Not for line batches — other batches analyse the other lines in parallel.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "run_id": { "type": "string", "description": "The run ID" }
                },
                "required": ["run_id"]
            }
        },
        {
            "name": "finalize_report",
            "description": "Finalize the report from the validated synthesis (call after validate_synthesis returned ok=true). Alfred composes and saves the report once your turn ends.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "run_id": { "type": "string", "description": "The run ID" }
                },
                "required": ["run_id"]
            }
        },
        {
            "name": "persist_extracted_fundamentals",
            "description": "Persist LLM-extracted fundamental values to the Alfred API cache.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "ticker": { "type": "string" },
                    "isin": { "type": "string" },
                    "fundamentals": { "type": "string", "description": "JSON string of fundamentals object" }
                },
                "required": ["ticker", "isin", "fundamentals"]
            }
        },
        {
            "name": "persist_shared_insights",
            "description": "Persist shared analysis insights to the Alfred API cache. Optionally includes sector classification and sector analysis memo.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "ticker": { "type": "string" },
                    "isin": { "type": "string" },
                    "insights": { "type": "string", "description": "JSON string of insights object" },
                    "sector": { "type": "string", "description": "GICS sector slug (e.g. energy, tech, financials)" },
                    "sector_analysis": { "type": "string", "description": "2-3 phrases sur le positionnement sectoriel (COT, tendances macro)" }
                },
                "required": ["ticker", "isin", "insights"]
            }
        },
        {
            "name": "persist_deep_news",
            "description": "Persist a deep news summary for a specific article URL. This caches the summary so future runs reuse it instead of re-reading the article.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "ticker": { "type": "string" },
                    "isin": { "type": "string" },
                    "url": { "type": "string", "description": "The article URL" },
                    "title": { "type": "string" },
                    "summary": { "type": "string", "description": "Deep summary of the article (100-800 chars)" },
                    "quality_score": { "type": "integer", "description": "News quality score 0-100" },
                    "relevance": { "type": "string", "description": "high|medium|low" },
                    "staleness": { "type": "string", "description": "fresh|recent|stale" }
                },
                "required": ["ticker", "url", "summary"]
            }
        },
        {
            "name": "ban_deep_news",
            "description": "Ban a news URL as noise for a ticker. Banned articles are filtered out in future runs.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "ticker": { "type": "string" },
                    "isin": { "type": "string" },
                    "url": { "type": "string", "description": "The article URL to ban" },
                    "reason": { "type": "string", "description": "Why: noise, not_relevant, stale, duplicate" }
                },
                "required": ["ticker", "url"]
            }
        }
    ])
}

// ── Tool Implementations ────────────────────────────────────────────────────

fn tool_get_run_context(data_dir: &Path, params: &Value) -> Result<Value> {
    let run_id = as_text(params.get("run_id"));
    let run_state = load_run_state(data_dir, &run_id)?;

    let portfolio = run_state.get("portfolio").cloned().unwrap_or(json!({}));
    let positions = portfolio
        .get("positions")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let line_ids: Vec<Value> = positions
        .iter()
        .map(|p| {
            json!({
                "line_id": make_line_id(p),
                "type": as_text(p.get("type")).to_ascii_lowercase().replace("", "").trim().to_string(),
                "ticker": as_upper(p.get("ticker")),
                "nom": as_text(p.get("nom")),
            })
        })
        .collect();

    let watchlist_items = run_state
        .get("watchlist")
        .and_then(|v| v.get("items"))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let watchlist_line_ids: Vec<Value> = watchlist_items
        .iter()
        .map(|w| {
            json!({
                "line_id": format!("watchlist:{}", as_upper(w.get("ticker"))),
                "type": "watchlist",
                "ticker": as_upper(w.get("ticker")),
                "nom": as_text(w.get("nom")),
            })
        })
        .collect();

    let mut all_lines = line_ids;
    all_lines.extend(watchlist_line_ids);

    // Phase 1: forward cross_account_context so the synthesis turn (codex MCP)
    // sees the same cross-account block as the native paths.
    // Themes are freshly aggregated from line_memory so the LLM sees the
    // most recent state, not the one frozen at collection time.
    let mut cross_account_context = run_state
        .get("cross_account_context")
        .cloned()
        .unwrap_or(Value::Null);
    if cross_account_context.is_object() {
        let themes = crate::native_mcp_analysis::aggregate_cross_account_themes(&run_state);
        if let Some(obj) = cross_account_context.as_object_mut() {
            obj.insert("cross_account_themes".to_string(), themes);
        }
    }

    Ok(json!({
        "portfolio_summary": {
            "valeur_totale": portfolio.get("valeur_totale").cloned().unwrap_or(Value::Null),
            "plus_value_totale": portfolio.get("plus_value_totale").cloned().unwrap_or(Value::Null),
            "liquidites": portfolio.get("liquidites").cloned().unwrap_or(Value::Null),
            // P0-81: parity — the codex MCP agent must see the same known/unknown
            // distinction the native prompt builders render. false → the agent
            // must not treat liquidites as 0 (the tool description spells out the
            // rule). Defaults to false (unknown) when absent from run_state.
            "liquidites_known": portfolio.get("liquidites_known").and_then(|v| v.as_bool()).unwrap_or(false),
            "position_count": positions.len(),
        },
        "lines": all_lines,
        "agent_guidelines": as_text(run_state.get("agent_guidelines")),
        "watchlist": watchlist_items,
        "cross_account_context": cross_account_context,
    }))
}

/// Cap news articles: keep cached deep summaries first, then most recent, up to max.
/// The news a line's analysis is given: 5 articles at most, cached deep
/// summaries first.
pub(crate) fn served_news(news: &Value) -> Value {
    cap_news_articles(news, 5)
}

fn cap_news_articles(news: &Value, max: usize) -> Value {
    let articles_key = if news.get("items").is_some() { "items" }
        else if news.get("articles").is_some() { "articles" }
        else { return news.clone(); };

    let articles = match news.get(articles_key).and_then(|v| v.as_array()) {
        Some(arr) if arr.len() <= max => return news.clone(),
        Some(arr) => arr,
        None => return news.clone(),
    };

    // Score each article: cached deep summaries ranked by quality_score + relevance + freshness
    fn article_sort_key(a: &Value) -> (i64, i64, String) {
        let is_cached = a.get("deep_summary_cached").and_then(|v| v.as_bool()).unwrap_or(false);
        let quality = a.get("deep_quality_score").and_then(|v| v.as_i64()).unwrap_or(0);
        let relevance_score = match a.get("relevance").or_else(|| a.get("deep_relevance"))
            .and_then(|v| v.as_str()).unwrap_or("") {
            "high" => 3, "medium" => 2, "low" => 1, _ => if is_cached { 2 } else { 0 },
        };
        let staleness_score = match a.get("staleness").or_else(|| a.get("deep_staleness"))
            .and_then(|v| v.as_str()).unwrap_or("") {
            "fresh" => 3, "recent" => 2, "stale" => 1, _ => 2,
        };
        let date = a.get("date").or_else(|| a.get("published_at"))
            .and_then(|v| v.as_str()).unwrap_or("").to_string();
        // Composite: cached first (boost 1000), then relevance×staleness×quality, then date
        let boost = if is_cached { 1000 } else { 0 };
        let score = boost + (relevance_score * staleness_score * 10) + quality;
        (score, relevance_score, date)
    }

    let mut scored: Vec<(i64, &Value)> = articles.iter()
        .map(|a| { let (s, _, _) = article_sort_key(a); (s, a) })
        .collect();
    // Sort descending by score
    scored.sort_by(|a, b| b.0.cmp(&a.0));

    let selected: Vec<Value> = scored.into_iter()
        .take(max)
        .map(|(_, a)| a.clone())
        .collect();

    let mut result = news.clone();
    if let Some(obj) = result.as_object_mut() {
        obj.insert(articles_key.to_string(), json!(selected));
    }
    result
}

/// Extract recent transactions and orders for a specific ticker from the run snapshot.
/// Only includes transactions belonging to the account being analyzed.
/// Only the line's own operations: see `operation_match::operation_concerns`.
/// Returns a compact array of {date, action, amount, name} — max 10 items, newest first.
fn build_line_activity(run_state: &Value, ticker: &str, isin: &str, position_name: &str) -> Value {
    let mut items: Vec<Value> = Vec::new();
    let line = crate::operation_match::LineIdentity { ticker, isin, name: position_name };

    // The account being analyzed (e.g. "Plan Epargne en Action")
    let run_account = run_state.get("account").and_then(|v| v.as_str()).unwrap_or("");
    let run_account_lower = run_account.to_lowercase();

    // Transactions are at top-level run_state.transactions (Finary format)
    if let Some(txs) = run_state.get("transactions").and_then(|v| v.as_array()) {
        for tx in txs {
            // Filter by account: transaction.account.display_name or .name must match run account
            let tx_account = tx.get("account")
                .and_then(|a| a.get("display_name").or(a.get("name")))
                .and_then(|v| v.as_str()).unwrap_or("");
            if !run_account_lower.is_empty() && !tx_account.to_lowercase().contains(&run_account_lower) {
                continue;
            }

            let name = tx.get("name").or(tx.get("display_name"))
                .and_then(|v| v.as_str()).unwrap_or("");
            if crate::operation_match::operation_concerns(tx, &line) {
                let date = tx.get("display_date").or(tx.get("date"))
                    .and_then(|v| v.as_str()).unwrap_or("").to_string();
                let value = tx.get("value").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let action = crate::operation_match::transaction_action(name, value);
                let mut item = json!({
                    "date": date,
                    "action": action,
                    "name": truncate_activity_name(name, 60),
                });
                add_operation_amounts(&mut item, tx, value);
                items.push(item);
            }
        }
    }

    // Also check run_state.orders (securities orders from Finary)
    if let Some(orders) = run_state.get("orders").and_then(|v| v.as_array()) {
        for order in orders {
            // Filter by account
            let order_account = order.get("account")
                .and_then(|a| a.get("display_name").or(a.get("name")))
                .and_then(|v| v.as_str()).unwrap_or("");
            if !run_account_lower.is_empty() && !order_account.to_lowercase().contains(&run_account_lower) {
                continue;
            }

            let security_name = order.get("security")
                .and_then(|s| s.get("name").or(s.get("symbol")))
                .and_then(|v| v.as_str()).unwrap_or("");
            // A securities order names its security: the label is not enough.
            if order.get("security").is_some() && crate::operation_match::operation_concerns(order, &line) {
                let date = order.get("date").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let side = order.get("side").and_then(|v| v.as_str()).unwrap_or("buy");
                let quantity = order.get("quantity").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let price = order.get("price").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let mut item = json!({
                    "date": date,
                    "action": side,
                    "quantity": quantity,
                    "price": price,
                    "name": truncate_activity_name(security_name, 60),
                });
                add_operation_amounts(&mut item, order, quantity * price);
                items.push(item);
            }
        }
    }

    // Sort by date descending, cap at 10
    items.sort_by(|a, b| {
        let da = a.get("date").and_then(|v| v.as_str()).unwrap_or("");
        let db = b.get("date").and_then(|v| v.as_str()).unwrap_or("");
        db.cmp(da)
    });
    items.truncate(10);

    json!(items)
}

/// Amount fields of an activity item: EUR, and the native amount with its
/// currency for an operation stated in another one.
fn add_operation_amounts(item: &mut Value, operation: &Value, native: f64) {
    if let Some(object) = item.as_object_mut() {
        object.extend(crate::finary_valuation::operation_amounts(operation, native));
    }
}

fn truncate_activity_name(s: &str, max: usize) -> String {
    // Counted in characters: labels carry accents, a byte cut could split one.
    if s.chars().count() <= max { s.to_string() } else { format!("{}…", s.chars().take(max).collect::<String>()) }
}

/// The run's line ids, for tool errors that must tell the model which lines exist.
fn run_line_ids(run_state: &Value) -> String {
    crate::report::derive_expected_line_ids(run_state).join(", ")
}

fn tool_get_line_data(data_dir: &Path, params: &Value) -> Result<Value> {
    let run_id = as_text(params.get("run_id"));
    let line_id = as_text(params.get("line_id"));
    let run_state = load_run_state(data_dir, &run_id)?;

    // A call that does not name a line must fail loudly: an empty payload
    // reads to the model as "no data for this line" and it falls back to web
    // search (codex run of 2026-12-26 — the call had `ticker=` instead of `line_id=`).
    if line_id.trim().is_empty() {
        return Err(anyhow!(
            "missing_line_id: get_line_data needs line_id=\"type:TICKER\" — one of {}",
            run_line_ids(&run_state)
        ));
    }

    // Parse line_id → type + ticker
    let (line_type, ticker) = if let Some(idx) = line_id.find(':') {
        (
            line_id[..idx].to_string(),
            line_id[idx + 1..].to_ascii_uppercase(),
        )
    } else {
        ("position".to_string(), line_id.to_ascii_uppercase())
    };

    // Find position row
    let positions = run_state
        .get("portfolio")
        .and_then(|v| v.get("positions"))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let watchlist_items = run_state
        .get("watchlist")
        .and_then(|v| v.get("items"))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let position_row = if line_type == "watchlist" {
        watchlist_items
            .iter()
            .find(|w| as_upper(w.get("ticker")) == ticker)
            .cloned()
            .unwrap_or(Value::Null)
    } else {
        positions
            .iter()
            .find(|p| as_upper(p.get("ticker")) == ticker)
            .cloned()
            .unwrap_or(Value::Null)
    };

    // Market data for this ticker
    let market_data = run_state
        .get("market")
        .and_then(|m| m.get(&ticker))
        .cloned()
        .or_else(|| {
            // Try lowercase key
            run_state
                .get("market")
                .and_then(|m| m.get(&ticker.to_lowercase()))
                .cloned()
        })
        .unwrap_or(Value::Null);

    // Nothing at all is known about this line in the run (no row, no market
    // entry): the model named a line that is not part of it. A watchlist row
    // lost to a flush race still has its market entry, so it is not refused.
    if position_row.is_null() && market_data.is_null() {
        return Err(anyhow!(
            "unknown_line_id: {line_id} is not a line of this run — one of {}",
            run_line_ids(&run_state)
        ));
    }

    // Technical snapshot (250d SMA/RSI/MACD/ATR) — populated by the collection
    // worker. The server endpoint may not be deployed yet → expect Null in
    // that case. The prompt builders render "TECHNIQUE : non disponible"
    // when this is missing.
    let technical_snapshot = run_state
        .get("technicals")
        .and_then(|t| t.get(&ticker).or_else(|| t.get(&ticker.to_lowercase())))
        .cloned()
        .unwrap_or(Value::Null);

    // News for this ticker
    let news = {
        let raw = run_state
            .get("news")
            .and_then(|n| n.get(&ticker).or_else(|| n.get(&ticker.to_lowercase())))
            .cloned()
            .unwrap_or(Value::Null);
        served_news(&raw)
    };

    // Shared insights — fetch from API (always fresh, not from run_state)
    let isin = position_row.get("isin").and_then(|v| v.as_str()).unwrap_or(&ticker);
    let shared_insights = crate::enrichment::fetch_shared_insights(&ticker, isin)
        .ok()
        .and_then(|r| r.get("insights").cloned())
        .unwrap_or(Value::Null);

    // Sector classification + COT positioning
    let name = position_row.get("nom").and_then(|v| v.as_str()).unwrap_or("");
    // Canonical Yahoo symbol — resolved during collection and stashed on the
    // position row. Forwarded so the server can route on it for sector/cot
    // lookups (cross-account dedup: PEA STMPA + CTO STM share canonical).
    let canonical_opt = position_row
        .get("resolved_symbol")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty());
    let sector_resp = crate::enrichment::fetch_sector(&ticker, name, isin, canonical_opt).ok();
    let sector_slug = sector_resp.as_ref()
        .and_then(|r| r.get("sector").and_then(|v| v.as_str()))
        .unwrap_or("");
    let sector_analysis = sector_resp.as_ref()
        .and_then(|r| r.get("sector_analysis").cloned())
        .unwrap_or(Value::Null);
    let cot_data = if !sector_slug.is_empty() {
        crate::enrichment::fetch_cot(&ticker, isin, canonical_opt)
            .ok()
            .and_then(|r| r.get("cot").cloned())
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };

    // P1-57 — persist sector slug into `run_state.market[ticker].sector` so the
    // UI (home allocation widget, line-modal chip) can read it without round-
    // tripping through the LLM. Additive parallel field per the snapshot UI
    // contract (`feedback_snapshot_ui_contract`): we never modify existing
    // market keys (price, pe_ratio, etc.), only insert a new `sector` key.
    //
    // Through the sidecar, like every MCP result: a `run_state_cache::patch`
    // here dirtied the MCP child's own (stale) copy of the run, whose 2 s
    // background flush then wrote that whole stale file over the desktop's
    // merges. The desktop applies it at merge (`merge_mcp_results`).
    if !sector_slug.is_empty() {
        append_mcp_result(data_dir, &run_id, &json!({
            "type": SECTOR_RESULT_TYPE,
            "ticker": ticker,
            "sector": sector_slug,
            "at": now_iso(),
        }));
    }

    // Line memory (cross-run) — schema: { "by_ticker": { "AAPL": {...} } }.
    // v0.3 (#22): honour canonical_line_memory_key so a cross-account dup
    // surfaces the same persistent history regardless of which broker ticker
    // the LLM queried for. Legacy fallback to raw ticker key keeps pre-v0.3
    // entries readable.
    let line_memory = {
        let mem_path = line_memory_path(data_dir);
        if mem_path.exists() {
            read_json(&mem_path)
                .ok()
                .map(|mem| crate::native_mcp_analysis::read_line_memory_entry(&mem, &ticker, canonical_opt))
                .unwrap_or(Value::Null)
        } else {
            Value::Null
        }
    };
    // P1-82 Layer-1 ban safety net (parity with native/oauth's
    // build_memory_for_prompt): strip banned-run signal_history entries and
    // recompute derived fields before the codex agent sees them. Then serve
    // the compact model-facing view (thesis + recent signals, no full
    // history dumps) — `line_memory_view` classifies every persisted field.
    let line_memory = {
        let banned = crate::run_deletion::load_banned_run_ids();
        let sanitized = crate::native_mcp_analysis::sanitize_entry_for_banned_runs(&line_memory, &banned);
        crate::line_memory_view::llm_view(&sanitized)
    };

    // Quality indicators — per-run `run_state.quality.by_ticker` map, NOT
    // line-memory. Ticker key is the raw broker ticker (no canonical dedup
    // applies — quality is scoped to the active run only).
    let quality = run_state
        .get("quality")
        .and_then(|q| q.get("by_ticker"))
        .and_then(|bt| bt.get(&ticker)) // LINT-ALLOW: run_state.quality map, not line-memory
        .cloned()
        .unwrap_or(Value::Null);

    // Recent transactions/orders for this ticker (from snapshot)
    let position_name = position_row.get("nom").and_then(|v| v.as_str()).unwrap_or("");
    let activity = build_line_activity(&run_state, &ticker, isin, position_name);

    // Write progress event — "collecting context" step
    append_progress(
        data_dir,
        &run_id,
        &json!({
            "type": "line_progress",
            "ticker": ticker,
            "status": "analyzing",
            "progress": crate::run_stats::LINE_CONTEXT_PROGRESS,
            "at": now_iso(),
        }),
    );

    // Build per-block collection_quality sub-object (additive — never modifies
    // existing fields per the snapshot UI contract). The UI reads this to
    // render per-block freshness badges (✓ frais / ⚠ stale / ✗ indispo).
    // The LLM also reads this to weight evidence quality.
    let collection_quality = build_collection_quality(
        &market_data,
        &technical_snapshot,
        &news,
        &shared_insights,
        &sector_slug,
        &cot_data,
        &line_memory,
    );
    let line_data = json!({
        "line_id": line_id,
        "line_type": line_type,
        "ticker": ticker,
        "sector": sector_slug,
        // The memory is served once, as `line_memory` (not again under the
        // row's `memoire_ligne` collection hydration).
        "position": crate::line_memory_view::position_for_llm(&position_row),
        "market_data": market_data,
        "news": news,
        "shared_insights": shared_insights,
        "sector_cot": {
            "sector": sector_slug,
            "sector_analysis": sector_analysis,
            "cot": cot_data,
        },
        "activity": activity,
        "line_memory": line_memory,
        "quality": quality,
        // ── Additive fields (snapshot UI contract: never replaces existing) ──
        "technical_snapshot": technical_snapshot,
        "collection_quality": collection_quality,
        // Strategy coherence (A1): the investor's strategy, the cash and the
        // line's weight, so the line is judged against the portfolio.
        "portfolio_context": crate::strategy_context::line_portfolio_context(&run_state, &ticker),
    });
    crate::line_provenance::record_received(data_dir, &run_id, &line_data);
    Ok(line_data)
}

/// Build the per-block `collection_quality` sub-object surfaced in the line
/// modal UI and consumed by the LLM. Each block reports `{source, as_of,
/// quality}` (+ optional extras like `samples` for technical or `count` for
/// news). Missing data → `quality: "unavailable"`.
///
/// Quality enum: `"fresh" | "stale" | "degraded" | "unavailable"`.
/// - `fresh`     — server reports it directly, OR data is present and recent
/// - `stale`     — present but older than the freshness window
/// - `degraded`  — present but partial (e.g. < 60 OHLC samples)
/// - `unavailable` — block returned no usable data
fn build_collection_quality(
    market: &Value,
    technical: &Value,
    news: &Value,
    insights: &Value,
    sector_slug: &str,
    cot: &Value,
    line_memory: &Value,
) -> Value {
    let now = now_iso();

    // Spot: derive from market_data
    let spot_source = market.get("source").and_then(|v| v.as_str()).unwrap_or("");
    let has_price = market.get("prix_actuel").and_then(|v| v.as_f64()).is_some();
    let spot = json!({
        "source": if spot_source.is_empty() { Value::Null } else { json!(spot_source) },
        "as_of": now.clone(),
        "quality": if has_price { "fresh" } else { "unavailable" },
    });

    // Fundamentals: derive from market_data (same row exposes PER, margin, etc.)
    let has_pe = market.get("pe_ratio").and_then(|v| v.as_f64()).is_some();
    let has_margin = market.get("profit_margin").and_then(|v| v.as_f64()).is_some();
    let has_growth = market.get("revenue_growth").and_then(|v| v.as_f64()).is_some();
    let has_debt = market.get("debt_to_equity").and_then(|v| v.as_f64()).is_some();
    let fundamentals_count = [has_pe, has_margin, has_growth, has_debt]
        .iter()
        .filter(|b| **b)
        .count();
    let fundamentals_quality = match fundamentals_count {
        4 => "fresh",
        2..=3 => "degraded",
        1 => "degraded",
        _ => "unavailable",
    };
    let fundamentals = json!({
        "source": if spot_source.is_empty() { Value::Null } else { json!(spot_source) },
        "as_of": now.clone(),
        "quality": fundamentals_quality,
    });

    // Technical: from technical_snapshot envelope itself
    let technical_block = if technical.is_object() {
        let server_quality = technical.get("quality").and_then(|v| v.as_str());
        let server_source = technical.get("source").and_then(|v| v.as_str()).unwrap_or("alphavantage:daily");
        let server_as_of = technical.get("as_of").and_then(|v| v.as_str()).unwrap_or(&now);
        let samples = technical.get("samples").and_then(|v| v.as_u64()).unwrap_or(0);
        json!({
            "source": server_source,
            "as_of": server_as_of,
            "quality": server_quality.unwrap_or(if samples >= 200 { "fresh" } else if samples >= 60 { "degraded" } else { "unavailable" }),
            "samples": samples,
        })
    } else {
        json!({
            "source": Value::Null,
            "as_of": Value::Null,
            "quality": "unavailable",
        })
    };

    // News: from articles count
    let articles_count = news
        .get("articles")
        .and_then(|v| v.as_array())
        .map(|a| a.len())
        .unwrap_or(0);
    let news_quality = if articles_count == 0 {
        "unavailable"
    } else if articles_count < 2 {
        "degraded"
    } else {
        "fresh"
    };
    let news_block = json!({
        "source": "searxng",
        "as_of": now.clone(),
        "quality": news_quality,
        "count": articles_count,
    });

    // Sector + COT: derived from sector_slug presence
    let sector_quality = if sector_slug.is_empty() {
        "unavailable"
    } else if cot.is_object() {
        "fresh"
    } else {
        "degraded"
    };
    let sector_cot = json!({
        "source": "cached",
        "as_of": now.clone(),
        "quality": sector_quality,
    });

    // Insights: derived from shared_insights presence
    let insights_block = json!({
        "source": "shared",
        "as_of": now.clone(),
        "quality": if insights.is_object() && !insights.as_object().map(|o| o.is_empty()).unwrap_or(true) {
            "fresh"
        } else {
            "unavailable"
        },
    });

    // Memory: line_memory presence
    let memory_block = json!({
        "source": "local",
        "as_of": now.clone(),
        "quality": if line_memory.is_object() && !line_memory.as_object().map(|o| o.is_empty()).unwrap_or(true) {
            "fresh"
        } else {
            "unavailable"
        },
    });

    json!({
        "spot": spot,
        "fundamentals": fundamentals,
        "technical": technical_block,
        "news": news_block,
        "sector_cot": sector_cot,
        "insights": insights_block,
        "memory": memory_block,
    })
}

/// Pure classifier — returns `(hard_issues, soft_warnings)` for a recommendation.
///
/// Extracted from `tool_validate_recommendation` per
/// `feedback_pure_helper_for_async_testability` so the validation rules can be
/// unit-tested without spinning up a temp `data_dir`, run state, or progress
/// sidecar. The MCP tool wraps this helper and adds I/O concerns (retry
/// bookkeeping, sidecar writes, progress events).
///
/// Rules:
///   - Hard (rejects + retries up to `MAX_VALIDATION_RETRIES`):
///       `synthese_too_short` — under 80 chars
///       `invalid_conviction` — not in {faible, moderee, forte}
///       `invalid_signal`     — not in the line kind's signal set
///                              (`llm_prompts::line_signals`: held enum for
///                              `position:`, verdict enum for `watchlist:`)
///       `invalid_line_id_format` — missing or no `:` separator
///       `invalid_target_weight_pct` — present, non-null, outside `[0, 100]`
///   - Soft (stored, surfaced in `warnings`):
///       `verdict_validation_mismatch` — watchlist line whose
///                              `verdict_validation` is missing or does not
///                              match its signal
///       `analyse_technique_empty` / `analyse_fondamentale_empty` / `analyse_sentiment_empty`
///       `raisons_principales_insufficient` — under 2 entries
///       `action_recommandee_empty`
///       `deep_news_summary_empty`
///       `target_weight_too_high` — > 30 (P1-61, overridable via synthese)
pub(crate) fn classify_recommendation_issues(rec: &Value) -> (Vec<String>, Vec<String>) {
    let mut hard_issues: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    // ── Hard blockers ──
    let synthese = as_text(rec.get("synthese"));
    if synthese.chars().count() < 80 {
        hard_issues.push("synthese_too_short".to_string());
    }

    let conviction = as_text(rec.get("conviction"))
        .to_lowercase()
        .replace('é', "e")
        .replace('è', "e");
    if !["faible", "moderee", "forte"].contains(&conviction.as_str()) {
        hard_issues.push("invalid_conviction".to_string());
    }

    let line_id = as_text(rec.get("line_id"));
    if line_id.is_empty() || !line_id.contains(':') {
        hard_issues.push("invalid_line_id_format".to_string());
    }

    // The signal vocabulary depends on the line kind: a watchlist proposal
    // carries a verdict (ENTRER…ECARTER), a held position a held signal —
    // the same sets the line prompts render (`llm_prompts::line_signals`).
    let is_watchlist = crate::llm_prompts::is_watchlist_line_id(&line_id);
    let signal = as_text(rec.get("signal")).to_ascii_uppercase();
    if !crate::llm_prompts::line_signals(is_watchlist).contains(&signal.as_str()) {
        hard_issues.push("invalid_signal".to_string());
    }
    if is_watchlist {
        let expected = crate::llm_prompts::watchlist_verdict_for_signal(&signal);
        let verdict = as_text(rec.get("verdict_validation")).to_ascii_lowercase();
        if expected.is_some() && expected != Some(verdict.as_str()) {
            warnings.push("verdict_validation_mismatch".to_string());
        }
    }

    // P1-61 — target_weight_pct range validation.
    // Acceptable: absent (key missing) OR explicit `null` (LLM marked
    // CONSERVER/SURVEILLANCE). When present and not null:
    //   - must parse as a finite f64
    //   - must be in [0, 100]   → hard issue otherwise
    //   - >30 emits a SOFT warning (overridable via synthese justification)
    if let Some(target_value) = rec.get("target_weight_pct") {
        if !target_value.is_null() {
            match target_value.as_f64() {
                Some(f) if f.is_finite() && (0.0..=100.0).contains(&f) => {
                    if f > 30.0 {
                        warnings.push("target_weight_too_high".to_string());
                    }
                }
                _ => hard_issues.push("invalid_target_weight_pct".to_string()),
            }
        }
    }

    // ── Soft warnings ──
    if as_text(rec.get("analyse_technique")).is_empty() {
        warnings.push("analyse_technique_empty".to_string());
    }
    if as_text(rec.get("analyse_fondamentale")).is_empty() {
        warnings.push("analyse_fondamentale_empty".to_string());
    }
    if as_text(rec.get("analyse_sentiment")).is_empty() {
        warnings.push("analyse_sentiment_empty".to_string());
    }
    let raisons = rec.get("raisons_principales")
        .and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0);
    if raisons < 2 {
        warnings.push("raisons_principales_insufficient".to_string());
    }
    if as_text(rec.get("action_recommandee")).is_empty() {
        warnings.push("action_recommandee_empty".to_string());
    }
    if as_text(rec.get("deep_news_summary")).is_empty() {
        warnings.push("deep_news_summary_empty".to_string());
    }

    (hard_issues, warnings)
}

/// Rejections allowed per line and kind before the line is given up: quality
/// issues are then accepted with warnings; a line whose data was never loaded
/// is marked failed (never accepted).
const MAX_VALIDATION_RETRIES: u32 = 2;

/// Issue code of a recommendation for a line whose data the model never
/// loaded in this run (see `line_provenance::context_loaded`).
pub(crate) const LINE_DATA_NOT_LOADED: &str = "line_data_not_loaded";

/// Count one validation attempt of `line_id` for `kind`. The data-loading
/// refusal and quality issues have separate budgets, so refusals do not use up
/// the quality retries of the analysis written once the data is loaded.
fn bump_validation_attempt(kind: &str, run_id: &str, line_id: &str) -> u32 {
    let mut counts = validation_attempts();
    let count = counts.entry(format!("{kind}:{run_id}:{line_id}")).or_insert(0);
    *count += 1;
    *count
}

/// Forget the attempts of an accepted item: a later re-run starts afresh.
fn clear_validation_attempts(kind: &str, run_id: &str, line_id: &str) {
    validation_attempts().remove(&format!("{kind}:{run_id}:{line_id}"));
}

fn validation_attempts() -> std::sync::MutexGuard<'static, std::collections::HashMap<String, u32>> {
    static ATTEMPT_COUNTS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, u32>>> =
        std::sync::OnceLock::new();
    ATTEMPT_COUNTS.get_or_init(Default::default).lock().unwrap_or_else(|p| p.into_inner())
}

/// Refusal of a recommendation whose line data was never loaded: tells the
/// model the exact `get_line_data` call to make. Past the retry budget the
/// line is marked failed with a visible error (`final: true`) — the coverage
/// reprise may re-dispatch it; it is never stored without its data.
fn reject_unloaded_line(data_dir: &Path, run_id: &str, rec: &Value, attempts: u32) -> Value {
    let ticker = crate::line_provenance::recommendation_ticker(rec);
    let line_id = as_text(rec.get("line_id"));
    let line_ref = if line_id.contains(':') { line_id } else { format!("type:{ticker}") };
    let call = format!("get_line_data(run_id=\"{run_id}\", line_id=\"{line_ref}\")");
    let is_final = attempts > MAX_VALIDATION_RETRIES;
    let required_action = if is_final {
        format!(
            "Line marked failed: its data was never loaded. Call {call} and base the recommendation \
             on that data before validating it again; otherwise move on to the next line."
        )
    } else {
        format!(
            "Call {call} first, base the recommendation on the data it returns (not on web search \
             alone), then call validate_recommendation again."
        )
    };
    log(&format!("validation: {line_ref} refused ({LINE_DATA_NOT_LOADED}, attempt {attempts})"));
    if !ticker.is_empty() {
        let event = if is_final {
            json!({
                "type": "line_progress",
                "ticker": ticker,
                "status": "failed",
                "progress": "line data never loaded",
                "error": format!("{LINE_DATA_NOT_LOADED}: l'analyse n'a pas chargé les données Alfred de cette ligne"),
            })
        } else {
            json!({
                "type": "line_progress",
                "ticker": ticker,
                "status": "repairing",
                "progress": format!("fixing: {LINE_DATA_NOT_LOADED}"),
            })
        };
        append_progress(data_dir, run_id, &event);
    }
    json!({
        "ok": false,
        "stored": false,
        "issues": [LINE_DATA_NOT_LOADED],
        "required_action": required_action,
        "attempt": attempts,
        "max_retries": MAX_VALIDATION_RETRIES,
        "final": is_final,
    })
}

fn tool_validate_recommendation(data_dir: &Path, params: &Value) -> Result<Value> {
    let run_id = as_text(params.get("run_id"));
    let rec_str = as_text(params.get("recommendation"));
    let mut rec: Value =
        serde_json::from_str(&rec_str).map_err(|e| anyhow!("invalid_recommendation_json:{e}"))?;

    // Progress: validating
    let ticker_for_progress = as_text(rec.get("ticker"));
    if !ticker_for_progress.is_empty() {
        append_progress(data_dir, &run_id, &json!({
            "type": "line_progress",
            "ticker": ticker_for_progress,
            "status": "analyzing",
            "progress": crate::run_stats::LINE_VALIDATION_PROGRESS,
        }));
    }

    let line_id = as_text(rec.get("line_id"));

    // Data-loading contract: a recommendation is only accepted for a line whose
    // data the model received in this run (`get_line_data`). Checked first —
    // a recommendation written without Alfred's data is not repairable by
    // editing its fields — and never waived by the retry cap.
    let provenance = crate::line_provenance::line(
        data_dir,
        &run_id,
        &crate::line_provenance::recommendation_ticker(&rec),
    );
    if !crate::line_provenance::context_loaded(&provenance) {
        let attempts = bump_validation_attempt(LINE_DATA_NOT_LOADED, &run_id, &line_id);
        return Ok(reject_unloaded_line(data_dir, &run_id, &rec, attempts));
    }

    let attempts = bump_validation_attempt("quality", &run_id, &line_id);
    // One canonical signal per line kind before anything reads it (sidecar,
    // line memory, run diff): case/accents, the cross-kind watch word and the
    // held order verbs fold onto the enum; an unknown value stays as-is and
    // `classify_recommendation_issues` rejects it as `invalid_signal`.
    crate::llm_prompts::canonicalize_recommendation_signal(&mut rec);
    let (mut hard_issues, mut warnings) = classify_recommendation_issues(&rec);
    // Strategy coherence: attractiveness range (A1) and the model's own
    // conformity verdict on a sale/trim when the investor wrote guidelines
    // (A3 — the free-text guidelines are judged by the model, never parsed).
    let (attractiveness_hard, attractiveness_warning) =
        crate::strategy_context::attractiveness_issues(&rec);
    hard_issues.extend(attractiveness_hard);
    warnings.extend(attractiveness_warning);
    let has_guidelines = load_run_state(data_dir, &run_id)
        .map(|rs| !as_text(rs.get("agent_guidelines")).trim().is_empty())
        .unwrap_or(false);
    hard_issues.extend(crate::strategy_context::strategy_conformity_issue(&rec, has_guidelines));
    // Amounts of the card: a level that is a share price, and no price or cost
    // of another line of the same conversation (`card_figures`).
    let (own_figures, other_figures) = crate::line_provenance::served_figures(
        data_dir,
        &run_id,
        &crate::line_provenance::recommendation_ticker(&rec),
    );
    hard_issues.extend(crate::card_figures::foreign_amount_issues(&rec, &own_figures, &other_figures));
    let level = crate::card_figures::checked_level(&own_figures, &rec);
    if !matches!(level, crate::card_figures::KeyLevel::Price(..)) {
        // Also once the retries are spent: only a share price is ever stored.
        rec["niveau_cle"] = Value::Null;
    }
    if let crate::card_figures::KeyLevel::Invalid(issue) = level {
        hard_issues.push(issue);
    }

    // Re-derive these locals — they're used by progress events below.
    let synthese = as_text(rec.get("synthese"));
    let signal = as_text(rec.get("signal")).to_ascii_uppercase();

    // Only reject on hard issues (or accept after max retries)
    let issues: Vec<String> = hard_issues.iter().chain(warnings.iter()).cloned().collect();
    if !hard_issues.is_empty() {
        if attempts > MAX_VALIDATION_RETRIES {
            log(&format!("validation: accepting {} after {attempts} attempts (hard issues: {})", line_id, hard_issues.join(", ")));
            // Fall through to storage below
        } else {
            // Reject — model will retry
            if !ticker_for_progress.is_empty() {
                append_progress(data_dir, &run_id, &json!({
                    "type": "line_progress",
                    "ticker": ticker_for_progress,
                    "status": "repairing",
                    "progress": format!("fixing: {}", issues.join(", ")),
                }));
            }
            return Ok(json!({
                "ok": false,
                "stored": false,
                "issues": issues,
                "attempt": attempts,
                "max_retries": MAX_VALIDATION_RETRIES,
            }));
        }
    }

    // P2-6 — apply data-quality post-processing AFTER validation so the
    // validator sees the LLM's actual conviction value, but BEFORE persist
    // so the downgrade is visible in every downstream consumer (sidecar
    // JSONL → run_state → line_memory → synthesis cross-check → UI). The
    // guard runs at this single funnel point shared by both LLM modes
    // (codex / native) per the parity contract — see
    // `docs/llm-mode-parity-contract.md`.
    if crate::llm_post_processing::enforce_data_quality_guards(&mut rec) {
        let ticker_for_log = as_text(rec.get("ticker"));
        let signal_for_log = as_text(rec.get("signal"));
        crate::debug_log(&format!(
            "[p2-6] data_quality=fundamentals_missing — downgraded conviction to degradee \
             for {signal_for_log} {ticker_for_log} (run {run_id})"
        ));
    }

    crate::line_provenance::attach(&mut rec, provenance);
    // Valid — write to sidecar file (main process merges after each batch)
    append_mcp_result(data_dir, &run_id, &json!({
        "type": "recommendation",
        "line_id": line_id,
        "recommendation": rec,
        "at": now_iso(),
    }));

    // `line_done` for the progress relay (desktop process): the relay marks
    // the line done in line_status — the single chokepoint the run progress
    // model counts from — and pushes the recommendation summary to the UI.
    // No count here: this process may be the `--mcp-server` child, whose run
    // state is a stale snapshot (prod run 01a2b270f2fd sent 1/20, 20/20,
    // 1/31… for a 36-line run).
    let ticker_part = line_id.split(':').last().unwrap_or_default();
    let conviction_text = as_text(rec.get("conviction"));
    let synthese_short: String = synthese.chars().take(120).collect();
    // P2-6 — propagate the data_quality flag into live events so the UI can
    // render the warning badge during the run (not only on report re-open).
    // Null when absent so the JS side can treat it as a tri-state without
    // sniffing for missing keys.
    let data_quality_flag = rec.get("data_quality").cloned().unwrap_or(Value::Null);

    append_progress(
        data_dir,
        &run_id,
        &json!({
            "type": "line_done",
            "ticker": ticker_part,
            "recommendation": {
                "signal": signal,
                "conviction": conviction_text,
                "synthese": synthese_short,
                "data_quality": data_quality_flag,
            },
            "at": now_iso(),
        }),
    );

    let mut result = json!({
        "ok": true,
        "stored": true,
        "issues": [],
    });
    if !warnings.is_empty() {
        if let Some(obj) = result.as_object_mut() {
            obj.insert("warnings".to_string(), json!(warnings));
        }
    }
    Ok(result)
}

fn tool_validate_synthesis(data_dir: &Path, params: &Value) -> Result<Value> {
    let run_id = as_text(params.get("run_id"));
    let synthese_marche = as_text(params.get("synthese_marche"));
    let actions_str = as_text(params.get("actions_immediates"));
    let prochaine_analyse = as_text(params.get("prochaine_analyse"));
    let opportunites_watchlist = as_text(params.get("opportunites_watchlist"));
    // Structured envelope allocation (A2). Accepted as an object or as a JSON
    // string (tool arguments are strings for the codex agent).
    let allocation = match params.get("allocation_enveloppe") {
        Some(Value::String(raw)) if !raw.trim().is_empty() => Some(
            serde_json::from_str::<Value>(raw).map_err(|e| anyhow!("invalid_allocation_enveloppe_json:{e}"))?,
        ),
        Some(v) if v.is_object() => Some(v.clone()),
        _ => None,
    };

    let mut actions: Vec<Value> = serde_json::from_str(&actions_str)
        .map_err(|e| anyhow!("invalid_actions_immediates_json:{e}"))?;
    let run_state = load_run_state(data_dir, &run_id)?;

    // P2-7 — backfill `limit_price` and `estimated_amount_eur` from the
    // rationale string when the LLM left them null. Runs at this single
    // funnel point shared by both LLM modes (codex / native)
    // per the parity contract. Pure post-processing: never overwrites a
    // populated value; never invents data when the rationale names no
    // plausible price.
    {
        let mut actions_value = Value::Array(actions);
        let mutated_count =
            crate::llm_post_processing::backfill_actions_immediates(&mut actions_value, &run_state);
        if mutated_count > 0 {
            crate::debug_log(&format!(
                "[p2-7] backfilled {mutated_count} action_immediate(s) for run {run_id}"
            ));
        }
        actions = actions_value
            .as_array()
            .cloned()
            .unwrap_or_default();
    }

    let mut issues: Vec<String> = Vec::new();

    // synthese_marche >= 100 chars
    if synthese_marche.chars().count() < 100 {
        issues.push("synthese_marche_too_short".to_string());
    }

    // The actions must pass the SAME validator the report is composed with
    // (`report::validate_immediate_actions`): a draft accepted here and
    // flagged at compose time (e.g. `price_limit_forbidden_for_market`) left
    // the report with warnings the model never saw.
    let mut actions_value = Value::Array(actions);
    crate::report::normalize_actions_order_type(&mut actions_value);
    let actions = actions_value.as_array().cloned().unwrap_or_default();
    let (action_errors, _) = crate::report::validate_immediate_actions(&actions);
    issues.extend(action_errors);

    // Cross-check: actions must be consistent with per-line signals
    issues.extend(crate::strategy_context::envelope_allocation_issues(&run_state, allocation.as_ref()));
    issues.extend(crate::strategy_context::oversold_action_issues(&run_state, &actions));
    let recs = run_state.get("pending_recommandations")
        .and_then(|v| v.as_array()).cloned().unwrap_or_default();
    let actionable_signals = ["ACHAT_FORT", "ACHAT", "VENTE", "ALLEGEMENT", "RENFORCEMENT"];
    for (i, action) in actions.iter().enumerate() {
        let action_ticker = as_text(action.get("ticker")).to_uppercase();
        if action_ticker.is_empty() { continue; }
        let line_rec = recs.iter().find(|r|
            as_text(r.get("ticker")).to_uppercase() == action_ticker
        );
        if let Some(rec) = line_rec {
            let line_signal = as_text(rec.get("signal")).to_uppercase();
            if !actionable_signals.contains(&line_signal.as_str()) {
                issues.push(format!(
                    "action_{i}_{action_ticker}_conflicts_with_line_signal_{line_signal}"
                ));
            }
        }
    }

    // A far too long letter is sent back, but length alone never costs the
    // user his report: past the retry budget it is accepted with a warning.
    const LENGTH: &str = "synthesis_length";
    let mut warnings: Vec<String> = Vec::new();
    if let Some(issue) = crate::synthesis_letter::letter_length_issue(&synthese_marche) {
        if bump_validation_attempt(LENGTH, &run_id, "") <= MAX_VALIDATION_RETRIES {
            issues.push(issue);
        } else {
            warnings.push(issue);
        }
    }

    if !issues.is_empty() {
        return Ok(json!({
            "ok": false,
            "issues": issues,
        }));
    }
    clear_validation_attempts(LENGTH, &run_id, "");

    // Valid — write to sidecar file (main process merges after batch)
    let composed = json!({
        "synthese_marche": synthese_marche,
        "actions_immediates": actions,
        "prochaine_analyse": prochaine_analyse,
        "opportunites_watchlist": opportunites_watchlist,
        "allocation_enveloppe": allocation.unwrap_or(Value::Null),
    });
    append_mcp_result(data_dir, &run_id, &json!({
        "type": "synthesis",
        "composed_payload": composed,
        "at": now_iso(),
    }));

    append_progress(
        data_dir,
        &run_id,
        &json!({
            "type": "synthesis_progress",
            "progress": "synthesis validated — composing report\u{2026}",
            "at": now_iso(),
        }),
    );

    Ok(json!({
        "ok": true,
        "issues": [],
        "warnings": warnings,
    }))
}

fn tool_check_coverage(data_dir: &Path, params: &Value) -> Result<Value> {
    let run_id = as_text(params.get("run_id"));

    append_progress(data_dir, &run_id, &json!({
        "type": "synthesis_progress",
        "progress": "checking coverage\u{2026}",
    }));

    let run_state = load_authoritative_run_state(data_dir, &run_id)?;

    // Expected set + missing gap come from the single source of truth in
    // `report.rs` so the synthesis-turn re-analysis loop and this tool agree
    // on coverage byte-for-byte. `make_line_id` reconstructs `type:ticker`
    // when the LLM omits `line_id` — identical to `report::as_line_id`.
    let expected = crate::report::derive_expected_line_ids(&run_state);
    let expected_set: HashSet<String> = expected.iter().cloned().collect();
    let missing = crate::report::missing_line_ids(&run_state);

    let pending = run_state
        .get("pending_recommandations")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let mut covered = HashSet::new();
    let mut duplicates = Vec::new();
    let mut unexpected = Vec::new();

    for rec in &pending {
        let lid = make_line_id(rec);
        if lid.is_empty() {
            continue;
        }
        if !covered.insert(lid.clone()) {
            duplicates.push(lid.clone());
        }
        if !expected_set.contains(&lid) {
            unexpected.push(lid);
        }
    }

    let ok = missing.is_empty() && duplicates.is_empty();

    Ok(json!({
        "ok": ok,
        "expected_count": expected.len(),
        "covered_count": covered.len(),
        "missing": missing,
        "duplicates": duplicates,
        "unexpected": unexpected,
    }))
}

/// Record the model's decision to finalize the report. The tool does NOT
/// write the run-state file: in codex mode it runs inside the MCP-server
/// SUBPROCESS, and a direct write there raced the desktop process' run-state
/// cache (still resident with the pre-synthesis `running` snapshot), whose
/// flushes clobbered the completed report — the desktop then concluded
/// "finalize_report not called" and overwrote the model's synthesis with a
/// fallback (run 01a2b270f2fd). Like every other MCP result, finalize goes
/// through the sidecar; the desktop process — the run-state's single writer —
/// composes and persists the report after the turn
/// (`native_mcp_analysis::commit_synthesis_report`), identically for codex and
/// native (which dispatches this same tool in-process).
fn tool_finalize_report(data_dir: &Path, params: &Value) -> Result<Value> {
    let run_id = as_text(params.get("run_id"));

    let run_state = load_run_state(data_dir, &run_id)?;
    let pending = run_state.get("pending_recommandations")
        .and_then(|v| v.as_array()).cloned().unwrap_or_default();
    if pending.is_empty() {
        return Err(anyhow!("no_recommendations_to_finalize"));
    }
    let composed = run_state.get("composed_payload").cloned().unwrap_or(json!({}));
    if as_text(composed.get("synthese_marche")).is_empty() {
        return Err(anyhow!(
            "synthesis_not_validated: call validate_synthesis until ok=true, then finalize_report"
        ));
    }

    let draft = json!({
        "synthese_marche": composed.get("synthese_marche").cloned().unwrap_or(json!("")),
        "actions_immediates": composed.get("actions_immediates").cloned().unwrap_or(json!([])),
        "prochaine_analyse": composed.get("prochaine_analyse").cloned().unwrap_or(json!("")),
        "opportunites_watchlist": composed.get("opportunites_watchlist").cloned().unwrap_or(json!("")),
        "allocation_enveloppe": composed.get("allocation_enveloppe").cloned().unwrap_or(Value::Null),
        "llm_utilise": "codex-mcp",
    });
    append_mcp_result(data_dir, &run_id, &json!({
        "type": FINALIZE_RESULT_TYPE,
        "draft": draft,
        "at": now_iso(),
    }));
    append_progress(
        data_dir,
        &run_id,
        &json!({
            "type": "synthesis_progress",
            "progress": "report finalized — composing\u{2026}",
            "at": now_iso(),
        }),
    );

    Ok(json!({
        "ok": true,
        "recommendation_count": pending.len(),
        "note": "Rapport accepte : Alfred le compose et l'enregistre a la fin de ce tour.",
    }))
}

fn tool_persist_extracted_fundamentals(data_dir: &Path, params: &Value) -> Result<Value> {
    let ticker = as_text(params.get("ticker"));
    let isin = as_text(params.get("isin"));
    let run_id = as_text(params.get("run_id"));
    let fundamentals_str = as_text(params.get("fundamentals"));
    let fundamentals: Value = serde_json::from_str(&fundamentals_str)
        .map_err(|e| anyhow!("invalid_fundamentals_json:{e}"))?;

    if !ticker.is_empty() && !run_id.is_empty() {
        append_progress(data_dir, &run_id, &json!({
            "type": "line_progress", "ticker": ticker,
            "status": "analyzing", "progress": "persisting fundamentals\u{2026}",
        }));
    }

    let stored = crate::alfred_api_client::persist_extracted_fundamentals(&ticker, &isin, &fundamentals);
    record_memory_write(data_dir, &run_id, "fundamentals", &ticker, stored);

    Ok(json!({ "ok": true, "stored": stored }))
}

fn tool_persist_shared_insights(data_dir: &Path, params: &Value) -> Result<Value> {
    let ticker = as_text(params.get("ticker"));
    let isin = as_text(params.get("isin"));
    let run_id = as_text(params.get("run_id"));
    let insights_str = as_text(params.get("insights"));
    let insights: Value =
        serde_json::from_str(&insights_str).map_err(|e| anyhow!("invalid_insights_json:{e}"))?;

    if !ticker.is_empty() && !run_id.is_empty() {
        append_progress(data_dir, &run_id, &json!({
            "type": "line_progress", "ticker": ticker,
            "status": "analyzing", "progress": "sharing insights\u{2026}",
        }));
    }

    // Extract optional sector fields from params
    let sector = params.get("sector").and_then(|v| v.as_str());
    let sector_analysis = params.get("sector_analysis").and_then(|v| v.as_str());
    let stored = crate::alfred_api_client::persist_shared_insights(&ticker, &isin, &insights, sector, sector_analysis);
    record_memory_write(data_dir, &run_id, "insights", &ticker, stored);

    Ok(json!({ "ok": true, "stored": stored }))
}

fn tool_persist_deep_news(data_dir: &Path, arguments: &Value) -> Result<Value> {
    let ticker = as_text(arguments.get("ticker"));
    let isin = as_text(arguments.get("isin"));
    let run_id = as_text(arguments.get("run_id"));
    let url = as_text(arguments.get("url"));
    let title = as_text(arguments.get("title"));
    let summary = as_text(arguments.get("summary"));
    let quality_score = arguments.get("quality_score").and_then(|v| v.as_u64()).unwrap_or(50);
    let relevance = as_text(arguments.get("relevance"));
    let staleness = as_text(arguments.get("staleness"));

    if ticker.is_empty() || url.is_empty() || summary.is_empty() {
        return Err(anyhow!("ticker + url + summary required"));
    }

    if !run_id.is_empty() {
        append_progress(data_dir, &run_id, &json!({
            "type": "line_progress", "ticker": ticker,
            "status": "analyzing", "progress": "caching deep news\u{2026}",
        }));
    }

    let stored = crate::alfred_api_client::persist_deep_news_summary(
        &ticker, &isin, &url, &title, &summary,
        quality_score,
        if relevance.is_empty() { "medium" } else { &relevance },
        if staleness.is_empty() { "recent" } else { &staleness },
    );
    record_memory_write(data_dir, &run_id, "deep_news", &ticker, stored);
    Ok(json!({ "ok": true, "stored": stored }))
}

fn tool_ban_deep_news(data_dir: &Path, arguments: &Value) -> Result<Value> {
    let ticker = as_text(arguments.get("ticker"));
    let isin = as_text(arguments.get("isin"));
    let run_id = as_text(arguments.get("run_id"));
    let url = as_text(arguments.get("url"));
    let reason = as_text(arguments.get("reason"));

    if ticker.is_empty() || url.is_empty() {
        return Err(anyhow!("ticker + url required"));
    }

    let ban_reason = if reason.is_empty() { "noise" } else { &reason };

    if !run_id.is_empty() {
        append_progress(data_dir, &run_id, &json!({
            "type": "line_progress", "ticker": ticker,
            "status": "analyzing", "progress": format!("banning noise: {ban_reason}"),
        }));
    }

    let stored = crate::alfred_api_client::ban_deep_news_url(&ticker, &isin, &url, ban_reason);
    record_memory_write(data_dir, &run_id, "deep_news_ban", &ticker, stored);
    Ok(json!({ "ok": true, "stored": stored }))
}

/// The chat's only tool. Run and memory are read from disk: the chat's server
/// outlives many runs and notes, its own caches would serve old ones.
fn tool_get_line_dossier(data_dir: &Path, params: &Value) -> Result<Value> {
    let run_state = load_authoritative_run_state(data_dir, &as_text(params.get("run_id")))?;
    let store = crate::native_mcp_analysis::line_memory_from_disk(&line_memory_path(data_dir));
    let dossier = crate::chat_context::line_dossier(&run_state, &store, &as_text(params.get("ticker")))?;
    Ok(json!({ "dossier": dossier }))
}

// ── Tool dispatch ───────────────────────────────────────────────────────────

/// Run a tool with its arguments and its result free of zero-width characters
/// (`model_text`). Shared by the MCP server and the native backend.
fn run_tool(data_dir: &Path, name: &str, arguments: &Value) -> Result<Value> {
    let mut arguments = arguments.clone();
    crate::model_text::strip_zero_width(&mut arguments);
    let mut result = run_named_tool(data_dir, name, &arguments)?;
    crate::model_text::strip_zero_width(&mut result);
    Ok(result)
}

fn run_named_tool(data_dir: &Path, name: &str, arguments: &Value) -> Result<Value> {
    match name {
        "get_run_context" => tool_get_run_context(data_dir, arguments),
        "get_line_data" => tool_get_line_data(data_dir, arguments),
        "validate_recommendation" => tool_validate_recommendation(data_dir, arguments),
        "validate_synthesis" => tool_validate_synthesis(data_dir, arguments),
        "check_coverage" => tool_check_coverage(data_dir, arguments),
        "finalize_report" => tool_finalize_report(data_dir, arguments),
        "persist_extracted_fundamentals" => tool_persist_extracted_fundamentals(data_dir, arguments),
        "persist_shared_insights" => tool_persist_shared_insights(data_dir, arguments),
        "persist_deep_news" => tool_persist_deep_news(data_dir, arguments),
        "ban_deep_news" => tool_ban_deep_news(data_dir, arguments),
        crate::chat_context::DOSSIER_TOOL => tool_get_line_dossier(data_dir, arguments),
        _ => Err(anyhow!("unknown_tool:{name}")),
    }
}

fn dispatch_tool(data_dir: &Path, name: &str, arguments: &Value) -> Value {
    match run_tool(data_dir, name, arguments) {
        // Compact JSON: the model parses it as well as pretty JSON, and a
        // codex batch re-sends every tool result on each model round, so
        // indentation is paid many times over.
        Ok(value) => json!({
            "content": [{
                "type": "text",
                "text": serde_json::to_string(&value).unwrap_or_default(),
            }],
            "isError": false,
        }),
        Err(e) => json!({
            "content": [{
                "type": "text",
                "text": format!("Error: {e}"),
            }],
            "isError": true,
        }),
    }
}

// ── Public API for native backend (no IPC) ─────────────────────────────────

/// Execute a tool directly without JSON-RPC wrapping. Used by `openai_client.rs`.
/// Returns the raw tool result (not wrapped in MCP content/isError envelope).
pub fn dispatch_tool_direct(data_dir: &std::path::Path, name: &str, arguments: &Value) -> Value {
    match run_tool(data_dir, name, arguments) {
        Ok(v) => v,
        Err(e) => json!({ "error": e.to_string() }),
    }
}

/// Tool definitions in OpenAI function-calling format (for native backend).
pub fn tool_definitions_openai() -> Vec<Value> {
    tool_definitions().as_array().into_iter().flatten().map(openai_definition).collect()
}

/// One MCP tool definition in OpenAI function-calling format.
pub(crate) fn openai_definition(tool: &Value) -> Value {
    json!({
        "name": tool.get("name").and_then(|v| v.as_str()).unwrap_or_default(),
        "description": tool.get("description").and_then(|v| v.as_str()).unwrap_or_default(),
        "parameters": tool.get("inputSchema").cloned().unwrap_or(json!({"type": "object", "properties": {}})),
    })
}

// ── MCP Request Handler ─────────────────────────────────────────────────────

fn handle_request(data_dir: &Path, msg: &Value, tool_filter: Option<&[String]>) -> Option<Value> {
    let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
    let id = msg.get("id").cloned().unwrap_or(Value::Null);
    let params = msg.get("params").cloned().unwrap_or(json!({}));

    // Notifications have no id — no response needed
    if id.is_null() && !method.is_empty() {
        log(&format!("notification: {method}"));
        return None;
    }

    match method {
        "initialize" => {
            log("initialize");
            Some(rpc_ok(
                &id,
                json!({
                    "protocolVersion": "2024-11-05",
                    "capabilities": {
                        "tools": {}
                    },
                    "serverInfo": {
                        "name": "alfred-mcp-server",
                        "version": "0.1.0"
                    }
                }),
            ))
        }

        "tools/list" => {
            log("tools/list");
            let mut all = tool_definitions();
            // The chat's read-only tool is listed only when asked for by name.
            if tool_filter.is_some_and(|filter| filter.iter().any(|f| f == crate::chat_context::DOSSIER_TOOL)) {
                if let Some(tools) = all.as_array_mut() {
                    tools.push(crate::chat_context::dossier_tool_definition());
                }
            }
            let filtered = if let Some(filter) = tool_filter {
                all.as_array()
                    .map(|arr| arr.iter()
                        .filter(|t| t.get("name").and_then(|v| v.as_str()).map(|n| filter.iter().any(|f| f == n)).unwrap_or(false))
                        .cloned().collect::<Vec<_>>())
                    .map(|v| json!(v))
                    .unwrap_or(all)
            } else {
                all
            };
            Some(rpc_ok(
                &id,
                json!({
                    "tools": filtered,
                }),
            ))
        }

        "tools/call" => {
            let tool_name = as_text(params.get("name"));
            let arguments = params.get("arguments").cloned().unwrap_or(json!({}));
            // Reject tools not in the filter
            if let Some(filter) = tool_filter {
                if !filter.iter().any(|f| f == &tool_name) {
                    log(&format!("tools/call: {tool_name} REJECTED (not in filter)"));
                    return Some(rpc_ok(&id, json!({
                        "content": [{"type": "text", "text": format!("Tool '{tool_name}' not available in this turn.")}],
                        "isError": true
                    })));
                }
            }
            log(&format!("tools/call: {tool_name}"));
            let result = dispatch_tool(data_dir, &tool_name, &arguments);
            Some(rpc_ok(&id, result))
        }

        "" => {
            // No method — possibly malformed
            log("received message with no method");
            Some(rpc_error(&id, -32600, "Invalid Request: no method"))
        }

        other => {
            log(&format!("unknown method: {other}"));
            Some(rpc_error(&id, -32601, &format!("Method not found: {other}")))
        }
    }
}

// ── Entry Point ─────────────────────────────────────────────────────────────

/// Run the MCP stdio server. Blocks until stdin is closed.
pub fn run_stdio_server(data_dir: PathBuf) -> anyhow::Result<()> {
    run_stdio_server_with_filter(data_dir, None)
}

pub fn run_stdio_server_filtered(data_dir: PathBuf, allowed_tools: Vec<String>) -> anyhow::Result<()> {
    run_stdio_server_with_filter(data_dir, Some(allowed_tools))
}

fn run_stdio_server_with_filter(data_dir: PathBuf, tool_filter: Option<Vec<String>>) -> anyhow::Result<()> {
    log(&format!("starting MCP server, data_dir={}, filter={:?}", data_dir.display(), tool_filter));

    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut stdout_lock = stdout.lock();

    for line_result in stdin.lock().lines() {
        let line = match line_result {
            Ok(l) => l,
            Err(e) => {
                log(&format!("stdin read error: {e}"));
                break;
            }
        };

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                log(&format!("JSON parse error: {e}"));
                let err = rpc_error(&Value::Null, -32700, &format!("Parse error: {e}"));
                let _ = writeln!(stdout_lock, "{}", serde_json::to_string(&err).unwrap_or_default());
                let _ = stdout_lock.flush();
                continue;
            }
        };

        if let Some(response) = handle_request(&data_dir, &msg, tool_filter.as_deref()) {
            let response_str = serde_json::to_string(&response).unwrap_or_default();
            let _ = writeln!(stdout_lock, "{}", response_str);
            let _ = stdout_lock.flush();
        }
    }

    log("stdin closed, shutting down");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── The `--mcp-server` child never writes the run file ─────────

    /// The desktop process is the run file's single writer; the codex
    /// `--mcp-server` child reports through the sidecars only (run
    /// 01a2b270f2fd: the child's stale cache flush clobbered the completed
    /// report). Every tool the child exposes is called through the child's
    /// JSON-RPC entry point, then its run-state cache is flushed as its
    /// background thread would: the run file must be byte-for-byte unchanged
    /// while the sidecar did receive the results.
    #[test]
    fn mcp_child_tools_never_write_the_run_file() {
        let _guard = crate::helpers::test_env_lock();
        let saved: Vec<(&str, Option<String>)> = ["ALFRED_STATE_DIR", "ALFRED_API_ENABLED"]
            .iter()
            .map(|k| (*k, std::env::var(k).ok()))
            .collect();
        crate::run_state_cache::reset_cache();
        let base = std::env::temp_dir().join(format!("alfred-mcp-child-{}-{}", std::process::id(), crate::now_epoch_ms()));
        let state_dir = base.join("runtime-state");
        fs::create_dir_all(&state_dir).unwrap();
        std::env::set_var("ALFRED_STATE_DIR", &state_dir);
        std::env::set_var("ALFRED_API_ENABLED", "0");

        let run_id = "mcpchild_run";
        let run = json!({
            "run_id": run_id, "account": "PEA Demo",
            "orchestration": { "status": "running", "stage": "llm_generating" },
            "portfolio": {
                "valeur_totale": 1000.0, "liquidites": 0.0, "liquidites_known": true,
                "positions": [{ "ticker": "MC", "nom": "MC SA", "type": "position", "quantite": 10.0,
                                "prix_actuel": 100.0, "valeur_actuelle": 1000.0, "isin": "FR0000000001" }],
            },
            "market": { "MC": { "prix_actuel": 100.0, "currency": "EUR", "source": "boursorama:spot" } },
            "line_status": { "MC": "analyzing" },
            "pending_recommandations": [],
        });
        let run_path = state_dir.join(format!("{run_id}.json"));
        fs::write(&run_path, serde_json::to_string_pretty(&run).unwrap()).unwrap();
        let before = fs::read(&run_path).unwrap();

        let rec = json!({
            "line_id": "position:MC", "ticker": "MC", "type": "position", "signal": "CONSERVER",
            "conviction": "moderee", "attractivite_nouvel_euro": 50,
            "synthese": "MC: conserver la ligne avec discipline active, suivi du risque et lecture fondamentale suffisamment detaillee pour valider.",
            "analyse_technique": "Momentum stable.", "analyse_fondamentale": "Qualite robuste.",
            "analyse_sentiment": "Neutre.", "raisons_principales": ["Qualite", "Execution"],
            "action_recommandee": "Conserver",
        });
        let arguments = json!({
            "run_id": run_id, "line_id": "position:MC", "ticker": "MC", "isin": "FR0000000001",
            "recommendation": rec.to_string(),
            "synthese_marche": "Synthese suffisamment longue du portefeuille pour passer le controle de longueur du validateur de synthese.",
            "actions_immediates": "[]", "prochaine_analyse": "Dans un mois", "opportunites_watchlist": "",
            "fundamentals": {}, "insights": [], "summary": "Resume.", "url": "https://example.test/a", "reason": "noise",
        });
        let names: Vec<String> = tool_definitions()
            .as_array()
            .unwrap()
            .iter()
            .map(|t| as_text(t.get("name")))
            .collect();
        for (i, name) in names.iter().enumerate() {
            let msg = json!({ "jsonrpc": "2.0", "id": i + 1, "method": "tools/call",
                              "params": { "name": name, "arguments": arguments } });
            assert!(handle_request(&base, &msg, None).is_some(), "{name} answered");
        }
        crate::run_state_cache::flush_to_disk();
        let after = fs::read(&run_path).unwrap();
        let sidecar = fs::read_to_string(crate::run_state::mcp_results_path(&state_dir, run_id)).unwrap_or_default();

        crate::run_state_cache::reset_cache();
        for (key, value) in saved {
            match value {
                Some(v) => std::env::set_var(key, v),
                None => std::env::remove_var(key),
            }
        }
        let _ = fs::remove_dir_all(&base);

        assert!(names.len() >= 10, "every exposed tool is exercised: {names:?}");
        assert!(sidecar.contains("\"type\":\"recommendation\""), "the tools did run (sidecar): {sidecar}");
        assert!(before == after, "the --mcp-server child wrote the run file");
    }

    // ── build_line_activity: amounts in EUR ────────────────────────

    #[test]
    fn line_activity_never_labels_a_foreign_amount_as_eur() {
        fn with(mut base: Value, extra: Value) -> Value {
            for (key, value) in extra.as_object().unwrap() {
                base[key] = value.clone();
            }
            base
        }
        let account = json!({ "display_name": "CTO Demo" });
        let order = |currency: &str, extra: Value| with(json!({
            "account": account, "date": "2026-01-02", "side": "buy", "quantity": 4.0, "price": 50.0,
            "security": { "name": "ACME Corp", "currency": { "code": currency } }
        }), extra);
        let tx = |extra: Value| with(json!({
            "account": account, "display_date": "2026-01-03", "name": "ACHAT - ACME", "value": -100.0
        }), extra);
        let run = |orders: Vec<Value>, transactions: Vec<Value>| build_line_activity(
            &json!({ "account": "CTO Demo", "orders": orders, "transactions": transactions }),
            "ACME", "US0000000001", "ACME Corp",
        );

        assert_eq!(run(vec![order("EUR", json!({}))], vec![])[0], json!({
            "date": "2026-01-02", "action": "buy", "quantity": 4.0, "price": 50.0,
            "amount_eur": 200.0, "name": "ACME Corp"
        }), "EUR order unchanged");
        assert_eq!(run(vec![], vec![tx(json!({}))])[0]["amount_eur"], json!(100.0));

        let converted = run(vec![order("USD", json!({ "value_eur": -180.0 }))], vec![]);
        assert_eq!(converted[0]["amount_eur"], json!(180.0));
        assert_eq!(converted[0]["amount_native"], json!(200.0));
        assert_eq!(converted[0]["currency"], "USD");

        let unknown = run(vec![order("USD", json!({}))], vec![]);
        assert!(unknown[0].get("amount_eur").is_none(), "no conversion, no EUR amount: {unknown}");
        assert_eq!(unknown[0]["amount_native"], json!(200.0));

        let usd = run(vec![], vec![tx(json!({ "currency": { "code": "USD" }, "value_eur": -90.0 }))]);
        assert_eq!(usd[0]["amount_eur"], json!(90.0));
        assert_eq!(usd[0]["action"], "achat");
    }

    #[test]
    fn line_activity_only_holds_operations_of_the_line_security() {
        let tx = |name: &str, value: f64| json!({
            "account": { "name": "PEA Demo" }, "date": "2026-01-03", "name": name, "value": value
        });
        let transactions: Vec<Value> = [
            ("ACHAT COMPTANT - TOBRIL", -10.0),
            ("ACHAT COMPTANT - CAVERNELLI", -10.0),
            ("ACHAT COMPTANT - TARVEL-BRISSAC", -10.0),
            ("VENTE COMPTANT - MARDEL OPTIQUE SE", 10.0),
            ("PAIEMENT DE COUPON - KTPHOTONIQUE", 1.0),
            ("ACHAT COMPTANT - COLORANE", -10.0),
            ("ACHAT ETRANGER - KARL FJORDHAL CL.B", -10.0),
            ("PAIEMENT DE COUPON - QXA", 1.0),
            ("TAXE TRANSACTIONS FINANCIERES - QXA", -0.1),
            ("ACHAT COMPTANT - FUZIONGROUP", -10.0),
            ("ACHAT COMPTANT - NOR FLUIDE", -10.0),
        ].into_iter().map(|(name, value)| tx(name, value)).collect();
        // Orders without a `security` (current Finary shape) match no line.
        let state = json!({ "account": "PEA Demo", "transactions": transactions,
            "orders": [{ "account": { "name": "PEA Demo" }, "name": "ACHAT COMPTANT - TOBRIL", "value": -10.0 }] });
        let activity = |ticker: &str, name: &str| -> Vec<(String, String)> {
            build_line_activity(&state, ticker, "", name)
                .as_array().unwrap().iter()
                .map(|item| (as_text(item.get("action")), as_text(item.get("name"))))
                .collect()
        };
        let one = |action: &str, name: &str| vec![(action.to_string(), name.to_string())];
        assert!(activity("OBR", "Obrecht Loisirs").is_empty());
        assert!(activity("AV", "Avelange").is_empty());
        assert!(activity("OR", "L'Oriel").is_empty());
        assert!(activity("EM", "Eldor Matériaux").is_empty(), "PAIEMENT is not EM");
        assert!(activity("NOR", "Norbel SE").is_empty(), "a ticker never wins over another security's name");
        assert_eq!(activity("TB", "Tarvel Brissac"), one("achat", "ACHAT COMPTANT - TARVEL-BRISSAC"));
        assert_eq!(activity("FZ", "Fuzion"), one("achat", "ACHAT COMPTANT - FUZIONGROUP"));
        assert_eq!(activity("MO", "Mardel Optique SE"), one("vente", "VENTE COMPTANT - MARDEL OPTIQUE SE"));
        assert_eq!(activity("QX", "QXA"), [
            ("coupon".to_string(), "PAIEMENT DE COUPON - QXA".to_string()),
            ("taxe".to_string(), "TAXE TRANSACTIONS FINANCIERES - QXA".to_string()),
        ]);
    }

    // ── apply_sector_to_market ─────────────────────────────────────

    #[test]
    fn apply_sector_writes_to_market_ticker() {
        let mut rs = json!({
            "market": {
                "AAPL": { "prix_actuel": 150.0, "pe_ratio": 28.0 }
            }
        });
        apply_sector_to_market(&mut rs, "AAPL", "tech");
        assert_eq!(rs["market"]["AAPL"]["sector"], "tech");
        // Existing keys preserved (snapshot UI contract).
        assert_eq!(rs["market"]["AAPL"]["prix_actuel"], 150.0);
        assert_eq!(rs["market"]["AAPL"]["pe_ratio"], 28.0);
    }

    #[test]
    fn apply_sector_is_idempotent_on_repeat_call() {
        let mut rs = json!({
            "market": {
                "AAPL": { "prix_actuel": 150.0 }
            }
        });
        apply_sector_to_market(&mut rs, "AAPL", "tech");
        apply_sector_to_market(&mut rs, "AAPL", "tech");
        // Second call must be a no-op (no duplication, no panic).
        assert_eq!(rs["market"]["AAPL"]["sector"], "tech");
        // Object shape unchanged.
        let market_obj = rs["market"]["AAPL"].as_object().unwrap();
        assert_eq!(market_obj.len(), 2); // prix_actuel + sector
    }

    #[test]
    fn apply_sector_overwrites_stale_slug() {
        // A later enrichment call must update the slug — alfred-api may
        // re-classify a position after a cache refresh.
        let mut rs = json!({
            "market": {
                "AAPL": { "prix_actuel": 150.0, "sector": "consumer_discretionary" }
            }
        });
        apply_sector_to_market(&mut rs, "AAPL", "tech");
        assert_eq!(rs["market"]["AAPL"]["sector"], "tech");
    }

    #[test]
    fn apply_sector_skips_when_ticker_absent_from_market() {
        // Ticker not in market → graceful no-op (no panic). Sector will be
        // re-persisted on the next enrichment cycle once market data lands.
        let mut rs = json!({
            "market": {
                "AAPL": { "prix_actuel": 150.0 }
            }
        });
        apply_sector_to_market(&mut rs, "GOOG", "tech");
        assert!(rs["market"].get("GOOG").is_none(),
            "absent ticker must not be auto-created (sector requires market data)");
        // Original entry untouched.
        assert!(rs["market"]["AAPL"].get("sector").is_none());
    }

    #[test]
    fn apply_sector_skips_when_market_missing() {
        let mut rs = json!({ "portfolio": {} });
        apply_sector_to_market(&mut rs, "AAPL", "tech");
        assert!(rs.get("market").is_none(), "must not create market obj");
    }

    #[test]
    fn apply_sector_skips_on_empty_inputs() {
        let mut rs = json!({ "market": { "AAPL": { "prix_actuel": 150.0 } } });
        apply_sector_to_market(&mut rs, "", "tech");
        apply_sector_to_market(&mut rs, "AAPL", "");
        // Neither call mutated state.
        assert!(rs["market"]["AAPL"].get("sector").is_none());
    }

    // ── enrich_recommendations_with_sector ─────────────────────────

    #[test]
    fn enrich_recommendations_backfills_sector_from_market() {
        let mut recos = json!([
            { "ticker": "AAPL", "signal": "ACHAT" },
            { "ticker": "TTE",  "signal": "VENTE" },
            { "ticker": "UNKNOWN", "signal": "HOLD" }
        ]);
        let market = json!({
            "AAPL": { "sector": "tech" },
            "TTE":  { "sector": "energy" }
            // UNKNOWN absent → reco passes through without sector
        });
        let count = enrich_recommendations_with_sector(&mut recos, &market);
        assert_eq!(count, 2, "two recos must be enriched");
        let arr = recos.as_array().unwrap();
        assert_eq!(arr[0]["sector"], "tech");
        assert_eq!(arr[1]["sector"], "energy");
        assert!(arr[2].get("sector").is_none(),
            "reco without market entry stays sectorless");
    }

    #[test]
    fn enrich_recommendations_preserves_existing_sector() {
        // If the LLM did populate sector (rare but possible), don't clobber.
        let mut recos = json!([
            { "ticker": "AAPL", "signal": "ACHAT", "sector": "llm_picked" }
        ]);
        let market = json!({
            "AAPL": { "sector": "tech" }
        });
        let count = enrich_recommendations_with_sector(&mut recos, &market);
        assert_eq!(count, 0, "existing sector preserved → no enrichment");
        assert_eq!(recos[0]["sector"], "llm_picked");
    }

    #[test]
    fn enrich_recommendations_uppercases_ticker_lookup() {
        // Recos sometimes carry lowercase tickers — market keys are uppercase.
        let mut recos = json!([
            { "ticker": "aapl", "signal": "ACHAT" }
        ]);
        let market = json!({
            "AAPL": { "sector": "tech" }
        });
        let count = enrich_recommendations_with_sector(&mut recos, &market);
        assert_eq!(count, 1);
        assert_eq!(recos[0]["sector"], "tech");
    }

    #[test]
    fn enrich_recommendations_handles_empty_inputs() {
        let mut empty_recos = json!([]);
        let market = json!({ "AAPL": { "sector": "tech" } });
        assert_eq!(enrich_recommendations_with_sector(&mut empty_recos, &market), 0);

        let mut recos = json!([{ "ticker": "AAPL" }]);
        let no_market = json!(null);
        assert_eq!(enrich_recommendations_with_sector(&mut recos, &no_market), 0);
        assert!(recos[0].get("sector").is_none());

        let mut not_array = json!({});
        assert_eq!(enrich_recommendations_with_sector(&mut not_array, &market), 0);
    }

    #[test]
    fn enrich_recommendations_skips_recos_without_ticker() {
        let mut recos = json!([
            { "signal": "ACHAT" },           // no ticker
            { "ticker": "", "signal": "X" }, // empty ticker
            { "ticker": "AAPL" }
        ]);
        let market = json!({ "AAPL": { "sector": "tech" } });
        let count = enrich_recommendations_with_sector(&mut recos, &market);
        assert_eq!(count, 1);
        let arr = recos.as_array().unwrap();
        assert!(arr[0].get("sector").is_none());
        assert!(arr[1].get("sector").is_none());
        assert_eq!(arr[2]["sector"], "tech");
    }

    #[test]
    fn enrich_recommendations_skips_when_market_sector_empty() {
        // market entry exists but sector is empty → reco stays sectorless.
        let mut recos = json!([{ "ticker": "AAPL" }]);
        let market = json!({ "AAPL": { "sector": "" } });
        let count = enrich_recommendations_with_sector(&mut recos, &market);
        assert_eq!(count, 0);
        assert!(recos[0].get("sector").is_none());
    }

    // ── P1-61 — classify_recommendation_issues (target_weight_pct rules) ──

    /// Build a baseline-valid reco — all required fields populated so the
    /// only thing under test is the target_weight_pct branch.
    fn baseline_valid_rec() -> Value {
        json!({
            "line_id": "position:aapl",
            "ticker": "AAPL",
            "signal": "ACHAT",
            "conviction": "moderee",
            "synthese": "Une synthese suffisamment longue pour passer la validation de 80 caracteres minimum sans probleme.",
            "analyse_technique": "tech",
            "analyse_fondamentale": "fund",
            "analyse_sentiment": "sent",
            "raisons_principales": ["a", "b"],
            "action_recommandee": "Acheter 3 titres",
            "deep_news_summary": "news",
        })
    }

    #[test]
    fn validator_accepts_null_target_weight_pct() {
        // null target → no hard issues, no target-related warnings.
        let mut rec = baseline_valid_rec();
        rec["target_weight_pct"] = Value::Null;
        let (hard, soft) = classify_recommendation_issues(&rec);
        assert!(hard.is_empty(), "null target must not produce hard issues: {:?}", hard);
        assert!(!soft.contains(&"target_weight_too_high".to_string()));
        assert!(!soft.contains(&"invalid_target_weight_pct".to_string()));
    }

    #[test]
    fn validator_accepts_absent_target_weight_pct() {
        // Absent key (LLM omitted it entirely) → also accepted, no warnings.
        let rec = baseline_valid_rec();
        assert!(rec.get("target_weight_pct").is_none(), "fixture sanity");
        let (hard, soft) = classify_recommendation_issues(&rec);
        assert!(hard.is_empty(), "absent target must not produce hard issues: {:?}", hard);
        assert!(!soft.contains(&"target_weight_too_high".to_string()));
    }

    #[test]
    fn validator_rejects_out_of_range_target_weight_pct() {
        // Negative → hard issue.
        let mut rec = baseline_valid_rec();
        rec["target_weight_pct"] = json!(-2.0);
        let (hard, _) = classify_recommendation_issues(&rec);
        assert!(hard.contains(&"invalid_target_weight_pct".to_string()),
            "negative target must hard-fail; got: {:?}", hard);

        // > 100 → hard issue.
        let mut rec = baseline_valid_rec();
        rec["target_weight_pct"] = json!(150.0);
        let (hard, _) = classify_recommendation_issues(&rec);
        assert!(hard.contains(&"invalid_target_weight_pct".to_string()),
            "> 100 target must hard-fail; got: {:?}", hard);

        // Non-numeric (string) → hard issue.
        let mut rec = baseline_valid_rec();
        rec["target_weight_pct"] = json!("forty");
        let (hard, _) = classify_recommendation_issues(&rec);
        assert!(hard.contains(&"invalid_target_weight_pct".to_string()),
            "non-numeric target must hard-fail; got: {:?}", hard);
    }

    #[test]
    fn validator_emits_soft_issue_when_target_weight_above_30() {
        // 35.0 → soft warning, no hard issue (LLM may justify in synthese).
        let mut rec = baseline_valid_rec();
        rec["target_weight_pct"] = json!(35.0);
        let (hard, soft) = classify_recommendation_issues(&rec);
        assert!(hard.is_empty(), "above-30 target must NOT hard-fail; got: {:?}", hard);
        assert!(soft.contains(&"target_weight_too_high".to_string()),
            "above-30 target must emit soft warning; got: {:?}", soft);
    }

    #[test]
    fn validator_accepts_in_range_target_weight_pct() {
        // Sane in-range values (0, mid, 30) accepted without any target warning.
        for &value in &[0.0_f64, 8.0, 15.5, 30.0] {
            let mut rec = baseline_valid_rec();
            rec["target_weight_pct"] = json!(value);
            let (hard, soft) = classify_recommendation_issues(&rec);
            assert!(hard.is_empty(), "in-range {value} must not hard-fail; got: {:?}", hard);
            assert!(!soft.contains(&"target_weight_too_high".to_string()),
                "in-range {value} must not warn; got: {:?}", soft);
        }
    }

    #[test]
    fn validator_target_weight_at_100_is_accepted() {
        // Boundary: exactly 100 is in-range; emits the >30 soft warning.
        let mut rec = baseline_valid_rec();
        rec["target_weight_pct"] = json!(100.0);
        let (hard, soft) = classify_recommendation_issues(&rec);
        assert!(hard.is_empty(), "100 must be in-range; got: {:?}", hard);
        assert!(soft.contains(&"target_weight_too_high".to_string()),
            "100 must emit soft warning; got: {:?}", soft);
    }

    // ── P1-61 — enrich_recommendations_with_weight ──

    #[test]
    fn attach_weight_fields_computes_current_and_delta() {
        // Portfolio total = 100 000 ; AAPL = 8 000 → current = 8.0 %
        // Target 12 → delta = +4.0
        let mut recos = json!([
            { "ticker": "AAPL", "signal": "ACHAT", "target_weight_pct": 12.0 }
        ]);
        let positions = vec![
            json!({ "ticker": "AAPL", "valeur_actuelle": 8000.0 }),
            json!({ "ticker": "MSFT", "valeur_actuelle": 12000.0 }),
            json!({ "ticker": "GOOG", "valeur_actuelle": 80000.0 }),
        ];
        let count = enrich_recommendations_with_weight(&mut recos, &positions);
        assert_eq!(count, 1);
        let arr = recos.as_array().unwrap();
        assert_eq!(arr[0]["current_weight_pct"].as_f64(), Some(8.0));
        assert_eq!(arr[0]["weight_delta_pct"].as_f64(), Some(4.0));
        // Target is unmutated.
        assert_eq!(arr[0]["target_weight_pct"].as_f64(), Some(12.0));
    }

    /// A CSV foreign holding left unpriced (USD quote not converted) has no
    /// weight — never « 0 % » — and the other weights exclude it.
    #[test]
    fn attach_weight_fields_leaves_unconverted_foreign_line_without_weight() {
        let mut recos = json!([
            { "ticker": "USX", "signal": "CONSERVER", "target_weight_pct": 5.0 },
            { "ticker": "AAPL", "signal": "CONSERVER" }
        ]);
        let mut usx = json!({ "ticker": "USX", "valeur_actuelle": 0.0, "quantite": 10.0 });
        usx[crate::native_collection_helpers::UNCONVERTED_QUOTE_FIELD] = json!("USD");
        let positions = vec![json!({ "ticker": "AAPL", "valeur_actuelle": 8000.0 }), usx];
        assert_eq!(enrich_recommendations_with_weight(&mut recos, &positions), 1);
        let arr = recos.as_array().unwrap();
        assert!(arr[0].get("current_weight_pct").is_none(), "{}", arr[0]);
        assert!(arr[0].get("weight_delta_pct").is_none(), "{}", arr[0]);
        assert_eq!(arr[1]["current_weight_pct"].as_f64(), Some(100.0));
    }

    #[test]
    fn attach_weight_fields_handles_watchlist_zero_current() {
        // Reco for a watchlist ticker (no matching position) → current = 0,
        // delta = target (positive only — we never go negative on a fresh entry).
        let mut recos = json!([
            { "ticker": "NVDA", "signal": "ACHAT", "target_weight_pct": 5.0 }
        ]);
        let positions = vec![
            json!({ "ticker": "AAPL", "valeur_actuelle": 8000.0 }),
        ];
        let count = enrich_recommendations_with_weight(&mut recos, &positions);
        assert_eq!(count, 1);
        let arr = recos.as_array().unwrap();
        assert_eq!(arr[0]["current_weight_pct"].as_f64(), Some(0.0));
        assert_eq!(arr[0]["weight_delta_pct"].as_f64(), Some(5.0));
    }

    #[test]
    fn attach_weight_fields_handles_null_target() {
        // Reco with null target_weight_pct (CONSERVER / SURVEILLANCE) →
        // current is still attached, delta is OMITTED.
        let mut recos = json!([
            { "ticker": "AAPL", "signal": "CONSERVER", "target_weight_pct": null }
        ]);
        let positions = vec![
            json!({ "ticker": "AAPL", "valeur_actuelle": 5000.0 }),
            json!({ "ticker": "MSFT", "valeur_actuelle": 5000.0 }),
        ];
        let count = enrich_recommendations_with_weight(&mut recos, &positions);
        assert_eq!(count, 1);
        let arr = recos.as_array().unwrap();
        assert_eq!(arr[0]["current_weight_pct"].as_f64(), Some(50.0));
        assert!(arr[0].get("weight_delta_pct").is_none(),
            "delta must be absent when target is null");
    }

    #[test]
    fn attach_weight_fields_handles_missing_target_key() {
        // Reco with target_weight_pct entirely absent (e.g. legacy LLM that
        // never learned the field) — should NOT crash, just attach current
        // and skip delta.
        let mut recos = json!([
            { "ticker": "AAPL", "signal": "CONSERVER" }
        ]);
        let positions = vec![
            json!({ "ticker": "AAPL", "valeur_actuelle": 1000.0 }),
            json!({ "ticker": "MSFT", "valeur_actuelle": 1000.0 }),
        ];
        let count = enrich_recommendations_with_weight(&mut recos, &positions);
        assert_eq!(count, 1);
        let arr = recos.as_array().unwrap();
        assert_eq!(arr[0]["current_weight_pct"].as_f64(), Some(50.0));
        assert!(arr[0].get("weight_delta_pct").is_none());
    }

    #[test]
    fn attach_weight_fields_handles_empty_portfolio() {
        // No positions → total = 0 → current = 0.0 (no division-by-zero panic).
        // delta = target (since current is 0).
        let mut recos = json!([
            { "ticker": "AAPL", "signal": "ACHAT", "target_weight_pct": 10.0 }
        ]);
        let positions: Vec<Value> = vec![];
        let count = enrich_recommendations_with_weight(&mut recos, &positions);
        assert_eq!(count, 1);
        let arr = recos.as_array().unwrap();
        assert_eq!(arr[0]["current_weight_pct"].as_f64(), Some(0.0));
        assert_eq!(arr[0]["weight_delta_pct"].as_f64(), Some(10.0));
    }

    #[test]
    fn attach_weight_fields_ticker_case_insensitive() {
        // LLM may emit lowercase ticker; positions use uppercase. Match must succeed.
        let mut recos = json!([
            { "ticker": "aapl", "signal": "ACHAT", "target_weight_pct": 10.0 }
        ]);
        let positions = vec![
            json!({ "ticker": "AAPL", "valeur_actuelle": 4000.0 }),
            json!({ "ticker": "MSFT", "valeur_actuelle": 6000.0 }),
        ];
        let count = enrich_recommendations_with_weight(&mut recos, &positions);
        assert_eq!(count, 1);
        let arr = recos.as_array().unwrap();
        assert_eq!(arr[0]["current_weight_pct"].as_f64(), Some(40.0));
        assert_eq!(arr[0]["weight_delta_pct"].as_f64(), Some(-30.0));
    }

    #[test]
    fn attach_weight_fields_handles_empty_inputs() {
        let mut empty_recos = json!([]);
        let positions = vec![json!({ "ticker": "AAPL", "valeur_actuelle": 1000.0 })];
        assert_eq!(enrich_recommendations_with_weight(&mut empty_recos, &positions), 0);

        let mut not_array = json!({ "foo": "bar" });
        assert_eq!(enrich_recommendations_with_weight(&mut not_array, &positions), 0);
    }

    // ── P1-61 — schema parity across the 3 line-analysis prompt builders ──

    /// BINDING `product_llm_mode_parity_2026_04`: the verbatim schema line
    /// for `target_weight_pct` must appear identically in all 3 line builders.
    /// Pinned via a single source-of-truth constant in `llm_prompts.rs`.
    #[test]
    fn recommandation_schema_parity_across_three_line_builders() {
        use crate::llm_prompts::TARGET_WEIGHT_PCT_SCHEMA_LINE;

        // build_line_analysis_prompt (codex MCP).
        let line_context = json!({
            "ticker": "AAPL",
            "type": "position",
            "row": { "nom": "Apple", "quantite": 10.0, "prix_revient": 100.0, "valeur_actuelle": 1500.0 },
            "market": {},
            "news": [],
            "shared_insights": null,
            "line_memory": null,
            "technical_snapshot": null,
            "sector_cot": null,
            "activity": [],
        });
        let run_state = json!({
            "portfolio": { "valeur_totale": 10000.0, "liquidites": 1000.0, "plus_value_totale": 100.0 },
            "run_id": "test-run",
        });
        let codex_prompt = crate::llm_prompts::build_line_analysis_prompt(
            &line_context, &run_state, None, None,
        );

        // build_native_line_prompt (native).
        let native_line_data = json!({
            "position": {},
            "market_data": {},
            "news": [],
            "shared_insights": null,
            "quality": {},
            "line_memory": null,
            "technical_snapshot": null,
            "sector_cot": {},
            "activity": [],
        });
        let native_prompt = crate::native_mcp_analysis::build_native_line_prompt(
            "test-run", "AAPL", "Apple", "position", &native_line_data,
        );

        // build_repair_prompt (all modes — repair pass).
        let repair_ctx = json!({
            "validation_issues": ["synthese_too_short"],
            "recommendation_to_fix": { "signal": "ACHAT" },
        });
        let repair_prompt = crate::llm_prompts::build_repair_prompt(
            &line_context, &run_state, None, &repair_ctx, None,
        );

        // Verbatim byte-equality assertion — the constant text must show up
        // unchanged in all 3 prompts. A render-time mutation (e.g. someone
        // re-wraps it) would break this guard.
        for (name, prompt) in [
            ("build_line_analysis_prompt", &codex_prompt),
            ("build_native_line_prompt", &native_prompt),
            ("build_repair_prompt", &repair_prompt),
        ] {
            assert!(
                prompt.contains(TARGET_WEIGHT_PCT_SCHEMA_LINE),
                "{name} is missing the verbatim target_weight_pct schema line.\n\
                 Expected: {TARGET_WEIGHT_PCT_SCHEMA_LINE}\n\
                 Got prompt prefix: {}",
                &prompt.chars().take(200).collect::<String>(),
            );
        }
    }
}

