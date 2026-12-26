//! Per-line provenance — which data blocks the model actually received for a
//! recommendation (and in which state), plus the web searches the model ran
//! while analysing that line.
//!
//! Single source of truth for the desktop UI's provenance language
//! (« Données Alfred » pictograms, « N sources trouvées par l'IA sur le web »).
//! The UI renders what is recorded here and never recomputes a guess.
//!
//! ## Recording
//! Events are appended to `runtime-state/{run_id}_line_provenance.jsonl`. The
//! file is shared by two processes (codex runs the MCP tools in a subprocess,
//! web-search notifications arrive in the main process), so it is append-only
//! JSONL — each line is one self-contained event:
//! - `{"kind":"received", "ticker", "at", "blocks"}` — written by
//!   `mcp_server::tool_get_line_data`, the single funnel through which both
//!   engines (codex MCP tool call, native `dispatch_tool_direct`) hand a line's
//!   data to the model. `blocks` is that call's `collection_quality`.
//! - `{"kind":"web_search", "tickers", "at", "search"}` — written from the
//!   engines' progress callbacks when a `web_search:` label goes by. `tickers`
//!   is the set of lines the emitting LLM call was analysing: exactly one line
//!   for native, the batch for codex (attributed at fold time to the line whose
//!   data the model loaded last).
//!
//! ## Gating and attaching
//! `mcp_server::tool_validate_recommendation` folds the sidecar for the
//! recommendation's line (`line`) BEFORE anything else: a line whose data the
//! model never received in this run (`context_loaded == false`) is refused —
//! a recommendation is never stored from web search alone (codex run of 2026-12-26).
//! Accepted, the folded result is stored under `line_provenance` (`attach`)
//! and travels with the recommendation (sidecar → `pending_recommandations` →
//! `composed_payload`). The field is server-authoritative: any model-supplied
//! value is overwritten.

use serde_json::{json, Map, Value};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Progress-label prefix carrying one web-search observation as JSON.
/// Classified as telemetry by `llm_backend::is_telemetry_label`, so it is never
/// shown to the user as a progress message.
pub const WEB_SEARCH_LABEL_PREFIX: &str = "web_search:";

/// Schema version of the `line_provenance` object stored on recommendations.
pub const SCHEMA_VERSION: u64 = 1;

/// Recommendation field holding the folded provenance.
pub const RECOMMENDATION_FIELD: &str = "line_provenance";

/// Block keys of `line_provenance.blocks`, in display order. The first five are
/// the per-line coverage pictograms; `insights` and `sector` are shown in the
/// line detail only. Mirrored by `src/desktop-shell/line-provenance-model.js`
/// (contract test: `test/fixtures/line-provenance-contract.json`).
pub const BLOCK_KEYS: [&str; 7] = [
    "price",
    "fundamentals",
    "technical",
    "news",
    "memory",
    "insights",
    "sector",
];

/// Max sources / queries kept per line (keeps run_state small).
const MAX_WEB_ITEMS: usize = 12;

/// File name of the provenance sidecar of a run (also used by run cleanup).
pub fn sidecar_file_name(run_id: &str) -> String {
    format!("{run_id}_line_provenance.jsonl")
}

fn sidecar_path(data_dir: &Path, run_id: &str) -> PathBuf {
    data_dir.join("runtime-state").join(sidecar_file_name(run_id))
}

fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn append_event(data_dir: &Path, run_id: &str, event: &Value) {
    if run_id.trim().is_empty() {
        return;
    }
    let path = sidecar_path(data_dir, run_id);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    match fs::OpenOptions::new().create(true).append(true).open(&path) {
        Ok(mut file) => {
            let line = serde_json::to_string(event).unwrap_or_default();
            if let Err(err) = writeln!(file, "{line}") {
                crate::debug_log(&format!("[line-provenance] append failed for {run_id}: {err}"));
            }
        }
        Err(err) => crate::debug_log(&format!("[line-provenance] open failed for {run_id}: {err}")),
    }
}

fn read_events(data_dir: &Path, run_id: &str) -> Vec<Value> {
    fs::read_to_string(sidecar_path(data_dir, run_id))
        .map(|raw| {
            raw.lines()
                .filter_map(|line| serde_json::from_str::<Value>(line.trim()).ok())
                .collect()
        })
        .unwrap_or_default()
}

fn text(v: Option<&Value>) -> String {
    v.and_then(|v| v.as_str()).map(|s| s.trim().to_string()).unwrap_or_default()
}

fn opt_text(v: Option<&Value>) -> Value {
    let s = text(v);
    if s.is_empty() {
        Value::Null
    } else {
        Value::String(s)
    }
}

// ── Received data blocks ─────────────────────────────────────────────────────

/// Record the data blocks handed to the model for `ticker`. `collection_quality`
/// is the per-block envelope built by `mcp_server::build_collection_quality`.
pub fn record_received(data_dir: &Path, run_id: &str, ticker: &str, collection_quality: &Value) {
    let ticker = ticker.trim().to_ascii_uppercase();
    if ticker.is_empty() {
        return;
    }
    append_event(
        data_dir,
        run_id,
        &json!({
            "kind": "received",
            "ticker": ticker,
            "at": now_iso(),
            "blocks": blocks_from_collection_quality(collection_quality),
        }),
    );
}

/// `fresh` → ok, `stale`/`degraded` → partial, anything else → absent.
fn state_from_quality(quality: &str) -> &'static str {
    match quality {
        "fresh" => "ok",
        "stale" | "degraded" => "partial",
        _ => "absent",
    }
}

/// Map the `collection_quality` envelope onto the provenance block keys.
fn blocks_from_collection_quality(cq: &Value) -> Value {
    let pairs: [(&str, &str); 7] = [
        ("price", "spot"),
        ("fundamentals", "fundamentals"),
        ("technical", "technical"),
        ("news", "news"),
        ("memory", "memory"),
        ("insights", "insights"),
        ("sector", "sector_cot"),
    ];
    let mut blocks = Map::new();
    for (key, source_key) in pairs {
        let src = cq.get(source_key).cloned().unwrap_or(Value::Null);
        let mut block = Map::new();
        block.insert("state".into(), json!(state_from_quality(&text(src.get("quality")))));
        block.insert("source".into(), opt_text(src.get("source")));
        block.insert("as_of".into(), opt_text(src.get("as_of")));
        for extra in ["count", "samples"] {
            if let Some(n) = src.get(extra).and_then(|v| v.as_u64()) {
                block.insert(extra.into(), json!(n));
            }
        }
        blocks.insert(key.into(), Value::Object(block));
    }
    Value::Object(blocks)
}

/// Blocks of a line whose data was never loaded by the model: all absent.
fn absent_blocks() -> Value {
    let mut blocks = Map::new();
    for key in BLOCK_KEYS {
        blocks.insert(key.into(), json!({ "state": "absent", "source": null, "as_of": null }));
    }
    Value::Object(blocks)
}

// ── Web searches ─────────────────────────────────────────────────────────────

/// One web-search observation: a query the model ran, or a page/source it used.
fn search_label(kind: &str, query: &str, url: &str, title: &str) -> Option<String> {
    if query.is_empty() && url.is_empty() {
        return None;
    }
    let payload = json!({
        "kind": kind,
        "query": if query.is_empty() { Value::Null } else { json!(query) },
        "url": if url.is_empty() { Value::Null } else { json!(url) },
        "title": if title.is_empty() { Value::Null } else { json!(title) },
    });
    Some(format!("{WEB_SEARCH_LABEL_PREFIX}{payload}"))
}

/// Codex app-server `item/completed` notification → web-search label.
/// A `webSearch` item carries the query and, for page opens, the URL in its
/// `action` (codex does not report result titles).
pub fn codex_web_search_label(params: &Value) -> Option<String> {
    let item = params.get("item")?;
    if item.get("type").and_then(|v| v.as_str()) != Some("webSearch") {
        return None;
    }
    let action = item.get("action").cloned().unwrap_or(Value::Null);
    let query = {
        let q = text(item.get("query"));
        if q.is_empty() { text(action.get("query")) } else { q }
    };
    let url = text(action.get("url"));
    let kind = if url.is_empty() { "search" } else { "source" };
    search_label(kind, &query, &url, "")
}

/// Native Responses-API output items → web-search labels: one per
/// `web_search_call` (its query, plus each listed source) and one per
/// `url_citation` annotation of the final message (URL + title).
pub fn native_web_search_labels(output_items: &[Value]) -> Vec<String> {
    let mut labels = Vec::new();
    for item in output_items {
        match item.get("type").and_then(|v| v.as_str()).unwrap_or_default() {
            "web_search_call" => {
                let action = item.get("action").cloned().unwrap_or(Value::Null);
                let query = text(action.get("query"));
                let url = text(action.get("url"));
                if url.is_empty() {
                    labels.extend(search_label("search", &query, "", ""));
                } else {
                    labels.extend(search_label("source", &query, &url, ""));
                }
                for source in action.get("sources").and_then(|v| v.as_array()).into_iter().flatten() {
                    labels.extend(search_label("source", "", &text(source.get("url")), &text(source.get("title"))));
                }
            }
            "message" => {
                let parts = item.get("content").and_then(|v| v.as_array()).into_iter().flatten();
                for part in parts {
                    let annotations = part.get("annotations").and_then(|v| v.as_array()).into_iter().flatten();
                    for ann in annotations {
                        if ann.get("type").and_then(|v| v.as_str()) == Some("url_citation") {
                            labels.extend(search_label("source", "", &text(ann.get("url")), &text(ann.get("title"))));
                        }
                    }
                }
            }
            _ => {}
        }
    }
    labels
}

/// If `label` is a web-search label, record it for the lines the emitting LLM
/// call was analysing (`tickers`) and return `true` (label consumed).
pub fn record_web_search_label(data_dir: &Path, run_id: &str, tickers: &[String], label: &str) -> bool {
    let Some(raw) = label.strip_prefix(WEB_SEARCH_LABEL_PREFIX) else {
        return false;
    };
    let Ok(search) = serde_json::from_str::<Value>(raw) else {
        return true;
    };
    let tickers: Vec<String> = tickers
        .iter()
        .map(|t| t.trim().to_ascii_uppercase())
        .filter(|t| !t.is_empty())
        .collect();
    if tickers.is_empty() {
        return true;
    }
    append_event(
        data_dir,
        run_id,
        &json!({ "kind": "web_search", "tickers": tickers, "at": now_iso(), "search": search }),
    );
    true
}

// ── Folding ──────────────────────────────────────────────────────────────────

fn event_ticker(event: &Value) -> String {
    text(event.get("ticker")).to_ascii_uppercase()
}

/// Fold the sidecar events into the `line_provenance` object of `ticker`.
/// The latest `received` event wins (re-analysis, batch retry). A web search
/// belongs to `ticker` when it is the only candidate, or — for a codex batch —
/// when `ticker` is the candidate whose data the model loaded last before it.
pub fn fold(events: &[Value], ticker: &str) -> Value {
    let ticker = ticker.trim().to_ascii_uppercase();
    let mut received: Option<&Value> = None;
    let mut queries: Vec<String> = Vec::new();
    let mut sources: Vec<Value> = Vec::new();
    let mut search_count = 0u64;
    // Line most recently loaded by the model, per candidate set: the last
    // `received` event seen so far (file order = append order).
    let mut last_loaded: Option<String> = None;

    for event in events {
        match event.get("kind").and_then(|v| v.as_str()).unwrap_or_default() {
            "received" => {
                let t = event_ticker(event);
                if t == ticker {
                    received = Some(event);
                }
                last_loaded = Some(t);
            }
            "web_search" => {
                let candidates: Vec<String> = event
                    .get("tickers")
                    .and_then(|v| v.as_array())
                    .into_iter()
                    .flatten()
                    .filter_map(|v| v.as_str())
                    .map(|s| s.to_ascii_uppercase())
                    .collect();
                if !candidates.contains(&ticker) {
                    continue;
                }
                let owner = if candidates.len() == 1 {
                    Some(ticker.clone())
                } else {
                    last_loaded.clone().filter(|t| candidates.contains(t))
                };
                if owner.as_deref() != Some(ticker.as_str()) {
                    continue;
                }
                let search = event.get("search").cloned().unwrap_or(Value::Null);
                let query = text(search.get("query"));
                let url = text(search.get("url"));
                if text(search.get("kind")) == "search" {
                    search_count += 1;
                }
                if !query.is_empty() && !queries.contains(&query) && queries.len() < MAX_WEB_ITEMS {
                    queries.push(query);
                }
                let known = sources.iter().any(|s| text(s.get("url")) == url);
                if !url.is_empty() && !known && sources.len() < MAX_WEB_ITEMS {
                    sources.push(json!({ "url": url, "title": opt_text(search.get("title")) }));
                }
            }
            _ => {}
        }
    }

    let (context_loaded, received_at, blocks) = match received {
        Some(event) => (
            true,
            event.get("at").cloned().unwrap_or(Value::Null),
            event.get("blocks").cloned().unwrap_or_else(absent_blocks),
        ),
        None => (false, Value::Null, absent_blocks()),
    };
    json!({
        "version": SCHEMA_VERSION,
        "context_loaded": context_loaded,
        "received_at": received_at,
        "blocks": blocks,
        "web_searches": {
            "count": search_count,
            "queries": queries,
            "sources": sources,
        },
    })
}

/// The line a recommendation is for: the ticker of its `line_id` — the key
/// `tool_get_line_data` records `received` under — else its `ticker` field.
pub fn recommendation_ticker(rec: &Value) -> String {
    let line_id = text(rec.get("line_id"));
    let from_line_id = line_id.rsplit(':').next().unwrap_or_default().trim();
    let ticker = if from_line_id.is_empty() { text(rec.get("ticker")) } else { from_line_id.to_string() };
    ticker.to_ascii_uppercase()
}

/// Folded provenance of `ticker`'s line in `run_id`.
pub fn line(data_dir: &Path, run_id: &str, ticker: &str) -> Value {
    fold(&read_events(data_dir, run_id), ticker)
}

/// Whether the folded provenance records the model receiving the line's data.
/// `mcp_server::tool_validate_recommendation` refuses a recommendation whose
/// line is not loaded, so a stored recommendation never carries `false`.
pub fn context_loaded(provenance: &Value) -> bool {
    provenance.get("context_loaded").and_then(|v| v.as_bool()).unwrap_or(false)
}

/// Store `provenance` (from [`line`]) on the recommendation under
/// `line_provenance` (server-authoritative: overwrites any model output).
pub fn attach(rec: &mut Value, provenance: Value) {
    if let Some(obj) = rec.as_object_mut() {
        obj.insert(RECOMMENDATION_FIELD.to_string(), provenance);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cq(spot: &str, fundamentals: &str, technical: &str, news: &str, memory: &str) -> Value {
        json!({
            "spot": { "source": "boursorama", "as_of": "2026-12-21T09:38:00Z", "quality": spot },
            "fundamentals": { "source": "boursorama", "as_of": "2026-12-21T09:38:00Z", "quality": fundamentals },
            "technical": { "source": "yahoo:daily", "as_of": "2026-12-21T09:38:00Z", "quality": technical, "samples": 250 },
            "news": { "source": "searxng", "as_of": "2026-12-21T09:38:00Z", "quality": news, "count": 4 },
            "sector_cot": { "source": "cached", "as_of": "2026-12-21T09:38:00Z", "quality": "degraded" },
            "insights": { "source": "shared", "as_of": "2026-12-21T09:38:00Z", "quality": "unavailable" },
            "memory": { "source": "local", "as_of": "2026-12-21T09:38:00Z", "quality": memory },
        })
    }

    fn received(ticker: &str, blocks: Value) -> Value {
        json!({ "kind": "received", "ticker": ticker, "at": "t", "blocks": blocks_from_collection_quality(&blocks) })
    }

    fn search(tickers: &[&str], label: &str) -> Value {
        let raw = label.strip_prefix(WEB_SEARCH_LABEL_PREFIX).unwrap();
        json!({ "kind": "web_search", "tickers": tickers, "at": "t", "search": serde_json::from_str::<Value>(raw).unwrap() })
    }

    #[test]
    fn quality_maps_to_three_states() {
        assert_eq!(state_from_quality("fresh"), "ok");
        assert_eq!(state_from_quality("degraded"), "partial");
        assert_eq!(state_from_quality("stale"), "partial");
        assert_eq!(state_from_quality("unavailable"), "absent");
        assert_eq!(state_from_quality(""), "absent");
    }

    #[test]
    fn blocks_cover_every_key_with_state_source_and_extras() {
        let blocks = blocks_from_collection_quality(&cq("fresh", "degraded", "fresh", "fresh", "unavailable"));
        let obj = blocks.as_object().unwrap();
        assert_eq!(obj.keys().cloned().collect::<std::collections::BTreeSet<_>>(),
            BLOCK_KEYS.iter().map(|s| s.to_string()).collect());
        assert_eq!(blocks["price"]["state"], "ok");
        assert_eq!(blocks["fundamentals"]["state"], "partial");
        assert_eq!(blocks["memory"]["state"], "absent");
        assert_eq!(blocks["sector"]["state"], "partial");
        assert_eq!(blocks["technical"]["samples"], 250);
        assert_eq!(blocks["news"]["count"], 4);
        assert_eq!(blocks["news"]["source"], "searxng");
    }

    #[test]
    fn latest_received_event_wins_and_unloaded_line_is_all_absent() {
        let events = vec![
            received("AAA", cq("fresh", "unavailable", "fresh", "fresh", "fresh")),
            received("AAA", cq("fresh", "fresh", "fresh", "fresh", "fresh")),
        ];
        let p = fold(&events, "aaa");
        assert_eq!(p["context_loaded"], true);
        assert_eq!(p["blocks"]["fundamentals"]["state"], "ok");

        let none = fold(&events, "BBB");
        assert_eq!(none["context_loaded"], false);
        for key in BLOCK_KEYS {
            assert_eq!(none["blocks"][key]["state"], "absent", "{key}");
        }
        assert_eq!(none["web_searches"]["count"], 0);
    }

    #[test]
    fn native_searches_belong_to_their_single_line() {
        let items = vec![
            json!({ "type": "web_search_call", "status": "completed", "action": { "type": "search", "query": "Exemple SA commandes" } }),
            json!({ "type": "message", "content": [{ "type": "output_text", "text": "{}", "annotations": [
                { "type": "url_citation", "url": "https://example.org/aaa", "title": "Exemple SA : rachats" },
                { "type": "url_citation", "url": "https://example.org/aaa", "title": "Exemple SA : rachats" }
            ] }] }),
        ];
        let labels = native_web_search_labels(&items);
        assert_eq!(labels.len(), 3);
        let events: Vec<Value> = labels.iter().map(|l| search(&["AAA"], l)).collect();
        let p = fold(&events, "AAA");
        assert_eq!(p["web_searches"]["count"], 1);
        assert_eq!(p["web_searches"]["queries"], json!(["Exemple SA commandes"]));
        assert_eq!(p["web_searches"]["sources"], json!([{ "url": "https://example.org/aaa", "title": "Exemple SA : rachats" }]));
    }

    #[test]
    fn codex_batch_searches_go_to_the_line_loaded_last() {
        let aaa = codex_web_search_label(&json!({ "item": { "type": "webSearch", "id": "w1", "query": "Exemple SA" } })).unwrap();
        let bbb = codex_web_search_label(&json!({ "item": { "type": "webSearch", "id": "w2", "query": "",
            "action": { "type": "openPage", "url": "https://example.org/bbb" } } })).unwrap();
        let batch = ["AAA", "BBB"];
        let events = vec![
            received("AAA", cq("fresh", "fresh", "fresh", "fresh", "fresh")),
            search(&batch, &aaa),
            received("BBB", cq("fresh", "fresh", "fresh", "fresh", "fresh")),
            search(&batch, &bbb),
        ];
        let p_aaa = fold(&events, "AAA");
        assert_eq!(p_aaa["web_searches"]["count"], 1);
        assert_eq!(p_aaa["web_searches"]["sources"], json!([]));
        let p_bbb = fold(&events, "BBB");
        assert_eq!(p_bbb["web_searches"]["count"], 0);
        assert_eq!(p_bbb["web_searches"]["sources"], json!([{ "url": "https://example.org/bbb", "title": null }]));
    }

    #[test]
    fn non_web_search_items_and_labels_are_ignored() {
        assert!(codex_web_search_label(&json!({ "item": { "type": "reasoning" } })).is_none());
        assert!(codex_web_search_label(&json!({ "item": { "type": "webSearch", "query": "" } })).is_none());
        let dir = tempfile::tempdir().unwrap();
        assert!(!record_web_search_label(dir.path(), "r1", &["AAA".into()], "tokens:1:1:0::codex-oauth:m"));
        assert!(!sidecar_path(dir.path(), "r1").exists());
    }

    #[test]
    fn attach_records_and_overwrites_model_supplied_provenance() {
        let dir = tempfile::tempdir().unwrap();
        record_received(dir.path(), "run1", "aaa", &cq("fresh", "degraded", "fresh", "unavailable", "fresh"));
        let label = codex_web_search_label(&json!({ "item": { "type": "webSearch", "query": "Exemple SA" } })).unwrap();
        assert!(record_web_search_label(dir.path(), "run1", &["AAA".into()], &label));
        let mut rec = json!({ "line_id": "position:AAA", "ticker": "AAA", "line_provenance": "made up" });
        let provenance = line(dir.path(), "run1", &recommendation_ticker(&rec));
        assert!(context_loaded(&provenance));
        attach(&mut rec, provenance);
        let p = &rec[RECOMMENDATION_FIELD];
        assert_eq!(p["version"], SCHEMA_VERSION);
        assert_eq!(p["blocks"]["fundamentals"]["state"], "partial");
        assert_eq!(p["blocks"]["news"]["state"], "absent");
        assert_eq!(p["web_searches"]["count"], 1);
        assert!(!context_loaded(&line(dir.path(), "run1", "BBB")), "a line never loaded is not");
    }

    /// The line identity is the `line_id` (what `get_line_data` records), not
    /// a model-written `ticker` that may carry an exchange suffix.
    #[test]
    fn recommendation_ticker_prefers_the_line_id() {
        assert_eq!(recommendation_ticker(&json!({ "line_id": "position:aaa", "ticker": "AAA.PA" })), "AAA");
        assert_eq!(recommendation_ticker(&json!({ "line_id": "watchlist:BBB" })), "BBB");
        assert_eq!(recommendation_ticker(&json!({ "ticker": "ccc" })), "CCC");
        assert_eq!(recommendation_ticker(&json!({ "line_id": "position:", "ticker": "ddd" })), "DDD");
        assert_eq!(recommendation_ticker(&json!({})), "");
    }

    /// Cross-language contract: the folded shape is pinned by a fixture that
    /// the JS normalizer test (`test/line-provenance-model.test.js`) consumes.
    #[test]
    fn folded_shape_matches_the_ui_contract_fixture() {
        let fixture_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../test/fixtures/line-provenance-contract.json");
        let fixture: Value = serde_json::from_str(&fs::read_to_string(fixture_path).unwrap()).unwrap();
        let label = native_web_search_labels(&[json!({ "type": "message", "content": [{ "type": "output_text",
            "annotations": [{ "type": "url_citation", "url": "https://example.org/a", "title": "A" }] }] }),
            json!({ "type": "web_search_call", "action": { "query": "q" } })]);
        let mut events = vec![received("AAA", cq("fresh", "degraded", "fresh", "fresh", "unavailable"))];
        events.extend(label.iter().map(|l| search(&["AAA"], l)));
        let mut folded = fold(&events, "AAA");
        folded["received_at"] = fixture["received_at"].clone();
        assert_eq!(folded, fixture, "update test/fixtures/line-provenance-contract.json and the JS normalizer together");
    }
}
