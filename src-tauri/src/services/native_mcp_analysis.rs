//! MCP-driven batch analysis — multi-line Codex turns with self-validation.
//!
//! Drop-in replacement for `NativeLineDispatchQueue`. Collection stays the same;
//! instead of dispatching each line to a separate Codex turn, collected lines
//! are batched and sent as multi-line turns where Codex uses MCP tools to
//! fetch data, analyze, and self-validate each recommendation.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;

use anyhow::Result;
use serde_json::{json, Value};

// ── Line Memory Cache (C-1 fix) ────────────────────────────────
// Same pattern as run_state_cache.rs: in-memory state, all writes go through
// cache, flushed to disk on demand. Eliminates concurrent file I/O entirely.

struct LineMemoryCache {
    store: Value,
    dirty: bool,
    loaded: bool,
}

static LINE_MEMORY_CACHE: std::sync::OnceLock<std::sync::Mutex<LineMemoryCache>> =
    std::sync::OnceLock::new();

fn lm_cache() -> &'static std::sync::Mutex<LineMemoryCache> {
    LINE_MEMORY_CACHE.get_or_init(|| {
        std::sync::Mutex::new(LineMemoryCache {
            store: json!({
                "by_ticker": {},
                "global_deep_news_banned_urls": [],
                "deep_news_rotation_cache": { "by_ticker": {} }
            }),
            dirty: false,
            loaded: false,
        })
    })
}

fn lm_default_store() -> Value {
    json!({
        "by_ticker": {},
        "global_deep_news_banned_urls": [],
        "deep_news_rotation_cache": { "by_ticker": {} }
    })
}

fn lm_path() -> std::path::PathBuf {
    crate::resolve_runtime_state_dir().join("line-memory.json")
}

/// The store as it is on disk — notes once written under a bare ticker folded
/// into their line (`user_memory::fold_bare_ticker_stubs`) — and whether that
/// changed it.
fn lm_read_disk(path: &std::path::Path) -> (Value, bool) {
    let mut store = std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .unwrap_or_else(lm_default_store);
    let healed = crate::user_memory::fold_bare_ticker_stubs(&mut store);
    (store, healed)
}

/// Fill the cache from disk unless it is already loaded.
fn lm_ensure_loaded(cache: &mut LineMemoryCache) {
    if cache.loaded {
        return;
    }
    (cache.store, cache.dirty) = lm_read_disk(&lm_path());
    cache.loaded = true;
}

/// The store on disk, bypassing the cache: for a long-lived reader in another
/// process (the chat's MCP server), whose cache would go stale.
pub(crate) fn line_memory_from_disk(path: &std::path::Path) -> Value {
    lm_read_disk(path).0
}

/// Read cached line-memory store. Falls back to disk if not yet loaded.
pub fn line_memory_read() -> Value {
    let mut guard = lm_cache().lock().unwrap_or_else(|p| p.into_inner());
    lm_ensure_loaded(&mut guard);
    guard.store.clone()
}

/// Mutate the cached line-memory store in memory. No disk I/O.
pub(crate) fn line_memory_patch<F>(mutator: F)
where
    F: FnOnce(&mut Value),
{
    let mut guard = lm_cache().lock().unwrap_or_else(|p| p.into_inner());
    lm_ensure_loaded(&mut guard);
    mutator(&mut guard.store);
    guard.dirty = true;
}

/// Test-only: clear the in-memory line-memory cache so the next access
/// reloads from the (possibly freshly seeded) disk path. Keeps unit tests
/// hermetic — without this, the singleton would bleed state across tests.
#[cfg(test)]
pub fn line_memory_reset_for_tests() {
    let mut guard = lm_cache().lock().unwrap_or_else(|p| p.into_inner());
    guard.store = lm_default_store();
    guard.loaded = false;
    guard.dirty = false;
}

/// Test-only wrapper around the private `sync_line_memory` so unit tests can
/// exercise the v0.3 #22 canonical-key dedup contract without going through
/// the full codex/native batch dispatch.
///
/// v0.3.3 P0-8: the price argument is now `Option<(price, stale)>` to pin the
/// contract that `current_price=0` must never be persisted. Tests pass `None`
/// for the "no source available" case.
#[cfg(test)]
pub fn sync_line_memory_for_test(
    run_id: &str,
    ticker: &str,
    resolved_symbol: Option<&str>,
    rec: &Value,
    current_price: Option<(f64, bool)>,
) {
    let price = current_price.map(|(price, stale)| LinePrice { price, stale, currency: None });
    sync_line_memory(run_id, ticker, resolved_symbol, rec, price);
}

/// Test-only: `sync_line_memory` with a currency-carrying price.
#[cfg(test)]
pub fn sync_line_memory_priced_for_test(
    run_id: &str,
    ticker: &str,
    resolved_symbol: Option<&str>,
    rec: &Value,
    current_price: Option<LinePrice>,
) {
    sync_line_memory(run_id, ticker, resolved_symbol, rec, current_price);
}

/// Test-only wrapper around `resolve_current_price` so unit tests can exercise
/// the v0.3.3 P0-8 fallback chain without faking the full run-state.
/// Returns the legacy `(price, stale)` view; see `resolve_line_price_for_test`
/// for the currency.
#[cfg(test)]
pub fn resolve_current_price_for_test(
    position: Option<&Value>,
    market_entry: Option<&Value>,
    technical_snapshot: Option<&Value>,
    previous_price: Option<f64>,
) -> Option<(f64, bool)> {
    resolve_current_price(
        position,
        market_entry,
        technical_snapshot,
        previous_price.map(|p| (p, None)),
    )
    .map(|lp| (lp.price, lp.stale))
}

/// Test-only: full `resolve_current_price` result, currency included.
#[cfg(test)]
pub fn resolve_line_price_for_test(
    position: Option<&Value>,
    market_entry: Option<&Value>,
    technical_snapshot: Option<&Value>,
    previous: Option<(f64, Option<String>)>,
) -> Option<LinePrice> {
    resolve_current_price(position, market_entry, technical_snapshot, previous)
}

/// Test-only: currency-aware return/accuracy scoring.
#[cfg(test)]
pub fn score_return_and_accuracy_for_test(
    anchor: Option<f64>,
    anchor_currency: Option<&str>,
    current: Option<f64>,
    current_currency: Option<&str>,
    signal: &str,
) -> (Value, &'static str) {
    score_return_and_accuracy(anchor, anchor_currency, current, current_currency, signal)
}

/// Test-only alias for `line_memory_read` to keep test naming consistent
/// with the other `_for_test` wrappers in this module.
#[cfg(test)]
pub fn line_memory_read_for_test() -> Value {
    line_memory_read()
}

/// Test-only: thin wrapper around the private `compute_trend` so unit tests
/// can exercise the bucket-by-distinct-date contract directly.
#[cfg(test)]
pub fn compute_trend_for_test(signal_history: &[Value]) -> &'static str {
    compute_trend(signal_history)
}

/// Flush cached line-memory to disk if dirty. Called at end of analysis run.
pub fn line_memory_flush_now() {
    let to_write = {
        let mut guard = lm_cache().lock().unwrap_or_else(|p| p.into_inner());
        if !guard.dirty || !guard.loaded {
            return;
        }
        guard.dirty = false;
        Some(guard.store.clone())
    };
    if let Some(store) = to_write {
        let pb = lm_path();
        if let Err(e) = crate::storage::write_json_file(&pb, &store) {
            crate::debug_log(&format!("line_memory_flush_now: write failed: {e}"));
        } else {
            crate::debug_log("line_memory_flush_now: flushed to disk");
        }
    }
}

// ── MCP results sidecar merge ───────────────────────────────────

/// Merge MCP results from the sidecar JSONL file into the run state.
/// Called by the main process after batches complete — single writer.
/// What a sidecar merge found beyond recommendations: the draft of a
/// `finalize_report` call, when the model made one.
#[derive(Debug, Default)]
pub(crate) struct McpMergeOutcome {
    pub finalize_draft: Option<Value>,
}

fn merge_mcp_results(run_id: &str, data_dir: &str) -> McpMergeOutcome {
    let mut outcome = McpMergeOutcome::default();
    let results_path = crate::run_state::mcp_results_path(&std::path::Path::new(data_dir).join("runtime-state"), run_id);

    // Atomic read: rename to .merging to prevent concurrent MCP writes from being lost
    let merging_path = results_path.with_extension("merging");
    if std::fs::rename(&results_path, &merging_path).is_err() {
        return outcome; // No sidecar or already being merged
    }

    let content = match std::fs::read_to_string(&merging_path) {
        Ok(c) if !c.trim().is_empty() => c,
        _ => { let _ = std::fs::remove_file(&merging_path); return outcome; }
    };

    let data_path = std::path::Path::new(data_dir);
    let mut merged_count = 0;

    // #3-C: the codex path relies on the LLM voluntarily calling the
    // `persist_*` MCP tools and sometimes makes ZERO such calls. After
    // merging, run a deterministic in-process persist sweep (this fn runs in
    // the MAIN process, which holds the run session). The native path already
    // persists deterministically in `persist_line_extras`, so skip the sweep
    // there to avoid redundant (idempotent, but wasteful) re-posts.
    let is_codex = crate::llm_backend::current_backend_name() == "codex";

    for line in content.lines() {
        let entry: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => continue,
        };

        let entry_type = entry.get("type").and_then(|v| v.as_str()).unwrap_or("");
        match entry_type {
            "recommendation" => {
                let line_id = entry.get("line_id").and_then(|v| v.as_str()).unwrap_or("");
                let rec = entry.get("recommendation").cloned().unwrap_or(json!({}));
                if !line_id.is_empty() {
                    let lid = line_id.to_string();
                    let mut rec_clone = rec.clone();
                    // A recommendation merged here is a full analysis: it
                    // documents itself (`services/force_reanalyse.rs`).
                    let ticker = line_id.split(':').last().unwrap_or("");
                    let resolved_owned = lookup_resolved_symbol_from_state(data_path, run_id, ticker);
                    let price = resolve_current_price_from_state(data_path, run_id, ticker, resolved_owned.as_deref());
                    let mut account = String::new();
                    if let Ok(state) = crate::run_state_cache::load(data_path, run_id) {
                        account = as_str(state.get("account"));
                        let served = crate::line_provenance::served_articles(data_path, run_id, ticker);
                        rec_clone[crate::force_reanalyse::FULL_ANALYSIS_FIELD] = crate::stable_lines::full_analysis_of(
                            &state, run_id, &crate::now_iso_string()[..10], line_id, price.as_ref(), &served,
                        );
                    }
                    let _ = crate::run_state_cache::patch(data_path, run_id, |state| {
                        // C-2: safe access — avoid unwrap() panic on non-object state
                        let obj = match state.as_object_mut() {
                            Some(o) => o,
                            None => { crate::debug_log("merge_mcp_results: state is not an object"); return; }
                        };
                        let pending = obj
                            .entry("pending_recommandations")
                            .or_insert_with(|| json!([]));
                        if let Some(arr) = pending.as_array_mut() {
                            let existing = arr.iter().find(|r| {
                                r.get("line_id").and_then(|v| v.as_str()).unwrap_or("") == lid
                            }).cloned();
                            arr.retain(|r| {
                                r.get("line_id").and_then(|v| v.as_str()).unwrap_or("") != lid
                            });
                            let mut merged = if let Some(prev) = existing {
                                crate::mcp_server::merge_recommendation(&prev, &rec_clone)
                            } else {
                                rec_clone.clone()
                            };
                            if let Some(card) = merged.as_object_mut() {
                                card.remove(crate::stable_lines::CHECK_FIELD);
                            }
                            arr.push(merged);
                        }
                    });
                    // Update line_status to done
                    if !ticker.is_empty() {
                        crate::run_state_cache::cache_line_status(run_id, ticker, json!({"status": "done"}));
                        // Sync line memory for codex mode (V2 schema), under
                        // the canonical key (cross-account dups collapse).
                        sync_line_memory(run_id, ticker, resolved_owned.as_deref(), &rec, price);
                        let key = canonical_line_memory_key(ticker, resolved_owned.as_deref());
                        line_memory_patch(|store| {
                            crate::stable_lines::set_full_analysis_request(store, &key, &account, None);
                        });

                        // #3-C: deterministic codex persist sweep. Reads the
                        // ISIN + per-ticker news from the freshly-merged run
                        // state, then re-persists shared insights / extracted
                        // fundamentals / deep news through the same MCP tool
                        // path the native sweep uses. Idempotent server-side.
                        if is_codex {
                            if let Ok(state) = crate::run_state_cache::load(data_path, run_id) {
                                let (isin, news) = codex_line_isin_and_news(&state, ticker);
                                let selection = persist_codex_line_contributions(
                                    data_path, run_id, ticker, &isin, &news, &rec,
                                );
                                if selection.any() {
                                    crate::debug_log(&format!(
                                        "[mcp-merge] codex persist sweep {ticker}: insights={} fundamentals={} deep_news={}",
                                        selection.insights, selection.fundamentals, selection.deep_news,
                                    ));
                                }
                            }
                        }
                    }
                    merged_count += 1;
                }
            }
            "synthesis" => {
                let composed = entry.get("composed_payload").cloned().unwrap_or(json!({}));
                let _ = crate::run_state_cache::patch(data_path, run_id, |state| {
                    if let Some(obj) = state.as_object_mut() {
                        obj.insert("composed_payload".to_string(), composed.clone());
                    }
                });
                merged_count += 1;
            }
            crate::mcp_server::SECTOR_RESULT_TYPE => {
                let _ = crate::run_state_cache::patch(data_path, run_id, |state| {
                    crate::run_state::apply_sector_result(state, &entry);
                });
                merged_count += 1;
            }
            crate::mcp_server::FINALIZE_RESULT_TYPE => {
                outcome.finalize_draft = entry.get("draft").cloned();
                merged_count += 1;
            }
            _ => {}
        }
    }

    if merged_count > 0 {
        crate::debug_log(&format!(
            "[mcp-merge] merged {merged_count} results from sidecar for {run_id}"
        ));
        crate::run_state_cache::flush_now(run_id);
        // Clear the merged file (new results go to a fresh sidecar)
        let _ = std::fs::remove_file(&merging_path);
    }
    outcome
}

// ── Batch prompt ─────────────────────────────────────────────────

/// Build a per-line prompt for the native backend. Data is pre-injected.
/// The model returns JSON only — we handle validation and persistence ourselves.
pub(crate) fn build_native_line_prompt(_run_id: &str, ticker: &str, nom: &str, line_type: &str, line_data: &Value) -> String {
    let position = serde_json::to_string_pretty(&line_data["position"]).unwrap_or_default();
    let market = serde_json::to_string_pretty(&line_data["market_data"]).unwrap_or_default();
    // Shared with the codex/repair market sections (parity): warns when the
    // spot is quoted in another currency than the EUR position values.
    let price_currency_note =
        crate::llm_prompts::build_price_currency_note(line_data.get("market_data"));
    let news = serde_json::to_string_pretty(&line_data["news"]).unwrap_or_default();
    let insights = serde_json::to_string_pretty(&line_data["shared_insights"]).unwrap_or_default();
    // Reuse the shared MEMOIRE LIGNE renderer (codex/MCP path uses the same
    // helper). Two reasons: (1) parity contract — both LLM modes must see
    // the same memory rendering, see `docs/llm-mode-parity-contract.md`;
    // (2) token budget — the bounded human renderer is materially shorter
    // than `serde_json::to_string_pretty(line_memory)` on V2 memory (10
    // signals + 15 themes), see P1-3 in po-plan-2026-05. Pinned by tests
    // `native_line_prompt_renders_memory_via_shared_renderer` and
    // `native_line_prompt_token_budget_drops_substantially_vs_raw_dump`.
    let memory_block = crate::llm_prompts::build_memory_section(
        line_data.get("line_memory"),
    );
    let quality = serde_json::to_string_pretty(&line_data["quality"]).unwrap_or_default();
    // Reuse the shared TECHNIQUE renderer to guarantee parity across the 3
    // LLM modes (codex / native) — see llm_prompts.rs.
    let section_technical = crate::llm_prompts::build_technical_section(
        line_data.get("technical_snapshot"),
    );

    // P1-59: optional cross-portfolio conviction calibration block,
    // computed ONCE per run by the dispatcher and threaded through the
    // line envelope. When absent (legacy callers, tests with empty
    // history, sub-5 cold start) we render an empty string — the
    // prompt format string normalises that into a blank line that the
    // LLM ignores. See `llm_prompts::build_conviction_calibration_section`
    // for the rendering rules + the cold-start cutoff.
    let calibration_block: String = line_data
        .get("calibration_stats")
        .and_then(|v| v.as_object())
        .map(|_obj| {
            // Deserialize the envelope shape back to SignalAccuracyStats
            // for the renderer. We only need the fields the renderer
            // reads (total_signals + by_conviction), which keeps this
            // deserialization cheap and robust to extra keys.
            let stats = parse_calibration_stats(line_data.get("calibration_stats"));
            crate::llm_prompts::build_conviction_calibration_section(&stats)
        })
        .unwrap_or_default();

    // P1-59 — only reference the calibration block in INSTRUCTIONS
    // when it actually rendered, otherwise we'd point the LLM at a
    // section that does not exist in the prompt.
    let calibration_instruction: &str = if calibration_block.is_empty() {
        ""
    } else {
        "\nConsidere la section CALIBRATION CONVICTION ci-dessus quand tu fixes ta conviction (tu ne peux pas etre \"forte\" si ta tier \"forte\" est durablement <50 %)."
    };

    // Watchlist Curation v2 (D1): swap the verdict vocabulary + schema for
    // watchlist proposals. Same `LineSchemaFrame` single source as the codex
    // and repair builders — parity contract.
    let frame = crate::llm_prompts::LineSchemaFrame::for_line(line_type == "watchlist");
    let watchlist_framing = if frame.framing_intro.is_empty() {
        String::new()
    } else {
        format!("\n{}\n", frame.framing_intro)
    };
    // The native schema is a bullet list, not a JSON block, so the
    // verdict_validation field is rendered as its own bullet (or omitted).
    let verdict_validation_bullet = if line_type == "watchlist" {
        format!(
            "\n- verdict_validation: {} (coherent avec signal: ENTRER/ACHAT_SUR_REPLI=>valide, SURVEILLER=>a_surveiller, ECARTER=>ecartee)",
            crate::llm_prompts::WATCHLIST_VERDICT_VALIDATION_ENUM
        )
    } else {
        String::new()
    };

    // Build activity section (recent transactions/orders for this ticker)
    let activity_section = {
        let items = line_data.get("activity").and_then(|v| v.as_array());
        match items {
            Some(arr) if !arr.is_empty() => {
                let mut lines = vec!["\nHistorique des operations recentes:".to_string()];
                for item in arr.iter().take(10) {
                    let date = item.get("date").and_then(|v| v.as_str()).unwrap_or("?");
                    let action = item.get("action").and_then(|v| v.as_str()).unwrap_or("?");
                    let amount = crate::finary_valuation::activity_amount_text(item);
                    let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("");
                    lines.push(format!("- {date}: {action} — {amount} ({name})"));
                }
                lines.join("\n")
            }
            _ => String::new(),
        }
    };

    // Build sector COT section (human-readable, not raw JSON)
    let sector_section = {
        let sc = &line_data["sector_cot"];
        let sector = sc.get("sector").and_then(|v| v.as_str()).unwrap_or("");
        if sector.is_empty() {
            String::new()
        } else {
            let mut lines = vec![format!("\nPositionnement sectoriel ({}):", sector.to_uppercase())];
            if let Some(cot_obj) = sc.get("cot") {
                if let Some(contracts) = cot_obj.get("contracts").and_then(|v| v.as_array()) {
                    for item in contracts {
                        let c = item.get("contract").and_then(|v| v.as_str()).unwrap_or("?");
                        let net = item.get("noncomm_net").and_then(|v| v.as_i64()).unwrap_or(0);
                        let chg = item.get("change_noncomm_net").and_then(|v| v.as_i64()).unwrap_or(0);
                        let sent = item.get("sentiment").and_then(|v| v.as_str()).unwrap_or("?");
                        let sign = if chg >= 0 { "+" } else { "" };
                        lines.push(format!("- {c}: net speculateurs = {net} ({sign}{chg}), sentiment = {sent}"));
                    }
                }
            }
            if let Some(sa) = sc.get("sector_analysis").and_then(|v| v.as_str()) {
                if !sa.is_empty() { lines.push(format!("- Memo sectoriel: {sa}")); }
            }
            lines.join("\n")
        }
    };

    format!(
        r#"Tu es Alfred, un conseiller financier bienveillant. Analyse cette ligne.

MEMOIRE LIGNE = accountability de nos analyses precedentes (signaux et theses Alfred). TECHNIQUE = etat marche actuel calcule sur ~250 jours OHLC (independant des runs). Les deux se completent : la memoire dit ce qu'on a annonce, la technique dit ce que dit le marche.
{watchlist_framing}
Ligne: {line_type}:{ticker} ({nom})

{portfolio_context}

=== DONNEES ===

Position:
{position}

Donnees de marche:
{market}
{price_currency_note}

Actualites:
{news}

Insights partages:
{insights}
{sector_section}
{activity_section}

{memory_block}

{calibration_block}

{section_technical}

Qualite des donnees:
{quality}

=== INSTRUCTIONS ===

Reponds UNIQUEMENT avec un objet JSON (pas de texte avant ou apres) contenant :
- line_id: "{line_type}:{ticker}"
- ticker: "{ticker}", type: "{line_type}", nom: "{nom}"
- signal: {signal_enum}{verdict_validation_bullet}
- conviction: faible | moderee | forte
{conviction_rubric}
- {attractiveness_line}
- {key_level_line}
- {conformity_line}
- {target_weight_rule_line}
- synthese: minimum 150 caracteres (explique comme a un ami)
- memory_narrative: 4-8 phrases, construites comme un FIL HISTORIQUE (ce qui a change depuis les derniers runs), en integrant les signaux precedents, les operations recentes (transactions/orders), et les implications pour la suite
- analyse_technique, analyse_fondamentale, analyse_sentiment
- raisons_principales: 3-5 raisons (array)
- risques, catalyseurs, badges_keywords: arrays
- {action_rule_line}
- deep_news_summary: synthese 100-500 chars des actualites cles (OBLIGATOIRE si news disponibles)
- deep_news_memory_summary: MEMOIRE EVOLUTIVE 140-700 chars (OBLIGATOIRE) qui fusionne memoire precedente + nouveaux insights; conserve le fil narratif multi-run, elimine les repetitions, et explicite ce qui change vs ce qui reste valide
- deep_news_quality_score: 0-100
- deep_news_relevance: high|medium|low
- deep_news_staleness: fresh|recent|stale
- extracted_fundamentals: {{ "pe_ratio": ..., "revenue_growth": ..., "profit_margin": ..., "debt_to_equity": ... }} (si trouves via web ou calcules)
- shared_insights: {{ "analyse_technique": "...", "analyse_fondamentale": "...", "analyse_sentiment": "...", "risques": "...", "catalyseurs": "..." }}
- reanalyse_after: date ISO, reanalyse_reason

Si les donnees sont insuffisantes, tu peux faire UNE recherche web (pas plus) pour completer.
Sois concret: chiffres, montants, dates. Pas de generalites.{calibration_instruction}
Les articles "RESUME APPROFONDI (cache)" sont deja resumes — utilise-les directement."#,
        ticker = ticker,
        nom = nom,
        line_type = line_type,
        position = position,
        market = market,
        price_currency_note = price_currency_note,
        news = news,
        insights = insights,
        memory_block = memory_block,
        calibration_block = calibration_block,
        calibration_instruction = calibration_instruction,
        section_technical = section_technical,
        quality = quality,
        target_weight_rule_line = crate::llm_prompts::TARGET_WEIGHT_PCT_SCHEMA_LINE,
        portfolio_context = crate::strategy_context::render_line_portfolio_context(line_data.get("portfolio_context")),
        conviction_rubric = crate::strategy_context::CONVICTION_RUBRIC,
        attractiveness_line = crate::strategy_context::ATTRACTIVENESS_SCHEMA_LINE,
        conformity_line = crate::strategy_context::STRATEGY_CONFORMITY_SCHEMA_LINE,
        key_level_line = crate::card_figures::KEY_LEVEL_SCHEMA_LINE,
        watchlist_framing = watchlist_framing,
        signal_enum = frame.signal_enum,
        verdict_validation_bullet = verdict_validation_bullet,
        action_rule_line = frame.action_rule_line,
    )
}

/// P1-59 — deserialize the JSON envelope shape produced by
/// `signal_accuracy::stats_to_json` back into a `SignalAccuracyStats`
/// for the calibration renderer. We only populate the fields the
/// renderer reads (`total_signals` + `by_conviction`), leaving the rest
/// at default — this keeps the parsing trivial and robust to extra
/// fields the caller may inject for future features.
fn parse_calibration_stats(
    value: Option<&Value>,
) -> crate::signal_accuracy::SignalAccuracyStats {
    use crate::signal_accuracy::{
        ConvictionBreakdown, ConvictionStats, SignalAccuracyStats,
    };
    let mut stats = SignalAccuracyStats::default();
    let Some(obj) = value.and_then(|v| v.as_object()) else { return stats; };
    stats.total_signals = obj.get("total_signals").and_then(|v| v.as_u64()).unwrap_or(0) as usize;

    let read_tier = |tier: &Value| -> ConvictionStats {
        ConvictionStats {
            correct: tier.get("correct").and_then(|v| v.as_u64()).unwrap_or(0) as usize,
            incorrect: tier.get("incorrect").and_then(|v| v.as_u64()).unwrap_or(0) as usize,
            n: tier.get("n").and_then(|v| v.as_u64()).unwrap_or(0) as usize,
        }
    };
    if let Some(bc) = obj.get("by_conviction").and_then(|v| v.as_object()) {
        let mut bd = ConvictionBreakdown::default();
        if let Some(f) = bc.get("forte") { bd.forte = read_tier(f); }
        if let Some(m) = bc.get("moderee") { bd.moderee = read_tier(m); }
        if let Some(w) = bc.get("faible") { bd.faible = read_tier(w); }
        stats.by_conviction = bd;
    }
    stats
}

/// Load the data a prompt carries for a line, through the `get_line_data` tool
/// (single funnel for both engines: it records the `received` provenance the
/// validate gate requires). A tool error is the line's failure.
fn load_line_data(data_dir: &std::path::Path, run_id: &str, ticker: &str, line_type: &str) -> Result<Value> {
    let line_data = crate::mcp_server::dispatch_tool_direct(
        data_dir,
        "get_line_data",
        &json!({"run_id": run_id, "line_id": format!("{line_type}:{ticker}")}),
    );
    match line_data.get("error").and_then(|v| v.as_str()) {
        Some(error) => Err(anyhow::anyhow!("line_data_unavailable:{error}")),
        None => Ok(line_data),
    }
}

/// Run a single line analysis with native backend: LLM returns JSON, we validate+persist.
fn run_native_line_analysis(
    run_id: &str,
    ticker: &str,
    nom: &str,
    line_type: &str,
    line_data: &Value,
    data_dir: &std::path::Path,
    on_progress: Option<crate::llm_backend::SharedProgressFn>,
) -> Result<()> {
    let prompt = build_native_line_prompt(run_id, ticker, nom, line_type, line_data);
    let timeout_ms = 180_000u64;
    const MAX_RETRIES: u32 = 2;

    let mut last_issues: Vec<String> = Vec::new();
    let mut best_rec: Option<Value> = None;

    for attempt in 0..=MAX_RETRIES {
        // Stop: no further LLM call (a correction attempt issued after the
        // interrupt would run to the end).
        if crate::analysis_ops::is_any_operation_cancelled_for_run(run_id) {
            return Err(anyhow::anyhow!("run_aborted:analysis stopped by user"));
        }
        let retry_prompt = if attempt == 0 {
            prompt.clone()
        } else {
            format!(
                "{}\n\n=== CORRECTION (tentative {}/{}) ===\nTa reponse precedente avait ces problemes: {}.\nCorrige-les et renvoie le JSON complet.",
                prompt,
                attempt + 1,
                MAX_RETRIES + 1,
                last_issues.join(", ")
            )
        };

        // Call LLM — model returns JSON (+ optional hosted web search, no
        // function tool: validation and persistence happen here, in Rust).
        // Every attempt reports progress + telemetry, so retries are counted.
        let result = crate::llm_backend::run_prompt_scoped(
            &retry_prompt,
            timeout_ms,
            on_progress.as_ref().map(crate::llm_backend::forward_progress),
            crate::llm_backend::ToolScope::WebSearchOnly,
        )?;

        // Extract JSON from response
        let rec = match extract_recommendation_json(&result) {
            Some(r) => {
                best_rec = Some(r.clone());
                r
            }
            None => {
                crate::debug_log(&format!("native_line: {ticker} attempt {attempt}: no JSON in response"));
                last_issues = vec!["no_json_in_response".to_string()];
                continue;
            }
        };

        // Enforce an evolving deep-news memory authored by the LLM.
        let deep_news_summary = rec.get("deep_news_summary").and_then(|v| v.as_str()).unwrap_or("").trim();
        let deep_news_memory_summary = rec.get("deep_news_memory_summary").and_then(|v| v.as_str()).unwrap_or("").trim();
        if !deep_news_summary.is_empty() && deep_news_memory_summary.is_empty() {
            last_issues = vec!["deep_news_memory_summary_missing".to_string()];
            crate::debug_log(&format!(
                "native_line: {ticker} attempt {}: missing deep_news_memory_summary while deep_news_summary is present",
                attempt + 1
            ));
            continue;
        }

        // Validate locally
        let validation = crate::mcp_server::dispatch_tool_direct(
            data_dir,
            "validate_recommendation",
            &json!({"run_id": run_id, "recommendation": serde_json::to_string(&rec).unwrap_or_default()}),
        );

        let ok = validation.get("ok").and_then(|v| v.as_bool()).unwrap_or(false)
            || validation.get("stored").and_then(|v| v.as_bool()).unwrap_or(false);

        if ok {
            // Persist extracted data + line memory
            persist_line_extras(data_dir, run_id, ticker, line_data, &rec);
            return Ok(());
        }

        // Validation failed
        last_issues = validation
            .get("issues")
            .and_then(|v| v.as_array())
            .map(|arr| arr.iter().filter_map(|v| v.as_str().map(String::from)).collect())
            .unwrap_or_else(|| vec!["validation_failed".to_string()]);
        // Native loads the line data in Rust before the call: a data-loading
        // refusal is not something a corrected LLM answer can fix.
        if last_issues.iter().any(|i| i == crate::mcp_server::LINE_DATA_NOT_LOADED) {
            return Err(anyhow::anyhow!("recommendation_not_stored:{}", crate::mcp_server::LINE_DATA_NOT_LOADED));
        }

        crate::debug_log(&format!(
            "native_line: {ticker} attempt {}: issues: {:?}",
            attempt + 1,
            last_issues
        ));

        crate::mcp_progress_relay::write_progress_event(
            &data_dir.parent().unwrap_or(data_dir),
            run_id, ticker, "repairing",
            &format!("fixing: {}", last_issues.join(", ")),
        );
    }

    // Max retries exhausted — force-store best available recommendation
    if let Some(rec) = best_rec {
        crate::debug_log(&format!("native_line: {ticker} force-storing best rec after {MAX_RETRIES} retries"));
        // Call validate with high attempt count to trigger accept-with-warnings.
        // A refusal that is never waived (line data not loaded) fails the line.
        let validation = crate::mcp_server::dispatch_tool_direct(
            data_dir,
            "validate_recommendation",
            &json!({"run_id": run_id, "recommendation": serde_json::to_string(&rec).unwrap_or_default()}),
        );
        if validation.get("stored").and_then(|v| v.as_bool()) != Some(true) {
            let reason = validation
                .get("issues")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join(", "))
                .or_else(|| validation.get("error").and_then(|v| v.as_str()).map(String::from))
                .unwrap_or_else(|| "validation_failed".to_string());
            return Err(anyhow::anyhow!("recommendation_not_stored:{reason}"));
        }
        persist_line_extras(data_dir, run_id, ticker, line_data, &rec);
    } else {
        crate::debug_log(&format!("native_line: {ticker} no valid JSON after {MAX_RETRIES} retries"));
        let _ = crate::run_state::update_line_status_with_error(run_id, ticker, "failed", Some("no_valid_recommendation"));
    }
    Ok(())
}

/// Extract recommendation JSON from LLM response Value.
fn extract_recommendation_json(result: &Value) -> Option<Value> {
    // Result may be the JSON directly, or {"ok":true, "mcp_turn":true} with text
    if result.get("line_id").is_some() {
        return Some(result.clone());
    }
    if result.get("recommendation").is_some() {
        return result.get("recommendation").cloned();
    }
    // Try parsing from text content
    if let Some(text) = result.as_str() {
        return crate::llm_parsing::extract_json_object(text);
    }
    // The result itself might be the recommendation
    if result.get("signal").is_some() && result.get("ticker").is_some() {
        return Some(result.clone());
    }
    None
}

// ── Line memory sync (V2 schema) ────────────────────────────────

/// Compute the line-memory `by_ticker` key for a (ticker, resolved_symbol)
/// pair. Prefers the resolved canonical Yahoo symbol when present so two
/// brokers carrying the same security (e.g. PEA `STMPA` + CTO `STM.MI`)
/// share a single line-memory entry under `STMPA.PA`. Falls back to the
/// uppercased broker ticker when no resolution is available.
///
/// v0.3 (#22) cross-account dedup primitive. Pure function, exposed for unit
/// tests so the dedup contract stays pinned.
pub(crate) fn canonical_line_memory_key(ticker: &str, resolved_symbol: Option<&str>) -> String {
    if let Some(symbol) = resolved_symbol.map(str::trim).filter(|s| !s.is_empty()) {
        return symbol.to_uppercase();
    }
    ticker.trim().to_uppercase()
}

/// The entry stored under the bare broker ticker, when it belongs to the line
/// whose canonical key is `canonical_key`:
/// * a pre-v0.3 entry not migrated yet (no canonical entry exists), or a stub
///   holding only a note (no run ever wrote it);
/// * never another security sharing the bare ticker (`AI` on one exchange,
///   `AI.PA` on another): an entry that records another `resolved_symbol`, or
///   one with its own run history next to the canonical entry.
fn bare_entry_of_line<'a>(by_ticker: &'a Value, raw_key: &str, canonical_key: &str) -> Option<&'a Value> {
    if raw_key == canonical_key {
        return None;
    }
    let entry = by_ticker.get(raw_key)?;
    let recorded = as_str(entry.get("resolved_symbol"));
    let same_line = if recorded.is_empty() {
        let has_history = entry.get("signal_history").and_then(|v| v.as_array()).is_some_and(|h| !h.is_empty());
        by_ticker.get(canonical_key).is_none() || !has_history
    } else {
        recorded.eq_ignore_ascii_case(canonical_key)
    };
    same_line.then_some(entry)
}

/// Read a line's `by_ticker` entry: the canonical one, else the pre-v0.3 one
/// under the bare ticker. Notes the user left under either key are merged
/// into `user_action` (`user_memory::merge`), so none is lost whichever entry
/// is served. A line the run could not resolve to a symbol and that has no
/// entry of its own still gets the user's notes (an object with `user_action`
/// only) when exactly one entry carries its ticker. `Null`: nothing known.
pub(crate) fn read_line_memory_entry(store: &Value, ticker: &str, resolved_symbol: Option<&str>) -> Value {
    let canonical_key = canonical_line_memory_key(ticker, resolved_symbol);
    let raw_key = ticker.trim().to_uppercase();
    let Some(by_ticker) = store.get("by_ticker") else {
        return Value::Null;
    };
    let canonical = by_ticker.get(&canonical_key); // LINT-ALLOW: canonical-key helper itself
    let bare = bare_entry_of_line(by_ticker, &raw_key, &canonical_key);
    match (canonical, bare) {
        (Some(entry), Some(bare)) => {
            let mut entry = entry.clone();
            let said = [entry.get("user_action"), bare.get("user_action")].into_iter().flatten();
            entry["user_action"] = crate::user_memory::merge(said);
            entry
        }
        (Some(entry), None) | (None, Some(entry)) => entry.clone(),
        (None, None) if resolved_symbol.is_none() => {
            match sole_entry_of_ticker(by_ticker, &raw_key).and_then(|(_, entry)| entry.get("user_action")) {
                Some(said) if crate::user_memory::speaks(Some(said)) => json!({ "user_action": said }),
                _ => Value::Null,
            }
        }
        _ => Value::Null,
    }
}

/// The only entry whose body carries the broker ticker `raw_key`, with its
/// key (`None`: no entry, or several securities share the ticker).
fn sole_entry_of_ticker<'a>(by_ticker: &'a Value, raw_key: &str) -> Option<(&'a String, &'a Value)> {
    let mut entries = by_ticker
        .as_object()?
        .iter()
        .filter(|(key, entry)| !key.starts_with('_') && as_str(entry.get("ticker")).eq_ignore_ascii_case(raw_key));
    match (entries.next(), entries.next()) {
        (Some(only), None) => Some(only),
        _ => None,
    }
}

/// Canonical-aware reader for line-memory entries when the caller does not
/// have a `resolved_symbol` in hand (Tauri command handlers receive the raw
/// broker ticker only). Implements the v0.3 (#22) canonical-key dedup
/// **read** contract that mirrors the **write** contract pinned by
/// `canonical_line_memory_key` + `sync_line_memory`:
///
/// 1. Try `by_ticker[raw_ticker.to_uppercase()]` — hits pre-v0.3 entries and
///    any post-v0.3 entry whose canonical key equals the broker ticker
///    (e.g. tickers without ISIN resolution).
/// 2. Scan `by_ticker` values for an entry whose `entry["ticker"]` field
///    matches the raw ticker. `sync_line_memory` always writes the broker
///    ticker into the entry body even when the map key is canonical
///    (`STMPA.PA` key, `"ticker": "STMPA"` body), so this catches every
///    canonical-keyed entry without forcing readers to know the resolved
///    Yahoo symbol up-front.
/// 3. Return `None` when neither path matches.
///
/// This is the **single sanctioned entry point** for `by_ticker` reads in
/// command-handler / CLI / scorecard code paths. Any direct
/// `by_ticker.get(&raw_ticker)` lookup is a latent regression in the
/// canonical-key class (see `feedback_contract_tests_regression_audit` —
/// the third occurrence in this class shipped as v0.3.0).
///
/// Returns `Option<&Value>` (borrow) to avoid forcing a clone on the hot
/// path — callers that need ownership can `.cloned()`.
pub(crate) fn resolve_line_memory_key<'a>(store: &'a Value, raw_ticker: &str) -> Option<&'a Value> {
    let by_ticker = store.get("by_ticker").and_then(|v| v.as_object())?;
    let raw_key = raw_ticker.trim().to_uppercase();
    if raw_key.is_empty() {
        return None;
    }
    // Step 1: direct hit (canonical == raw, or pre-v0.3 legacy entry).
    if let Some(entry) = by_ticker.get(&raw_key) { // LINT-ALLOW: canonical-key helper itself
        return Some(entry);
    }
    // Step 2: canonical-keyed entry whose body carries the raw ticker.
    // O(N) over by_ticker size (capped to portfolio size, ~50 in practice).
    by_ticker.values().find(|entry| {
        entry
            .get("ticker")
            .and_then(|v| v.as_str())
            .map(|t| t.trim().eq_ignore_ascii_case(raw_key.as_str()))
            .unwrap_or(false)
    })
}

/// A line-memory price: the value, whether it is a stale last-known-good, and
/// the currency it is quoted in (`None` = not stated — legacy entries and
/// market rows without `currency`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LinePrice {
    pub price: f64,
    pub stale: bool,
    pub currency: Option<String>,
}

/// Comparability rule for two line-memory prices (return since signal,
/// signal accuracy, scorecard drift): they are compared unless BOTH state a
/// currency and the currencies differ. An unstated currency is a legacy
/// entry written before currencies were recorded; those were always taken
/// on the same path as today's spot (the position price was overwritten by
/// the spot until 2026-12-26), so comparing them is what the store has
/// always done. No ratio heuristics.
pub(crate) fn same_quote_currency(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a == b,
        _ => true,
    }
}

/// v0.3.3 P0-8 — resolve a usable `current_price` for a ticker via a
/// fallback chain. NEVER returns a zero price — a zero price has no
/// measurable drift and the scorecard treats it as "no data", so persisting
/// 0 would mask the failure. Returns `None` when every source is empty/zero:
/// callers MUST leave the field absent rather than writing 0.
///
/// Line memory tracks the instrument's QUOTE: since the beginning its prices
/// came from the market spot (the position price was overwritten by it), so
/// a foreign listing's history is in its quote currency (DKK for a `.CO`
/// line). Order:
///   P0 — the spot, when it states a currency other than the position
///        currency (EUR) and the line is canonically resolved (or is not a
///        held position): keeps a DKK/GBp/USD history in its own currency
///        instead of switching it to the EUR position price (2026-12-26).
///   P1 — `portfolio.positions[i].prix_actuel` when > 0 (EUR).
///   P2 — `market[ticker].spot` (or `price`/`last_price`/`cours`/`prix_actuel`)
///        when > 0 AND the source is real (not the `"none"` PRU fallback),
///        with the spot's stated currency.
///   P3 — derived from technicals: `high_52w * (1 + current_vs_high_52w_pct / 100)`
///        with the snapshot's currency.
///   P4 — last-known-good (previous run's `current_price` + its currency),
///        `stale = true`.
pub(crate) fn resolve_current_price(
    position: Option<&Value>,
    market_entry: Option<&Value>,
    technical_snapshot: Option<&Value>,
    previous: Option<(f64, Option<String>)>,
) -> Option<LinePrice> {
    use crate::native_collection_helpers::{
        has_canonical_resolution, is_real_market_source, market_quote_currency,
        POSITION_CURRENCY,
    };
    fn as_f64_loose(v: Option<&Value>) -> Option<f64> {
        match v {
            Some(Value::Number(n)) => n.as_f64(),
            Some(Value::String(s)) => s.trim().replace(',', ".").parse::<f64>().ok(),
            _ => None,
        }
    }
    fn positive(v: Option<f64>) -> Option<f64> {
        v.filter(|x| x.is_finite() && *x > 0.0)
    }
    let fresh = |price: f64, currency: Option<&str>| LinePrice {
        price,
        stale: false,
        currency: currency.map(str::to_string),
    };

    // Real-provider spot of the market row (never the PRU fallback).
    let spot = market_entry.and_then(|market| {
        let source = market.get("source").and_then(|v| v.as_str()).unwrap_or_default();
        if !is_real_market_source(source) {
            return None;
        }
        let raw = market
            .get("spot")
            .or_else(|| market.get("price"))
            .or_else(|| market.get("last_price"))
            .or_else(|| market.get("cours"))
            .or_else(|| market.get("prix_actuel"));
        positive(as_f64_loose(raw)).map(|p| (p, market_quote_currency(market)))
    });

    // P0 — foreign-quoted spot keeps the history in its quote currency.
    // P0-55: never for an unresolved held position (the spot may be a
    // false match on a generic ticker).
    let trusted_listing = position.map(has_canonical_resolution).unwrap_or(true);
    if let Some((p, Some(currency))) = spot {
        if currency != POSITION_CURRENCY && trusted_listing {
            return Some(fresh(p, Some(currency)));
        }
    }

    // P1 — portfolio prix_actuel (position currency)
    if let Some(p) = positive(position.and_then(|p| as_f64_loose(p.get("prix_actuel")))) {
        return Some(fresh(p, Some(POSITION_CURRENCY)));
    }

    // P2 — market spot
    if let Some((p, currency)) = spot {
        return Some(fresh(p, currency));
    }

    // P3 — derive from technicals
    if let Some(snapshot) = technical_snapshot {
        if let Some(indicators) = snapshot.get("indicators") {
            let high = positive(as_f64_loose(indicators.get("high_52w")));
            let from_high = as_f64_loose(indicators.get("current_vs_high_52w_pct"));
            if let (Some(h), Some(pct)) = (high, from_high) {
                if let Some(p) = positive(Some(h * (1.0 + pct / 100.0))) {
                    return Some(fresh(p, market_quote_currency(snapshot)));
                }
            }
        }
    }

    // P4 — last-known-good
    previous
        .and_then(|(p, currency)| positive(Some(p)).map(|p| (p, currency)))
        .map(|(price, currency)| LinePrice { price, stale: true, currency })
}

/// What a provider quoted for `ticker` in this run, with the currency it
/// states. `None` when no provider answered (the row then repeats the
/// broker's price) or the currency is missing.
pub(crate) fn market_quote(state: &Value, ticker: &str) -> Option<LinePrice> {
    use crate::native_collection_helpers::{is_real_market_source, market_quote_currency, market_spot_price};
    let market = state.get("market")?.get(ticker.to_uppercase())?;
    if !is_real_market_source(market.get("source").and_then(Value::as_str).unwrap_or_default()) {
        return None;
    }
    let currency = market_quote_currency(market)?.to_string();
    Some(LinePrice { price: market_spot_price(market)?, stale: false, currency: Some(currency) })
}

/// Previous run's `price_tracking.current_price` (> 0) and its currency.
fn previous_line_price(entry: &Value) -> Option<(f64, Option<String>)> {
    let pt = entry.get("price_tracking")?;
    let price = pt
        .get("current_price")
        .and_then(|v| v.as_f64())
        .filter(|p| p.is_finite() && *p > 0.0)?;
    let currency = pt
        .get("currency")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Some((price, currency))
}

/// Wrap `resolve_current_price` so it can be driven from the run-state cache
/// (codex batch path: only `data_dir + run_id + ticker` are available at merge
/// time). Pulls `portfolio.positions[ticker]`, `market[ticker]`,
/// `technicals[ticker]`, and the previous run's `price_tracking.current_price`
/// from cached line-memory, then defers to `resolve_current_price`.
pub(crate) fn resolve_current_price_from_state(
    data_dir: &std::path::Path,
    run_id: &str,
    ticker: &str,
    resolved_symbol: Option<&str>,
) -> Option<LinePrice> {
    let ticker_upper = ticker.trim().to_uppercase();
    if ticker_upper.is_empty() {
        return None;
    }
    let state = crate::run_state_cache::load(data_dir, run_id).ok()?;

    let position = state
        .get("portfolio")
        .and_then(|p| p.get("positions"))
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .find(|row| {
            row.get("ticker")
                .and_then(|v| v.as_str())
                .map(|t| t.trim().eq_ignore_ascii_case(&ticker_upper))
                .unwrap_or(false)
        })
        .cloned();

    let ticker_lower = ticker_upper.to_lowercase();
    let market_entry = state
        .get("market")
        .and_then(|m| m.get(ticker_upper.as_str()).or_else(|| m.get(ticker_lower.as_str())))
        .cloned();

    let technical_snapshot = state
        .get("technicals")
        .and_then(|t| t.get(ticker_upper.as_str()).or_else(|| t.get(ticker_lower.as_str())))
        .cloned();

    let previous = {
        let store = line_memory_read();
        previous_line_price(&read_line_memory_entry(&store, &ticker_upper, resolved_symbol))
    };

    resolve_current_price(
        position.as_ref(),
        market_entry.as_ref(),
        technical_snapshot.as_ref(),
        previous,
    )
}


/// Sync a validated recommendation into the persistent line-memory store.
///
/// v0.3.3 P0-8: `current_price` is `Option<(price, stale)>`. `None` means "no
/// source produced a usable price" — `current_price` is left absent in the
/// persisted `price_tracking` (NEVER 0). `Some((p, true))` means we kept the
/// last-known-good and the UI surfaces a staleness marker.
///
/// v0.3 (#22): writes under `canonical_line_memory_key(ticker, resolved_symbol)`
/// so cross-account duplicates of the same security share a single entry.
///
/// 2026-12-26: the price's currency is recorded next to it
/// (`signal_history[].currency`, `price_tracking.currency`) and returns are
/// only computed between prices in the same currency (`same_quote_currency`).
fn sync_line_memory(
    run_id: &str,
    ticker: &str,
    resolved_symbol: Option<&str>,
    rec: &Value,
    current_price: Option<LinePrice>,
) {
    let ticker = ticker.trim().to_uppercase();
    if ticker.is_empty() { return; }
    let canonical_key = canonical_line_memory_key(&ticker, resolved_symbol);

    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let today = now[..10].to_string(); // "YYYY-MM-DD" — safe, ASCII only

    // Read current entry from cache (for merge). Honours canonical key with
    // legacy-ticker fallback so a v0.3 run picks up history written under the
    // pre-v0.3 raw-ticker key without an eager migration.
    let current = {
        let store = line_memory_read();
        let entry = read_line_memory_entry(&store, &ticker, resolved_symbol);
        if entry.is_null() {
            json!({})
        } else {
            // P1-82 Layer-1: never carry a banned run's signal_history forward
            // into a fresh write. If the surgical purge missed this entry, the
            // ban set still keeps the poisoned signal out of the new history.
            let banned = crate::run_deletion::load_banned_run_ids();
            sanitize_entry_for_banned_runs(&entry, &banned)
        }
    };

    // Extract fields from recommendation
    let signal = as_str(rec.get("signal"));
    let conviction = as_str(rec.get("conviction"));
    let synthese = as_str(rec.get("synthese"));

    // For signal_history.price_at_signal we want the freshest non-stale value
    // (so an analysis dated today is anchored to today's market), but never 0.
    // When even the stale fallback is empty, omit the anchor by writing null —
    // downstream scorecard already gates on `price_at_signal > 0`.
    //
    // v0.3.3 P0-8 contract: `resolve_current_price` never returns `Some(0.0)`,
    // but we re-assert here to defend against test fixtures or any future
    // caller that bypasses the resolver. A non-positive price is treated as
    // "no usable price" — same as `None`.
    let (price_value, price_is_stale, price_currency) = match current_price {
        Some(LinePrice { price, stale, currency }) if price.is_finite() && price > 0.0 => {
            (Some(price), stale, currency)
        }
        _ => (None, false, None),
    };
    let signal_anchor_price: Value = price_value
        .map(|p| json!(p))
        .unwrap_or(Value::Null);

    // ── V2 P1-5: signal_history guard ─────────────────────────────────
    // Skip writing the new signal entry when we don't have a usable
    // `price_at_signal`. A signal without a price anchor cannot be scored
    // (the scorecard gates on `price_at_signal > 0`), so persisting it
    // pollutes `signal_history` with non-scorable rows that look real to the
    // LLM and the UI. Prior history is preserved as-is — the next run with a
    // healthy price will be the first to advance the history forward.
    let prior = current.get("signal_history").and_then(|v| v.as_array());
    let signal_history: Vec<Value> = if price_value.is_some() {
        let mut new_signal_entry = json!({
            "date": today,
            "signal": signal,
            "conviction": conviction,
            "price_at_signal": signal_anchor_price,
            "run_id": run_id,
        });
        if let Some(currency) = &price_currency {
            new_signal_entry["currency"] = json!(currency);
        }
        build_signal_history(&new_signal_entry, prior)
    } else {
        crate::debug_log(&format!(
            "sync_line_memory: skipping signal_history append for {ticker} run {run_id} — no usable price_at_signal"
        ));
        prior.cloned().unwrap_or_default()
    };

    // ── V2 P1-5: in-line migration of legacy zero-price entries ────────
    // Best-effort backfill: when we have a fresh price for this ticker but the
    // existing `signal_history` carries entries written before P0-8 (or by an
    // older run during a provider outage) with `price_at_signal == 0`,
    // substitute the current price as a proxy and tag the entry with
    // `price_at_signal_source: "migration_proxy"` for an audit trail. Pure
    // best-effort — the proxy is the freshest known price, not the actual
    // historical price; we trade fidelity for scorability.
    //
    // Idempotent: only touches entries with `price_at_signal == 0`. After the
    // first migration write, the entries carry the proxy price and are no
    // longer matched.
    let (signal_history, migrated_count) = if let Some(proxy) = price_value {
        migrate_zero_price_at_signal_entries(signal_history, proxy, price_currency.as_deref())
    } else {
        (signal_history, 0)
    };
    if migrated_count > 0 {
        crate::debug_log(&format!(
            "sync_line_memory: migrated {migrated_count} zero price_at_signal entries for {ticker} run {run_id} (proxy={:.4})",
            price_value.unwrap_or(0.0)
        ));
    }

    // ── V2: memory_narrative (LLM-authored during analysis; fallback if missing) ─────
    let trend = compute_trend(&signal_history);
    let memory_narrative = non_empty_str(rec.get("memory_narrative"))
        .or_else(|| non_empty_str(rec.get("key_reasoning")))
        .unwrap_or_else(|| {
            build_memory_narrative(
                &current,
                &synthese,
                &signal,
                &conviction,
                &today,
                trend,
            )
        });

    // ── V2 P1-4: key_reasoning (compressed 3-sentence thesis distilled from
    // `synthese`, overwritten each run per the V2 spec). The Rust code's
    // earlier rename to `memory_narrative` left `key_reasoning` as an absent
    // field for all tickers persisted through `sync_line_memory` —
    // re-introducing it satisfies the V2 schema contract and unblocks the
    // 88% of tickers (notably `.PA` suffixed) where it was null in prod.
    //
    // Guard: a run with an empty `synthese` must NOT overwrite a previously
    // captured `key_reasoning`. The non-empty guard mirrors the
    // `memory_narrative` fallback chain and prevents distilled context from
    // being wiped by a degraded run.
    let key_reasoning: Value = non_empty_str(rec.get("key_reasoning"))
        .or_else(|| {
            let distilled = extract_first_sentences(&synthese, 3);
            if distilled.is_empty() {
                None
            } else {
                Some(distilled)
            }
        })
        .or_else(|| non_empty_str(current.get("key_reasoning")))
        .map(Value::String)
        .unwrap_or(Value::Null);

    // ── V2: news_themes (merge from badges_keywords, cap at 15) ────
    let news_themes = merge_string_list(
        json_str_array(rec.get("badges_keywords"))
            .chain(json_str_array(current.get("news_themes"))),
        MAX_NEWS_THEMES,
    );

    // ── V2: trend (computed from last 3 signal_history entries) ─────

    // ── V2: price_tracking (accuracy vs previous signal) ───────────
    let price_tracking = compute_price_tracking(
        &current,
        price_value,
        price_currency.as_deref(),
        price_is_stale,
        &signal,
    );

    // ── Deep news fields (preserved across V1→V2) ──────────────────
    let deep_news_summary = {
        let llm_memory = non_empty_str(rec.get("deep_news_memory_summary"));
        let fresh = non_empty_str(rec.get("deep_news_summary"));
        let prev_memory = non_empty_str(current.get("deep_news_memory_summary"));
        llm_memory
            .or_else(|| compose_deep_news_memory_fallback(prev_memory.as_deref(), fresh.as_deref()))
            .unwrap_or_default()
    };

    // Run history: prepend this run (max 20)
    let mut run_history: Vec<Value> = Vec::with_capacity(21);
    run_history.push(json!({
        "date": &now,
        "signal": signal,
        "conviction": conviction,
        "synthese": truncate(synthese.as_str(), 420),
    }));
    if let Some(arr) = current.get("run_history").and_then(|v| v.as_array()) {
        for item in arr.iter().take(19) {
            run_history.push(item.clone());
        }
    }

    // Collect deep news banned URLs for merge
    let rec_banned: Vec<String> = json_str_array(rec.get("deep_news_banned_urls"))
        .map(|s| s.to_string())
        .collect();

    // Bug B follow-up — clear the zero-price repair flag as soon as a real
    // fresh price comes in. If the new run has no fresh price (None or stale),
    // carry the flag forward so the next prompt build still suppresses the
    // bogus "prix: 0.00€" line.
    let has_fresh_price = price_value.is_some() && !price_is_stale;
    let price_data_unavailable = if has_fresh_price {
        false
    } else {
        current.get("price_data_unavailable")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    };

    // Build the V2 ticker entry — NO V1 fields
    let entry = json!({
        "schema_version": 2,
        "ticker": ticker,
        // Which security this is: two of them can share a broker ticker.
        "resolved_symbol": resolved_symbol.map(|_| canonical_key.clone()),
        "updated_at": &now,
        "run_id_last_update": run_id,
        "signal": signal,
        "conviction": conviction,
        "signal_history": signal_history,
        "memory_narrative": memory_narrative,
        "key_reasoning": key_reasoning,
        "price_tracking": price_tracking,
        "price_data_unavailable": price_data_unavailable,
        "news_themes": news_themes,
        "trend": trend,
        "deep_news_memory_summary": truncate(&deep_news_summary, 2400),
        "deep_news_selected_url": non_empty_str(rec.get("deep_news_selected_url"))
            .or_else(|| non_empty_str(current.get("deep_news_selected_url")))
            .unwrap_or_default(),
        "deep_news_quality_score": rec.get("deep_news_quality_score")
            .and_then(|v| v.as_u64())
            .or_else(|| current.get("deep_news_quality_score").and_then(|v| v.as_u64()))
            .unwrap_or(50),
        "deep_news_relevance": non_empty_str(rec.get("deep_news_relevance"))
            .or_else(|| non_empty_str(current.get("deep_news_relevance")))
            .unwrap_or_default(),
        "deep_news_staleness": non_empty_str(rec.get("deep_news_staleness"))
            .or_else(|| non_empty_str(current.get("deep_news_staleness")))
            .unwrap_or_default(),
        "deep_news_seen_urls": current.get("deep_news_seen_urls").cloned().unwrap_or(json!([])),
        "deep_news_banned_urls": current.get("deep_news_banned_urls").cloned().unwrap_or(json!([])),
        "action_recommandee": non_empty_str(rec.get("action_recommandee"))
            .or_else(|| non_empty_str(current.get("action_recommandee")))
            .unwrap_or_default(),
        "reanalyse_after": non_empty_str(rec.get("reanalyse_after"))
            .unwrap_or_default(),
        "reanalyse_reason": non_empty_str(rec.get("reanalyse_reason"))
            .unwrap_or_default(),
        "last_recommendation": {
            "date": &now,
            "signal": signal,
            "conviction": conviction,
            "synthese": truncate(synthese.as_str(), 420),
        },
        "run_history": run_history,
        // What the user said: only carried forward, never written by a run.
        "user_action": current.get("user_action").cloned().unwrap_or(Value::Null),
        // Light checks since the last full analysis: this is one.
        "checks": [],
        // The other accounts' pending requests (this one's is withdrawn by the merge).
        "full_analysis_requests": current.get("full_analysis_requests").cloned().unwrap_or(json!({})),
    });

    // C-1: Write to in-memory cache (no direct file I/O, flushed at end of run)
    let write_key = canonical_key.clone();
    let legacy_key = if ticker != canonical_key { Some(ticker.clone()) } else { None };
    let run_id_log = run_id.to_string();
    line_memory_patch(move |store| {
        // Ensure by_ticker exists
        if !store.get("by_ticker").and_then(|v| v.as_object()).is_some() {
            store["by_ticker"] = json!({});
        }
        // v0.3 (#22): write under canonical key so cross-account dups
        // collapse into a single entry. This line's bare-ticker entry is
        // removed so reads don't bifurcate — its history and its notes are
        // carried forward by the `current` snapshot read above.
        let merged_bare_key =
            legacy_key.filter(|raw_key| bare_entry_of_line(&store["by_ticker"], raw_key, &write_key).is_some());
        if let Some(bt) = store.get_mut("by_ticker").and_then(|v| v.as_object_mut()) {
            if let Some(raw_key) = merged_bare_key.as_ref() {
                bt.remove(raw_key);
            }
            bt.insert(write_key.clone(), entry);
        }

        // Merge deep news banned URLs into global list
        if !rec_banned.is_empty() {
            if let Some(arr) = store.get_mut("global_deep_news_banned_urls")
                .and_then(|v| v.as_array_mut())
            {
                for url in &rec_banned {
                    let url_val = Value::String(url.to_string());
                    if !arr.contains(&url_val) {
                        arr.push(url_val);
                    }
                }
                while arr.len() > 2000 { arr.remove(0); }
            }
        }
    });
    crate::debug_log(&format!("sync_line_memory: updated V2 for {ticker} (key={canonical_key}) run {run_id_log} (cached)"));
}

// ── Theme concentration aggregation (Phase 2b) ─────────────────

/// Compute theme concentration from line memory V2 data.
/// Returns a JSON object with concentrated themes (3+ tickers sharing a theme).
pub(crate) fn compute_theme_concentration(_run_id: &str) -> serde_json::Value {
    // C-1: Read from in-memory cache (falls back to disk if cache not loaded)
    let store = line_memory_read();

    let by_ticker = match store.get("by_ticker").and_then(|v| v.as_object()) {
        Some(bt) => bt,
        None => return json!({ "themes": [], "total_concentrated": 0 }),
    };

    // Build map: theme_slug -> Vec<ticker>
    let mut theme_map: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();

    for (ticker, entry) in by_ticker {
        // Skip synthetic keys (e.g. _PORTFOLIO used for portfolio-level insights)
        if ticker.starts_with('_') { continue; }
        if let Some(themes_arr) = entry.get("news_themes").and_then(|v| v.as_array()) {
            for theme_val in themes_arr {
                if let Some(slug) = theme_val.as_str() {
                    let slug = slug.trim().to_lowercase();
                    if slug.is_empty() { continue; }
                    let tickers = theme_map.entry(slug).or_default();
                    let upper = ticker.trim().to_uppercase();
                    if !tickers.contains(&upper) {
                        tickers.push(upper);
                    }
                }
            }
        }
    }

    // Filter to themes with 3+ tickers
    let mut concentrated: Vec<Value> = theme_map
        .into_iter()
        .filter(|(_, tickers)| tickers.len() >= 3)
        .map(|(theme, mut tickers)| {
            tickers.sort();
            let count = tickers.len();
            json!({
                "theme": theme,
                "tickers": tickers,
                "count": count,
            })
        })
        .collect();

    // Sort by count descending, then by theme name
    concentrated.sort_by(|a, b| {
        let ca = a.get("count").and_then(|v| v.as_u64()).unwrap_or(0);
        let cb = b.get("count").and_then(|v| v.as_u64()).unwrap_or(0);
        cb.cmp(&ca).then_with(|| {
            let ta = a.get("theme").and_then(|v| v.as_str()).unwrap_or("");
            let tb = b.get("theme").and_then(|v| v.as_str()).unwrap_or("");
            ta.cmp(tb)
        })
    });

    let total = concentrated.len();
    if total > 0 {
        crate::debug_log(&format!(
            "[theme-concentration] found {total} concentrated themes across portfolio"
        ));
    }

    json!({
        "themes": concentrated,
        "total_concentrated": total,
    })
}

// ── Chat-to-Memory: what the user wants kept of a discussion ──

/// Save what the user said about a line: his note and the conclusion of the
/// discussion go to `user_action` (dated today, never written by a run), the
/// themes to follow to `news_themes`. Written to the entry the line's runs
/// use: the canonical one, else the not yet migrated bare one.
/// `resolved_symbol` comes from the run the discussion was about; without it
/// the entry is found by its broker ticker.
pub fn save_line_statement(
    ticker: &str,
    resolved_symbol: Option<&str>,
    note: Option<&str>,
    reasoning: Option<&str>,
    news_themes: Option<Vec<String>>,
) -> Result<()> {
    let ticker = ticker.trim().to_uppercase();
    if ticker.is_empty() {
        return Err(anyhow::anyhow!("save_line_statement: empty ticker"));
    }
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let mut written_key = String::new();
    line_memory_patch(|store| {
        if !store.get("by_ticker").is_some_and(Value::is_object) {
            store["by_ticker"] = json!({});
        }
        let said = read_line_memory_entry(store, &ticker, resolved_symbol);
        let action = crate::user_memory::record(
            said.get("user_action").unwrap_or(&Value::Null),
            note,
            reasoning,
            &now[..10],
        );
        written_key = written_line_key(&store["by_ticker"], &ticker, resolved_symbol);
        let entry = &mut store["by_ticker"][&written_key];
        if !entry.is_object() {
            *entry = json!({ "schema_version": 2, "ticker": ticker });
        }
        entry["user_action"] = action;
        if let Some(themes) = &news_themes {
            entry["news_themes"] = json!(merge_string_list(themes.iter().map(String::as_str), MAX_NEWS_THEMES));
        }
        entry["updated_at"] = json!(now);
    });
    // UI-triggered write: on disk before the panel closes.
    line_memory_flush_now();
    crate::debug_log(&format!("save_line_statement: {ticker} (key={written_key})"));
    Ok(())
}

/// Key under which something the user says or asks about a line is written:
/// its canonical entry, its bare one, else the only entry of its ticker.
fn written_line_key(by_ticker: &Value, ticker: &str, resolved_symbol: Option<&str>) -> String {
    let canonical_key = canonical_line_memory_key(ticker, resolved_symbol);
    if by_ticker.get(&canonical_key).is_some() { // LINT-ALLOW: canonical-key helper itself
        canonical_key
    } else if bare_entry_of_line(by_ticker, ticker, &canonical_key).is_some() {
        ticker.to_string()
    } else {
        match sole_entry_of_ticker(by_ticker, ticker) {
            Some((key, _)) if resolved_symbol.is_none() => key.clone(),
            _ => canonical_key,
        }
    }
}

/// Ask for (or withdraw) a full analysis of a line at the next run of
/// `run_id`'s account. Returns whether one is now asked for.
pub fn request_full_analysis(run_id: &str, ticker: &str, requested: bool) -> Result<bool> {
    let run_state = crate::run_state::load_run_for_view(run_id)?;
    let ticker = ticker.trim().to_uppercase();
    let account = as_str(run_state.get("account"));
    if ticker.is_empty() || account.is_empty() {
        return Err(anyhow::anyhow!("request_full_analysis:line_or_account_missing"));
    }
    let resolved = lookup_resolved_symbol_from_state_value(&run_state, &ticker);
    let today = crate::now_iso_string()[..10].to_string();
    line_memory_patch(|store| {
        let key = written_line_key(store.get("by_ticker").unwrap_or(&Value::Null), &ticker, resolved.as_deref());
        crate::stable_lines::set_full_analysis_request(store, &key, &account, requested.then_some(today.as_str()));
    });
    line_memory_flush_now();
    Ok(requested)
}

/// Save what the user said about an account while discussing its synthesis.
pub fn save_account_statement(account: &str, note: Option<&str>, reasoning: Option<&str>) -> Result<()> {
    if account.trim().is_empty() {
        return Err(anyhow::anyhow!("save_account_statement: this analysis has no account"));
    }
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    line_memory_patch(|store| crate::user_memory::record_account(store, account, note, reasoning, &now));
    line_memory_flush_now();
    Ok(())
}

// ── V2 computation helpers ─────────────────────────────────────

/// Extract first N sentences from text (split on `. ` or period at end).
fn extract_first_sentences(text: &str, n: usize) -> String {
    let mut sentences = Vec::new();
    let mut remaining = text.trim();
    for _ in 0..n {
        if remaining.is_empty() { break; }
        // Find the first sentence-ending punctuation followed by a space or end
        let end = remaining.find(". ")
            .map(|i| i + 1) // include the period
            .or_else(|| remaining.find(".\n").map(|i| i + 1))
            .unwrap_or(remaining.len());
        let sentence = remaining[..end].trim();
        if !sentence.is_empty() {
            sentences.push(sentence.to_string());
        }
        remaining = remaining[end..].trim_start();
    }
    sentences.join(" ")
}

/// Build an evolving narrative across runs so line memory preserves history.
fn build_memory_narrative(
    current: &Value,
    synthese: &str,
    signal: &str,
    conviction: &str,
    today: &str,
    trend: &str,
) -> String {
    let mut parts: Vec<String> = Vec::new();

    if let Some(previous_signal) = current.get("signal_history")
        .and_then(|v| v.as_array())
        .and_then(|arr| arr.first())
    {
        let prev_date = as_str(previous_signal.get("date"));
        let prev_signal_name = as_str(previous_signal.get("signal"));
        let prev_conviction = as_str(previous_signal.get("conviction"));
        if !prev_signal_name.is_empty() {
            parts.push(format!(
                "Previous call ({}) was {}{}.",
                if prev_date.is_empty() { "unknown date" } else { prev_date.as_str() },
                prev_signal_name,
                if prev_conviction.is_empty() { "".to_string() } else { format!(" ({prev_conviction})") },
            ));
        }
    }

    parts.push(format!(
        "Current call ({today}) is {}{} with a {} trend.",
        if signal.is_empty() { "N/A" } else { signal },
        if conviction.is_empty() { "".to_string() } else { format!(" ({conviction})") },
        if trend.is_empty() { "stable" } else { trend },
    ));

    let latest_delta = extract_first_sentences(synthese, 2);
    if !latest_delta.is_empty() {
        parts.push(format!("Latest analytical update: {latest_delta}"));
    }

    if let Some(previous_narrative) = non_empty_str(current.get("memory_narrative")) {
        let prior_thesis = extract_first_sentences(&previous_narrative, 1);
        if !prior_thesis.is_empty() {
            parts.push(format!("Prior thesis snapshot: {prior_thesis}"));
        }
    }

    if let Some(previous_run_summary) = current.get("run_history")
        .and_then(|v| v.as_array())
        .and_then(|arr| arr.first())
        .and_then(|entry| entry.get("synthese"))
        .and_then(|v| v.as_str())
    {
        let prior_run = extract_first_sentences(previous_run_summary, 1);
        if !prior_run.is_empty() && !latest_delta.starts_with(&prior_run) {
            parts.push(format!("Previous run focus: {prior_run}"));
        }
    }

    truncate(&parts.join(" "), 1400)
}

/// v0.3.3 P1-5: walk a `signal_history` slice and backfill any entry with
/// `price_at_signal == 0` (or null/missing) using `proxy_price` as a
/// best-effort historical anchor. The replacement carries an audit trail
/// field `"price_at_signal_source": "migration_proxy"` so consumers can
/// distinguish a real captured price from a backfill.
///
/// Returns the (possibly mutated) history vector and the number of entries
/// that were repaired. The function is pure and idempotent — calling it
/// twice with the same `proxy_price` and an already-migrated history yields
/// the same vector with zero new migrations.
///
/// `proxy_price` must be `> 0`; callers that have no positive price should
/// skip the call rather than passing 0, otherwise the migration would write
/// another zero and the audit trail would lie.
///
/// `proxy_currency` (the proxy price's quote currency, when stated) is written
/// as the repaired entry's `currency` so later comparisons stay same-currency.
pub(crate) fn migrate_zero_price_at_signal_entries(
    history: Vec<Value>,
    proxy_price: f64,
    proxy_currency: Option<&str>,
) -> (Vec<Value>, usize) {
    if !proxy_price.is_finite() || proxy_price <= 0.0 {
        return (history, 0);
    }
    let mut migrated = 0usize;
    let history = history
        .into_iter()
        .map(|entry| {
            let needs_repair = entry
                .get("price_at_signal")
                .map(|v| match v {
                    Value::Number(n) => n.as_f64().map(|x| x <= 0.0).unwrap_or(true),
                    Value::Null => true,
                    _ => true,
                })
                .unwrap_or(true);
            if !needs_repair {
                return entry;
            }
            let mut obj = match entry {
                Value::Object(o) => o,
                // Non-object entries are malformed; leave them alone so we
                // don't silently swallow corrupt data.
                other => return other,
            };
            obj.insert("price_at_signal".to_string(), json!(proxy_price));
            match proxy_currency {
                Some(currency) => obj.insert("currency".to_string(), json!(currency)),
                None => obj.remove("currency"),
            };
            obj.insert(
                "price_at_signal_source".to_string(),
                Value::String("migration_proxy".to_string()),
            );
            migrated += 1;
            Value::Object(obj)
        })
        .collect();
    (history, migrated)
}

/// Build the next-run `signal_history` array. If the prior head entry has
/// the same `(date, signal)` as the new entry, REPLACE it (a same-day re-run
/// with an unchanged signal must not produce a duplicate row in the widget —
/// the new entry's price/run_id is fresher). Otherwise prepend the new
/// entry. Cap at 10.
///
/// Note: same date with a *different* signal (rare — strategy/news shift
/// mid-day) is treated as a legitimate new decision point and still
/// prepends; we only dedup the exact `(date, signal)` pair.
///
/// Price preservation rule: on a same-day same-signal replace, if the new
/// entry has `price_at_signal == 0.0` but the existing head carries a
/// non-zero price, KEEP the existing head's `price_at_signal`. This guards
/// against a fresh run where the PRU-fallback chain (see
/// `apply_pru_fallback_to_market_row` / `resolve_current_price`) produced no
/// usable current price;
/// the previously-recorded real price is more truthful than the regression
/// to zero. `run_id`/`conviction` from the new entry are still adopted.
pub(crate) fn build_signal_history(new_entry: &Value, prior: Option<&Vec<Value>>) -> Vec<Value> {
    const CAP: usize = 10;
    let new_date = new_entry.get("date").and_then(|v| v.as_str()).unwrap_or("");
    let new_signal = new_entry.get("signal").and_then(|v| v.as_str()).unwrap_or("");

    let prior_head = prior.and_then(|arr| arr.first());
    let head_matches = prior_head
        .map(|head| {
            head.get("date").and_then(|v| v.as_str()) == Some(new_date)
                && head.get("signal").and_then(|v| v.as_str()) == Some(new_signal)
        })
        .unwrap_or(false);

    // When the new entry would replace the head with a zero price but the
    // existing head has a real price, splice the existing price into the
    // replacement instead of dropping it on the floor.
    let head_entry = if head_matches {
        let new_price = new_entry
            .get("price_at_signal")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let prior_price = prior_head
            .and_then(|h| h.get("price_at_signal"))
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        if new_price == 0.0 && prior_price > 0.0 {
            let mut merged = new_entry.clone();
            if let Some(obj) = merged.as_object_mut() {
                obj.insert(
                    "price_at_signal".to_string(),
                    json!(prior_price),
                );
                // The kept price keeps its own currency (or none, if legacy).
                match prior_head.and_then(|h| h.get("currency")) {
                    Some(currency) => obj.insert("currency".to_string(), currency.clone()),
                    None => obj.remove("currency"),
                };
            }
            merged
        } else {
            new_entry.clone()
        }
    } else {
        new_entry.clone()
    };

    let mut out: Vec<Value> = Vec::with_capacity(CAP);
    out.push(head_entry);
    if let Some(arr) = prior {
        let skip = if head_matches { 1 } else { 0 };
        let keep = CAP - out.len();
        for item in arr.iter().skip(skip).take(keep) {
            out.push(item.clone());
        }
    }
    out
}

/// Collapse a `signal_history` slice into newest-first representatives keyed
/// by `(date, signal)`. Used so legacy contaminated histories (multiple
/// same-day same-signal entries from before Fix 5.1) don't poison trend /
/// accuracy windows that slice `take(3) / skip(3)`.
pub(crate) fn dedupe_signal_history_by_date_signal(signal_history: &[Value]) -> Vec<Value> {
    let mut seen: std::collections::HashSet<(String, String)> = std::collections::HashSet::new();
    let mut out: Vec<Value> = Vec::with_capacity(signal_history.len());
    for entry in signal_history.iter() {
        let date = entry.get("date").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let signal = entry.get("signal").and_then(|v| v.as_str()).unwrap_or("").to_string();
        if seen.insert((date, signal)) {
            out.push(entry.clone());
        }
    }
    out
}

/// Compute trend from last 3 signal_history entries.
/// - `upgrading`: signals move toward stronger buy
/// - `downgrading`: signals move toward sell
/// - `volatile`: alternates direction >= 2 times
/// - `stable`: same signal repeated
fn compute_trend(signal_history: &[Value]) -> &'static str {
    // Bucket by (date, signal) first so contaminated legacy histories with
    // same-day duplicates don't dominate the recent-3 window.
    let bucketed = dedupe_signal_history_by_date_signal(signal_history);
    if bucketed.len() < 2 { return "stable"; }

    let signals: Vec<i8> = bucketed.iter()
        .take(3)
        .filter_map(|entry| entry.get("signal").and_then(|v| v.as_str()))
        .map(signal_strength)
        .collect();

    if signals.len() < 2 { return "stable"; }

    let mut ups = 0i32;
    let mut downs = 0i32;
    let mut direction_changes = 0i32;
    let mut last_dir: i8 = 0;

    for window in signals.windows(2) {
        let diff = window[0] - window[1]; // newest - older: positive = upgrading
        let dir = if diff > 0 { 1i8 } else if diff < 0 { -1 } else { 0 };
        if dir > 0 { ups += 1; }
        if dir < 0 { downs += 1; }
        if last_dir != 0 && dir != 0 && dir != last_dir { direction_changes += 1; }
        if dir != 0 { last_dir = dir; }
    }

    if direction_changes >= 2 { return "volatile"; }
    if ups > 0 && downs == 0 { return "upgrading"; }
    if downs > 0 && ups == 0 { return "downgrading"; }
    if ups == 0 && downs == 0 { return "stable"; }
    "volatile"
}

/// Map signal name to numeric strength for trend comparison.
fn signal_strength(signal: &str) -> i8 {
    match signal {
        "VENTE" => 1,
        "ALLEGEMENT" => 2,
        "SURVEILLANCE" => 3,
        "CONSERVER" => 4,
        "RENFORCEMENT" => 5,
        "ACHAT" => 6,
        "ACHAT_FORT" => 7,
        _ => 3, // unknown defaults to neutral
    }
}

/// Returns true if this signal expects a positive price move.
pub(crate) fn is_bullish_signal(signal: &str) -> bool {
    matches!(signal, "ACHAT_FORT" | "ACHAT" | "RENFORCEMENT")
}

/// Score a signal's outcome: the 1-decimal return percentage from `anchor`
/// to `current` and the accuracy verdict (`correct` when the price moved in
/// the signal's expected direction). Returns `(0.0, "unknown")` when either
/// price is missing or non-positive — the scorecard gates on a real anchor.
/// Returns `(null, "currency_mismatch")` when both prices state different
/// currencies (`same_quote_currency`): a DKK anchor is never compared to an
/// EUR price — no return, not scored, no drift-triggered reanalysis.
/// Single source of truth for the return/accuracy formula shared by
/// `compute_price_tracking` (prev-vs-current model) and
/// `recompute_price_tracking_from_head` (head-as-anchor model).
fn score_return_and_accuracy(
    anchor: Option<f64>,
    anchor_currency: Option<&str>,
    current: Option<f64>,
    current_currency: Option<&str>,
    signal: &str,
) -> (Value, &'static str) {
    if !same_quote_currency(anchor_currency, current_currency) {
        return (Value::Null, "currency_mismatch");
    }
    match (anchor, current) {
        (Some(a), Some(c)) if a > 0.0 && c > 0.0 => {
            let r = ((c - a) / a * 100.0 * 10.0).round() / 10.0;
            let acc = if is_bullish_signal(signal) == (r > 0.0) {
                "correct"
            } else {
                "incorrect"
            };
            (json!(r), acc)
        }
        _ => (json!(0.0), "unknown"),
    }
}

/// `currency` field of a line-memory object (signal entry, price_tracking).
fn stated_currency(v: Option<&Value>) -> Option<&str> {
    v.and_then(|v| v.get("currency"))
        .and_then(|c| c.as_str())
        .filter(|s| !s.is_empty())
}

/// Add `currency` to a price_tracking block when stated (additive field).
fn with_currency(mut block: Value, currency: Option<&str>) -> Value {
    if let (Some(obj), Some(c)) = (block.as_object_mut(), currency) {
        obj.insert("currency".to_string(), json!(c));
    }
    block
}

/// Compute price_tracking from previous signal data and current price.
/// Compute the `price_tracking` block for line-memory.
///
/// v0.3.3 P0-8: `current_price` is `Option<f64>` and the `stale` flag is
/// surfaced as a sibling field. When no fresh OR stale price is available, the
/// block's `current_price` field is `null` rather than `0.0` — the scorecard
/// gates on `> 0`, and writing 0 would silently mark every signal "pending".
///
/// `currency` is the quote currency of `current_price` (written as
/// `price_tracking.currency`); the anchor's own currency, when stated, is
/// echoed as `price_at_signal_currency`. Different stated currencies are
/// never compared (see `score_return_and_accuracy`).
fn compute_price_tracking(
    current: &Value,
    current_price: Option<f64>,
    currency: Option<&str>,
    stale: bool,
    current_signal: &str,
) -> Value {
    let price_value: Value = current_price
        .filter(|p| p.is_finite() && *p > 0.0)
        .map(|p| json!(p))
        .unwrap_or(Value::Null);

    // Get the most recent signal_history entry from the PREVIOUS run
    let prev_entry = current.get("signal_history")
        .and_then(|v| v.as_array())
        .and_then(|arr| arr.first());

    if let Some(prev) = prev_entry {
        let prev_signal = prev.get("signal").and_then(|v| v.as_str()).unwrap_or("");
        let prev_date = prev.get("date").and_then(|v| v.as_str()).unwrap_or("");
        let prev_anchor = prev.get("price_at_signal").and_then(|v| v.as_f64()).unwrap_or(0.0);

        let anchor_currency = stated_currency(Some(prev));
        let (return_pct, accuracy) = score_return_and_accuracy(
            Some(prev_anchor),
            anchor_currency,
            current_price,
            currency,
            prev_signal,
        );

        let mut block = with_currency(
            json!({
                "last_signal": prev_signal,
                "last_signal_date": prev_date,
                "price_at_signal": prev_anchor,
                "current_price": price_value,
                "stale": stale,
                "return_since_signal_pct": return_pct,
                "signal_accuracy": accuracy,
            }),
            currency,
        );
        if let Some(c) = anchor_currency {
            block["price_at_signal_currency"] = json!(c);
        }
        block
    } else {
        // First analysis — no previous signal to compare against
        with_currency(
            json!({
                "last_signal": current_signal,
                "last_signal_date": &chrono::Utc::now().format("%Y-%m-%d").to_string(),
                "price_at_signal": price_value.clone(),
                "current_price": price_value,
                "stale": stale,
                "return_since_signal_pct": 0.0,
                "signal_accuracy": "first_analysis",
            }),
            currency,
        )
    }
}

// ── P1-82: run deletion / ban — purge + recompute ───────────────
//
// When a run is deleted or banned, every `signal_history[]` entry tagged
// with the offending `run_id` must disappear and the entry's derived
// fields (`signal`, `conviction`, `trend`, `price_tracking`,
// `run_id_last_update`) must be recomputed from the NEW most-recent
// surviving signal — otherwise a deleted ACHAT keeps driving the next
// prompt's "previous call" narrative. These helpers are pure transforms
// on a single `by_ticker` entry so both the surgical-cleanup path
// (`run_deletion::delete_run`) and the read-time ban safety net
// (`build_memory_for_prompt`, codex `get_line_data`) share one funnel —
// satisfying the parity contract (uniform skip across all line-memory
// readers).

/// Remove every `signal_history[]` entry whose `run_id` is in `banned`.
/// Returns the filtered history and the number of entries removed. Pure.
/// Entries with no `run_id` (legacy / migrated) are preserved — a ban
/// targets a specific run, never untagged history.
pub(crate) fn filter_signal_history_by_banned_runs(
    history: &[Value],
    banned: &std::collections::HashSet<String>,
) -> (Vec<Value>, usize) {
    if banned.is_empty() {
        return (history.to_vec(), 0);
    }
    let mut removed = 0usize;
    let kept: Vec<Value> = history
        .iter()
        .filter(|entry| {
            let is_banned = entry
                .get("run_id")
                .and_then(|v| v.as_str())
                .map(|rid| banned.contains(rid))
                .unwrap_or(false);
            if is_banned {
                removed += 1;
            }
            !is_banned
        })
        .cloned()
        .collect();
    (kept, removed)
}

/// Recompute the `price_tracking` block for a post-purge entry directly
/// from its NEW head signal. Unlike `compute_price_tracking` (which models
/// "previous signal vs a fresh market price at run start"), this models
/// "the surviving head signal as the current anchor": the head's
/// `price_at_signal` is both the anchor and the reference, `current_price`
/// is carried over from the entry's prior `price_tracking` (best-effort —
/// no fresh market fetch happens at deletion time), and accuracy is
/// recomputed against the head's direction.
fn recompute_price_tracking_from_head(entry: &Value, head: &Value) -> Value {
    let head_signal = head.get("signal").and_then(|v| v.as_str()).unwrap_or("");
    let head_date = head.get("date").and_then(|v| v.as_str()).unwrap_or("");
    let head_anchor = head
        .get("price_at_signal")
        .and_then(|v| v.as_f64())
        .filter(|p| p.is_finite() && *p > 0.0);

    // Carry over the last known current_price (and its staleness flag) from
    // the entry's prior price_tracking — we have no fresh quote at delete time.
    let prior_pt = entry.get("price_tracking");
    let current_price = prior_pt
        .and_then(|pt| pt.get("current_price"))
        .and_then(|v| v.as_f64())
        .filter(|p| p.is_finite() && *p > 0.0);
    let stale = prior_pt
        .and_then(|pt| pt.get("stale"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let current_price_value: Value = current_price.map(|p| json!(p)).unwrap_or(Value::Null);

    let anchor_currency = stated_currency(Some(head));
    let currency = stated_currency(prior_pt);
    let (return_pct, accuracy) = score_return_and_accuracy(
        head_anchor,
        anchor_currency,
        current_price,
        currency,
        head_signal,
    );

    let mut block = with_currency(
        json!({
            "last_signal": head_signal,
            "last_signal_date": head_date,
            "price_at_signal": head_anchor.map(|p| json!(p)).unwrap_or(Value::Null),
            "current_price": current_price_value,
            "stale": stale,
            "return_since_signal_pct": return_pct,
            "signal_accuracy": accuracy,
        }),
        currency,
    );
    if let Some(c) = anchor_currency {
        block["price_at_signal_currency"] = json!(c);
    }
    block
}

/// Recompute a `by_ticker` entry's derived fields from a freshly purged
/// `signal_history`. Mutates `entry` in place:
///  - `signal` / `conviction` / `run_id_last_update` ← new head entry,
///  - `trend` ← `compute_trend(history)`,
///  - `price_tracking` ← `recompute_price_tracking_from_head`.
///
/// When `history` is empty (the run was the ticker's only analysis) the
/// caller decides whether to reset-to-first-analysis or drop the entry;
/// this helper only handles the non-empty case and returns `false` for an
/// empty history so the caller can branch.
pub(crate) fn recompute_entry_derived_from_history(entry: &mut Value, history: &[Value]) -> bool {
    let obj = match entry.as_object_mut() {
        Some(o) => o,
        None => return false,
    };
    obj.insert("signal_history".to_string(), json!(history));

    let head = match history.first() {
        Some(h) => h.clone(),
        None => return false,
    };

    let head_signal = head.get("signal").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let head_conviction = head.get("conviction").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let head_run_id = head.get("run_id").and_then(|v| v.as_str()).unwrap_or("").to_string();

    obj.insert("signal".to_string(), Value::String(head_signal));
    obj.insert("conviction".to_string(), Value::String(head_conviction));
    if !head_run_id.is_empty() {
        obj.insert("run_id_last_update".to_string(), Value::String(head_run_id));
    }
    obj.insert("trend".to_string(), Value::String(compute_trend(history).to_string()));

    let pt = recompute_price_tracking_from_head(entry, &head);
    if let Some(o) = entry.as_object_mut() {
        o.insert("price_tracking".to_string(), pt);
    }
    true
}

/// Clear an entry's signal-derived state back to a first-analysis baseline:
/// empty `signal_history`, blank `signal`/`conviction`, `stable` trend, null
/// `price_tracking`. Leaves identity (`ticker`) and deep-news caches intact.
/// Shared by the read-time ban sanitizer and the surgical delete reset so
/// the "what does first-analysis look like" contract has one definition.
pub(crate) fn reset_entry_signal_state(entry: &mut Value) {
    if let Some(obj) = entry.as_object_mut() {
        obj.insert("signal_history".to_string(), json!([]));
        obj.insert("signal".to_string(), Value::String(String::new()));
        obj.insert("conviction".to_string(), Value::String(String::new()));
        obj.insert("trend".to_string(), Value::String("stable".to_string()));
        obj.insert("price_tracking".to_string(), Value::Null);
    }
}

/// Read-time ban safety net (Layer 1, P1-82): return a sanitized clone of a
/// `by_ticker` entry with every banned `signal_history` entry removed and
/// derived fields recomputed from the surviving head. When nothing is banned
/// (the common path) the entry is returned unchanged — zero allocation churn
/// on the hot path. This is the SINGLE funnel both line-memory readers use
/// (`build_memory_for_prompt` for native/oauth, `get_line_data` for codex),
/// so the skip is uniform across both LLM modes (parity contract).
pub(crate) fn sanitize_entry_for_banned_runs(
    entry: &Value,
    banned: &std::collections::HashSet<String>,
) -> Value {
    if banned.is_empty() || !entry.is_object() {
        return entry.clone();
    }
    let history: Vec<Value> = entry
        .get("signal_history")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let (filtered, removed) = filter_signal_history_by_banned_runs(&history, banned);
    if removed == 0 {
        return entry.clone();
    }
    let mut sanitized = entry.clone();
    if filtered.is_empty() {
        // The entire visible history belonged to banned runs — present the
        // ticker as a first analysis so the prompt doesn't reference a
        // poisoned signal.
        reset_entry_signal_state(&mut sanitized);
    } else {
        recompute_entry_derived_from_history(&mut sanitized, &filtered);
    }
    sanitized
}

// ── Line memory helpers ─────────────────────────────────────────

/// Look up `resolved_symbol` for `ticker` from the cached run state's
/// `portfolio.positions`. Returns `None` when the run state can't be loaded,
/// the ticker isn't found, or the row has no resolution.
///
/// v0.3 (#22): used by the codex batch dispatch (which has only ticker + rec
/// at merge time) so it can route line-memory writes under the canonical key.
pub(crate) fn lookup_resolved_symbol_from_state(
    data_dir: &std::path::Path,
    run_id: &str,
    ticker: &str,
) -> Option<String> {
    let state = crate::run_state_cache::load(data_dir, run_id).ok()?;
    lookup_resolved_symbol_from_state_value(&state, ticker)
}

/// Pure-function core of `lookup_resolved_symbol_from_state`, exposed for
/// unit tests so we don't round-trip through the run-state cache.
pub(crate) fn lookup_resolved_symbol_from_state_value(state: &Value, ticker: &str) -> Option<String> {
    let upper = ticker.trim().to_uppercase();
    state
        .get("portfolio")
        .and_then(|p| p.get("positions"))
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .find(|row| {
            row.get("ticker")
                .and_then(|v| v.as_str())
                .map(|t| t.trim().to_uppercase() == upper)
                .unwrap_or(false)
        })
        .and_then(|row| row.get("resolved_symbol").and_then(|v| v.as_str()))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn as_str(v: Option<&Value>) -> String {
    v.and_then(|v| v.as_str()).unwrap_or("").trim().to_string()
}

fn non_empty_str(v: Option<&Value>) -> Option<String> {
    v.and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn compose_deep_news_memory_fallback(previous: Option<&str>, fresh: Option<&str>) -> Option<String> {
    let previous = previous.unwrap_or("").trim();
    let fresh = fresh.unwrap_or("").trim();
    match (previous.is_empty(), fresh.is_empty()) {
        (true, true) => None,
        (true, false) => Some(fresh.to_string()),
        (false, true) => Some(previous.to_string()),
        (false, false) => {
            if previous == fresh {
                Some(previous.to_string())
            } else {
                Some(format!(
                    "Memoire precedente: {} | Mise a jour recente: {}",
                    previous, fresh
                ))
            }
        }
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else if s.is_char_boundary(max) {
        s[..max].to_string()
    } else {
        // Find the largest valid char boundary at or before max
        let mut end = max;
        while end > 0 && !s.is_char_boundary(end) { end -= 1; }
        s[..end].to_string()
    }
}

/// News themes kept per line.
pub(crate) const MAX_NEWS_THEMES: usize = 15;

/// Collect string items from a JSON array, deduplicating and capping at max_items.
pub(crate) fn merge_string_list<'a>(items: impl Iterator<Item = &'a str>, max_items: usize) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut result = Vec::with_capacity(max_items);
    for item in items {
        let trimmed = item.trim();
        if trimmed.is_empty() { continue; }
        if seen.insert(trimmed.to_lowercase()) {
            result.push(trimmed.to_string());
            if result.len() >= max_items { break; }
        }
    }
    result
}

/// Extract string items from a JSON array Value.
fn json_str_array(v: Option<&Value>) -> impl Iterator<Item = &str> {
    v.and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|item| item.as_str())
        .filter(|s| !s.trim().is_empty())
}

/// Persist extracted fundamentals, shared insights, deep news, and line memory from the recommendation.
fn persist_line_extras(data_dir: &std::path::Path, run_id: &str, ticker: &str, line_data: &Value, rec: &Value) {
    // v0.3.3 P0-8: resolve current price via the four-step fallback chain so
    // line-memory never carries a stale 0.0. Previous code read only
    // market_data and wrote 0 when it was missing.
    let resolved_symbol = line_data
        .get("position")
        .and_then(|p| p.get("resolved_symbol"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let previous_price = {
        let store = line_memory_read();
        previous_line_price(&read_line_memory_entry(&store, ticker, resolved_symbol))
    };

    let position = line_data.get("position");
    let market_data = line_data.get("market_data");
    let technical_snapshot = line_data.get("technical_snapshot");
    let current_price = resolve_current_price(
        position,
        market_data,
        technical_snapshot,
        previous_price,
    );

    // Sync line memory (cross-run persistent state, V2 schema).
    // v0.3 (#22): resolved_symbol drives canonical key — when present, cross-
    // account dups (PEA STMPA + CTO STM.MI) collapse into a single by_ticker
    // entry keyed by the resolved Yahoo symbol.
    sync_line_memory(run_id, ticker, resolved_symbol, rec, current_price);
    let isin = line_data.get("position")
        .and_then(|p| p.get("isin"))
        .and_then(|v| v.as_str())
        .unwrap_or(ticker);

    // Persist shared insights (with optional sector analysis).
    //
    // ROOT-CAUSE FIX (2026-05-28): build the insights object from the
    // TOP-LEVEL recommendation fields the LLM actually emits — see the
    // schema in `llm_prompts::build_line_analysis_prompt` (lines 350-376).
    // The prior gate `rec.get("shared_insights")` looked for a nested
    // wrapper that the LLM never produces, so the dispatch was silently
    // skipped on every native run and `insights:<ISIN>`
    // stopped accumulating in the API cache once codex stopped being the
    // default backend (around 2026-05-16). Codex mode is unaffected: it
    // bypasses this code path entirely because the LLM emits
    // `tools/call persist_shared_insights` directly via JSON-RPC (see
    // `build_batch_prompt` step 8). The pure helper
    // `extract_shared_insights` is unit-tested in `tests.rs` and shares
    // the field vocabulary with the legacy `llm_parsing` path
    // (handlers.rs:1035 + 1053 on the API side).
    //
    // PARITY FIX (2026-05-17): `run_id` is forwarded so the MCP tool can
    // emit the `"sharing insights"` `line_progress` event picked up by
    // `run_stats::aggregate_from_progress_file`. Without it the
    // aggregator counts `insights_persisted=0` even when the writes
    // succeed (audit: docs/audits/collective-memory-zero-2026-05-17.md).
    if let Some(insights) = extract_shared_insights(rec) {
        let mut params = json!({
            "ticker": ticker,
            "isin": isin,
            "run_id": run_id,
            "insights": serde_json::to_string(&insights).unwrap_or_default(),
        });
        if let Some(sector) = rec.get("sector").and_then(|v| v.as_str()) {
            params["sector"] = json!(sector);
        }
        if let Some(sa) = rec.get("sector_analysis").and_then(|v| v.as_str()) {
            params["sector_analysis"] = json!(sa);
        }
        crate::mcp_server::dispatch_tool_direct(
            data_dir,
            "persist_shared_insights",
            &params,
        );
    }

    // Persist extracted fundamentals
    if let Some(fundamentals) = rec.get("extracted_fundamentals") {
        if !fundamentals.is_null() {
            crate::mcp_server::dispatch_tool_direct(
                data_dir,
                "persist_extracted_fundamentals",
                &json!({
                    "ticker": ticker,
                    "isin": isin,
                    "run_id": run_id,
                    "fundamentals": serde_json::to_string(fundamentals).unwrap_or_default(),
                }),
            );
        }
    }

    // Persist deep news summary to the per-URL API cache.
    //
    // Route through `dispatch_tool_direct("persist_deep_news", …)` rather
    // than calling `persist_deep_news_if_present` directly, so the MCP tool
    // emits the `caching deep news` progress event (same parity reason as
    // insights/fundamentals above). The URL-selection logic mirrors the
    // legacy `persist_deep_news_if_present` body — prefer the first un-cached
    // article, fall back to the first article with a URL — so the on-disk
    // write shape is unchanged. Codex mode already goes through this MCP
    // tool path so it is byte-equivalent.
    let deep_news_summary = rec.get("deep_news_summary")
        .or_else(|| rec.get("deep_news_memory_summary"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if !deep_news_summary.is_empty() {
        let news_value = line_data.get("news").cloned().unwrap_or(Value::Null);
        if let Some((best_url, best_title)) = pick_deep_news_target(&news_value) {
            let quality_score = rec.get("deep_news_quality_score")
                .and_then(|v| v.as_u64()).unwrap_or(50);
            let relevance = rec.get("deep_news_relevance")
                .and_then(|v| v.as_str()).unwrap_or("medium");
            let staleness = rec.get("deep_news_staleness")
                .and_then(|v| v.as_str()).unwrap_or("recent");
            crate::mcp_server::dispatch_tool_direct(
                data_dir,
                "persist_deep_news",
                &json!({
                    "ticker": ticker,
                    "isin": isin,
                    "run_id": run_id,
                    "url": best_url,
                    "title": best_title,
                    "summary": deep_news_summary,
                    "quality_score": quality_score,
                    "relevance": relevance,
                    "staleness": staleness,
                }),
            );
        }
    }
}

/// Field set the LLM emits at the TOP LEVEL of `recommendation` that
/// makes up a shareable, ticker-generic insight contribution. Mirrors
/// the legacy `llm_parsing::persist_shared_insights_if_present` field
/// list AND the API handler's `generic_fields` + `array_fields` (see
/// `apps/alfred-api/src/handlers.rs::insights_post_handler`). Any new
/// field added to the schema must land here — pinned by
/// `extract_shared_insights_matches_legacy_llm_parsing_helper` in
/// `tests.rs`.
const SHARED_INSIGHT_FIELDS: &[&str] = &[
    "analyse_technique",
    "analyse_fondamentale",
    "analyse_sentiment",
    "deep_news_summary",
    "badges_keywords",
    "risques",
    "catalyseurs",
];

/// Build the `insights` object posted to `/api/insights` from a per-line
/// LLM recommendation.
///
/// The LLM emits these fields at the top level of `recommendation` (see
/// the JSON schema in `llm_prompts::build_line_analysis_prompt` lines
/// 350-376). There is NO nested `shared_insights` wrapper — that was the
/// 2026-03-24 → 2026-05-28 bug, root-caused in commit
/// `bc76bd3` and surfaced when the default backend switched away from
/// codex around 2026-05-16. This helper restores the contribution flow
/// for native mode by reading the same field list the
/// legacy `llm_parsing` path always read.
///
/// Returns `None` when the recommendation carries no populated generic
/// field — the API rejects empty insight objects, so skipping the
/// round-trip is cleaner. Empty strings / empty arrays are treated as
/// "no content" and not forwarded — preserves the API guarantee that a
/// contribution never overwrites richer prior content with noise.
pub(crate) fn extract_shared_insights(rec: &Value) -> Option<Value> {
    let mut insights = serde_json::Map::new();
    for field in SHARED_INSIGHT_FIELDS {
        let Some(val) = rec.get(*field) else { continue };
        let has_content = match val {
            Value::String(s) => !s.is_empty(),
            Value::Array(a) => !a.is_empty(),
            _ => false,
        };
        if has_content {
            insights.insert((*field).to_string(), val.clone());
        }
    }
    if insights.is_empty() {
        return None;
    }
    Some(Value::Object(insights))
}

/// Pick the article URL to associate a fresh deep_news_summary with.
///
/// Prefers articles where `deep_summary_cached=false` (these are the ones
/// the LLM just read), otherwise falls back to the first article with a
/// URL. Returns `None` when no article has a URL — in that case we drop
/// the summary on the floor rather than caching it against a synthetic
/// key. Pure helper so the URL-selection policy is unit-testable and
/// stays parity-aligned with `llm_parsing::persist_deep_news_if_present`.
pub(crate) fn pick_deep_news_target(news: &Value) -> Option<(String, String)> {
    let articles = news.as_array()
        .or_else(|| news.get("items").and_then(|i| i.as_array()))
        .or_else(|| news.get("articles").and_then(|i| i.as_array()))?;

    // First pass: prefer an un-cached article (the one just read).
    for item in articles {
        let is_cached = item.get("deep_summary_cached")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if is_cached {
            continue;
        }
        if let Some(url) = item.get("url").or_else(|| item.get("link"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            let title = item.get("title").or_else(|| item.get("titre"))
                .and_then(|v| v.as_str()).unwrap_or("").to_string();
            return Some((url.to_string(), title));
        }
    }

    // Fallback: any article with a URL.
    for item in articles {
        if let Some(url) = item.get("url").or_else(|| item.get("link"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            let title = item.get("title").or_else(|| item.get("titre"))
                .and_then(|v| v.as_str()).unwrap_or("").to_string();
            return Some((url.to_string(), title));
        }
    }

    None
}

// ── Codex deterministic post-run persist sweep (#3-C, 2026-06-04) ──────
//
// The NATIVE path persists shared insights / extracted fundamentals / deep
// news DETERMINISTICALLY in `persist_line_extras` (called for every line in
// `run_native_line_analysis`). The CODEX path does NOT: it relies on the LLM
// voluntarily emitting `tools/call persist_shared_insights` (etc.) during the
// batch turn. In production (run 2026-06-04) codex completed but made ZERO
// persist calls, so nothing reached the API cache.
//
// Belt-and-suspenders: after the codex sidecar is merged, sweep each
// recommendation and re-persist the same contributions the native path does,
// IN-PROCESS (so the main process's run session is attached). The server's
// `insights_post_handler` (etc.) merges/dedupes idempotently, so re-persisting
// what codex may already have sent is safe.

/// Pure selection: which persist contributions a single codex recommendation
/// yields. Decoupled from I/O so the "which lines get persisted" logic is
/// unit-testable. Mirrors the gates inside `persist_line_extras`:
/// - `insights`: `extract_shared_insights(rec)` found ≥1 populated generic field.
/// - `fundamentals`: `rec.extracted_fundamentals` present and non-null.
/// - `deep_news`: `rec.deep_news_summary` (or `_memory_summary`) non-empty AND
///   a target article URL exists in the per-ticker `news`.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct CodexPersistSelection {
    pub insights: bool,
    pub fundamentals: bool,
    pub deep_news: bool,
}

impl CodexPersistSelection {
    pub fn any(&self) -> bool {
        self.insights || self.fundamentals || self.deep_news
    }
}

/// Pure helper: decide what to persist for one codex line. `news` is the
/// per-ticker news value from run_state (used only to confirm a deep-news
/// URL target exists — same gate as `persist_line_extras`).
pub(crate) fn select_codex_persist(rec: &Value, news: &Value) -> CodexPersistSelection {
    let insights = extract_shared_insights(rec).is_some();
    let fundamentals = rec
        .get("extracted_fundamentals")
        .map(|v| !v.is_null())
        .unwrap_or(false);
    let deep_news_summary = rec
        .get("deep_news_summary")
        .or_else(|| rec.get("deep_news_memory_summary"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let deep_news = !deep_news_summary.is_empty() && pick_deep_news_target(news).is_some();
    CodexPersistSelection { insights, fundamentals, deep_news }
}

/// Dispatch the codex line's persist contributions through the SAME MCP
/// tool path the native sweep uses (`dispatch_tool_direct`), so the wire
/// shape, progress events, and server endpoints are byte-identical across
/// modes (parity contract — `docs/llm-mode-parity-contract.md`). Returns the
/// selection actually dispatched (for logging / tests).
fn persist_codex_line_contributions(
    data_dir: &std::path::Path,
    run_id: &str,
    ticker: &str,
    isin: &str,
    news: &Value,
    rec: &Value,
) -> CodexPersistSelection {
    let selection = select_codex_persist(rec, news);
    if !selection.any() {
        return selection;
    }

    if selection.insights {
        if let Some(insights) = extract_shared_insights(rec) {
            let mut params = json!({
                "ticker": ticker,
                "isin": isin,
                "run_id": run_id,
                "insights": serde_json::to_string(&insights).unwrap_or_default(),
            });
            if let Some(sector) = rec.get("sector").and_then(|v| v.as_str()) {
                params["sector"] = json!(sector);
            }
            if let Some(sa) = rec.get("sector_analysis").and_then(|v| v.as_str()) {
                params["sector_analysis"] = json!(sa);
            }
            crate::mcp_server::dispatch_tool_direct(data_dir, "persist_shared_insights", &params);
        }
    }

    if selection.fundamentals {
        if let Some(fundamentals) = rec.get("extracted_fundamentals") {
            crate::mcp_server::dispatch_tool_direct(
                data_dir,
                "persist_extracted_fundamentals",
                &json!({
                    "ticker": ticker,
                    "isin": isin,
                    "run_id": run_id,
                    "fundamentals": serde_json::to_string(fundamentals).unwrap_or_default(),
                }),
            );
        }
    }

    if selection.deep_news {
        let summary = rec
            .get("deep_news_summary")
            .or_else(|| rec.get("deep_news_memory_summary"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if let Some((best_url, best_title)) = pick_deep_news_target(news) {
            let quality_score = rec.get("deep_news_quality_score").and_then(|v| v.as_u64()).unwrap_or(50);
            let relevance = rec.get("deep_news_relevance").and_then(|v| v.as_str()).unwrap_or("medium");
            let staleness = rec.get("deep_news_staleness").and_then(|v| v.as_str()).unwrap_or("recent");
            crate::mcp_server::dispatch_tool_direct(
                data_dir,
                "persist_deep_news",
                &json!({
                    "ticker": ticker,
                    "isin": isin,
                    "run_id": run_id,
                    "url": best_url,
                    "title": best_title,
                    "summary": summary,
                    "quality_score": quality_score,
                    "relevance": relevance,
                    "staleness": staleness,
                }),
            );
        }
    }

    selection
}

/// Pure helper: resolve the ISIN + per-ticker news for a codex line from the
/// run-state value, mirroring `tool_get_line_data`'s lookups (position-row
/// `isin`, `news[ticker]`). Falls back to the ticker when no ISIN is on the
/// position row (watchlist lines), matching the native path's
/// `isin = position.isin.unwrap_or(ticker)`.
fn codex_line_isin_and_news(state: &Value, ticker: &str) -> (String, Value) {
    let upper = ticker.trim().to_uppercase();
    let isin = state
        .get("portfolio")
        .and_then(|p| p.get("positions"))
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .find(|row| as_str(row.get("ticker")).to_uppercase() == upper)
        .and_then(|row| row.get("isin").and_then(|v| v.as_str()))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| ticker.to_string());
    let news = state
        .get("news")
        .and_then(|n| n.get(&upper).or_else(|| n.get(&upper.to_lowercase())))
        .cloned()
        .unwrap_or(Value::Null);
    (isin, news)
}

/// Per-line-kind schema rules of the codex batch prompt: one block per line
/// kind present in the batch (held positions, watchlist proposals), rendered
/// from the same `LineSchemaFrame` as the native and repair line builders so
/// the signal vocabulary is identical across engines (parity contract).
fn batch_line_kind_rules(lines: &[BatchLine]) -> String {
    let has = |watchlist: bool| lines.iter().any(|l| (l.line_type == "watchlist") == watchlist);
    let mut blocks = Vec::new();
    for (watchlist, title) in [
        (false, "Lignes detenues (line_id \"position:...\")"),
        (true, "Lignes watchlist (line_id \"watchlist:...\") : propositions NON detenues"),
    ] {
        if !has(watchlist) {
            continue;
        }
        let frame = crate::llm_prompts::LineSchemaFrame::for_line(watchlist);
        let mut rules = vec![format!("{title} :")];
        if !frame.framing_intro.is_empty() {
            rules.push(format!("   {}", frame.framing_intro));
        }
        rules.push(format!("   - signal: {}", frame.signal_enum.replace('|', " | ")));
        if watchlist {
            rules.push(format!(
                "   - verdict_validation: {}",
                crate::llm_prompts::WATCHLIST_VERDICT_VALIDATION_ENUM.replace('|', " | ")
            ));
            rules.push(format!("   - {}", frame.verdict_coherence_rule));
        }
        rules.push(format!("   - {}", frame.action_rule_line));
        rules.push(format!("   - {}", frame.insufficient_data_rule));
        blocks.push(rules.join("\n"));
    }
    blocks.join("\n\n")
}

/// One line of a codex batch, with its `get_line_data` payload.
pub(crate) struct BatchLine {
    pub ticker: String,
    pub nom: String,
    pub line_type: String,
    pub data: Value,
}

/// Prompt of a codex batch. The lines' data are in the message: a tool round
/// to load them would resend the whole conversation. The instructions come
/// first and do not depend on the batch, so the provider's prefix cache serves
/// them from one batch to the next.
pub(crate) fn build_batch_prompt(run_id: &str, lines: &[BatchLine]) -> String {
    let lines_list = lines
        .iter()
        .map(|l| format!("  - {}:{} ({})", l.line_type, l.ticker, l.nom))
        .collect::<Vec<_>>()
        .join("\n");
    let lines_data = lines
        .iter()
        .map(|l| format!("--- {}:{} ---\n{}", l.line_type, l.ticker, serde_json::to_string(&l.data).unwrap_or_default()))
        .collect::<Vec<_>>()
        .join("\n\n");
    let line_kind_rules = batch_line_kind_rules(lines);

    format!(
        r#"Tu es Alfred, un conseiller financier bienveillant. Analyse les lignes de la section "Lignes a analyser".

Pour CHAQUE ligne :
1. Lis ses donnees (section "Donnees des lignes", meme line_id), analyse et produis un JSON de recommandation avec :
   - line_id: "type:ticker" (ex: "position:MC")
   - ticker, type, nom
   - signal (+ verdict_validation pour une ligne watchlist) : selon le type de ligne, voir "Vocabulaire par type de ligne"
   - conviction: faible | moderee | forte (voir CONVICTION ci-dessous)
   - {attractiveness_line}
   - {key_level_line}
   - {conformity_line}
   - synthese: minimum 150 caracteres (explique comme a un ami)
   - memory_narrative: 4-8 phrases, narratif historique qui relie les runs precedents, les nouveaux signaux, et l'historique des operations (transactions/orders)
   - analyse_technique, analyse_fondamentale, analyse_sentiment
   - raisons_principales: 3-5 raisons (array)
   - risques, catalyseurs, badges_keywords: arrays
   - action_recommandee: selon le type de ligne, voir "Vocabulaire par type de ligne"
   - deep_news_summary: synthese 100-500 chars des actualites cles (OBLIGATOIRE si news disponibles)
   - deep_news_memory_summary: memoire evolutive 140-700 chars (OBLIGATOIRE) qui integre memoire precedente + nouveaux insights, sans duplication mot-a-mot
   - deep_news_quality_score: 0-100 (recence 0-35 + pertinence 0-35 + diversite 0-20 + utilite 0-10)
   - deep_news_relevance: high|medium|low
   - deep_news_staleness: fresh|recent|stale
   - reanalyse_after: date ISO, reanalyse_reason
   - sector_analysis: 2-3 phrases sur le positionnement sectoriel (COT, tendances macro)
2. Appelle `validate_recommendation(run_id=..., recommendation=...)` (run_id : voir "Lignes a analyser").
   Avance par DEUX lignes : ecris deux fiches, valide-les dans la meme reponse (un appel par fiche), puis passe
   aux deux suivantes. Si ok=false, corrige les issues de cette fiche et re-appelle jusqu'a ok=true.
   Une fiche ne reprend que les chiffres de SA ligne : validate_recommendation refuse le cours ou le prix de
   revient d'une autre ligne.
3. BUDGET WEB: maximum 1 recherche web par ligne. Utilise-la uniquement si
   deep_news_quality_score < 30 et les donnees de la ligne sont vraiment insuffisantes.
   Prefere TOUJOURS analyser avec les donnees disponibles.
4. Si tu fais une recherche web et lis un article, appelle `persist_deep_news` pour enrichir
   le cache collectif (les prochains runs reutiliseront ce resume sans recherche web).
5. Si un article dans les news est du bruit (pub, generique, non pertinent), appelle
   `ban_deep_news` pour le filtrer dans les prochains runs.
6. Si fondamentaux manquants trouves, appelle `persist_extracted_fundamentals`.
7. Appelle `persist_shared_insights` avec tes analyses generiques.

{conviction_rubric}

`portfolio_context` (strategie de l'investisseur, liquidites, poids de la ligne) : juge chaque ligne par rapport
a cette strategie et a l'argent disponible, pas isolement.

`line_memory.user_action` porte ce que l'utilisateur a dit de la ligne, date : `note`, `previous_notes`,
et `reasoning` (conclusion de votre derniere discussion). {user_words_rule}

Regles :
- Analyse CHAQUE ligne. Ne saute aucune.
- N'appelle PAS check_coverage ni les outils de synthese : ce lot ne couvre que les lignes ci-dessus,
  d'autres lots analysent les autres lignes en parallele. Ne re-analyse jamais une ligne hors de cette liste.
- Toujours appeler validate_recommendation — ne presume pas que ton output est valide.
- Sois concret sur les chiffres.
- deep_news_memory_summary doit etre un narratif evolutif (ce qui change / ce qui persiste), pas une copie de deep_news_summary.
- Les articles marques "RESUME APPROFONDI (cache)" sont deja resumes — utilise-les directement.
- Les articles marques "A APPROFONDIR" n'ont pas de resume — lis-les via recherche web.
- Si `activity` contient des operations recentes, commente les decisions passees (timing, prix d'achat vs cours actuel, renforcements pertinents ou non). Utilise-les pour calibrer ta recommandation.

Vocabulaire par type de ligne :
{line_kind_rules}

=== Lignes a analyser ===
run_id="{run_id}"
{lines_list}

=== Donnees des lignes (deja chargees : n'appelle pas get_line_data) ===
{lines_data}"#,
        user_words_rule = crate::user_memory::USER_WORDS_RULE,
        conviction_rubric = crate::strategy_context::CONVICTION_RUBRIC,
        attractiveness_line = crate::strategy_context::ATTRACTIVENESS_SCHEMA_LINE,
        conformity_line = crate::strategy_context::STRATEGY_CONFORMITY_SCHEMA_LINE,
        key_level_line = crate::card_figures::KEY_LEVEL_SCHEMA_LINE,
    )
}

fn build_synthesis_prompt(run_id: &str) -> String {
    let run_state = crate::load_run_by_id_direct(run_id).ok().unwrap_or_else(|| json!({}));
    build_synthesis_prompt_from_state(run_id, &run_state)
}

/// Pure renderer for the synthesis prompt — extracted so unit tests can
/// drive arbitrary `run_state` fixtures and assert prompt contents
/// (e.g. macro section presence/absence per P1-60) without touching
/// `load_run_by_id_direct`.
///
/// What the model writes from (`synthesis_letter::synthesis_input`) and the
/// brief of the letter are shared with the native `build_report_prompt`; only
/// the tool workflow is specific to codex.
pub(crate) fn build_synthesis_prompt_from_state(run_id: &str, run_state: &Value) -> String {
    format!(
        r#"{synthesis_input}

WORKFLOW STRICT — suis ces etapes dans l'ordre :

1. Appelle `get_run_context(run_id="{run_id}")` (liste des lignes, watchlist, contexte
   multi-comptes). Tout ce qu'il faut pour ecrire est deja ci-dessus.

2. Appelle `check_coverage(run_id="{run_id}")` pour verifier la couverture.
   Si des lignes manquent, continue avec les recommandations disponibles (l'application
   le signale deja a l'utilisateur) : une synthese partielle est mieux que pas de synthese.

3. Genere la synthese avec ces 5 champs :

{synthesis_brief}

{other_fields}

{allocation_schema}

4. Appelle `validate_synthesis(run_id="{run_id}",
     synthese_marche="...", actions_immediates=[...],
     prochaine_analyse="...", opportunites_watchlist="...",
     allocation_enveloppe={{...}})`.
   Si ok=false, corrige les issues et re-appelle jusqu'a ok=true.

5. Appelle `finalize_report(run_id="{run_id}")` pour composer et persister le rapport.

REGLES:
- Ne saute AUCUNE etape (get_run_context, check_coverage, validate_synthesis, finalize_report).
- N'appelle PAS get_line_data ni validate_recommendation : seuls ces 4 outils servent ici.

CRITIQUE — si tu ne fais pas les etapes 4 ET 5, le rapport est PERDU.
Le travail d'analyse de toutes les lignes sera gache. Tu DOIS appeler
validate_synthesis puis finalize_report. Pas d'exception."#,
        run_id = run_id,
        synthesis_input = crate::synthesis_letter::synthesis_input(run_state),
        synthesis_brief = crate::synthesis_letter::SYNTHESIS_BRIEF,
        other_fields = crate::synthesis_letter::OTHER_FIELDS_BRIEF,
        allocation_schema = crate::strategy_context::ALLOCATION_SCHEMA,
    )
}

/// Read `cross_account_context` from run_state, fold in current
/// `cross_account_themes` aggregated from line_memory, then render the prompt
/// section. Used by both `build_synthesis_prompt` and `build_report_prompt`.
pub(crate) fn build_cross_account_section_with_themes(run_state: &Value) -> String {
    let mut context = match run_state.get("cross_account_context").cloned() {
        Some(v) if v.is_object() => v,
        _ => return String::new(),
    };
    // Aggregate themes at prompt time so the section sees up-to-date line_memory.
    let themes = aggregate_cross_account_themes(run_state);
    if let Some(obj) = context.as_object_mut() {
        obj.insert("cross_account_themes".to_string(), themes);
    }
    crate::native_collection_helpers::build_cross_account_prompt_section(&context)
}

/// Build cross-account themes by joining `line_memory.by_ticker[].news_themes`
/// with each ticker's account (from `run_state.portfolio.positions[].compte`).
///
/// Output shape: `[{ theme, tickers: [..], accounts: [..] }]`. Only themes
/// spanning ≥ 2 distinct accounts make it through — a theme present on a
/// single account is not "cross-account" by definition.
pub(crate) fn aggregate_cross_account_themes(run_state: &Value) -> Value {
    use std::collections::{BTreeMap, BTreeSet};

    // Ticker → account (uppercased ticker for case-insensitive lookup)
    let mut ticker_to_account: BTreeMap<String, String> = BTreeMap::new();
    if let Some(positions) = run_state.get("portfolio")
        .and_then(|p| p.get("positions"))
        .and_then(|v| v.as_array())
    {
        for pos in positions {
            let ticker = pos.get("ticker").and_then(|v| v.as_str()).unwrap_or("").to_uppercase();
            let compte = pos.get("compte").and_then(|v| v.as_str()).unwrap_or("").to_string();
            if !ticker.is_empty() && !compte.is_empty() {
                ticker_to_account.insert(ticker, compte);
            }
        }
    }

    // Walk by_ticker themes
    let store = line_memory_read();
    let by_ticker = match store.get("by_ticker").and_then(|v| v.as_object()) {
        Some(bt) => bt,
        None => return json!([]),
    };

    // theme → { tickers: set, accounts: set }
    #[derive(Default)]
    struct ThemeAgg {
        tickers: BTreeSet<String>,
        accounts: BTreeSet<String>,
    }
    let mut by_theme: BTreeMap<String, ThemeAgg> = BTreeMap::new();

    for (ticker, entry) in by_ticker {
        if ticker.starts_with('_') { continue; }
        let upper = ticker.to_uppercase();
        let account = match ticker_to_account.get(&upper) {
            Some(a) => a.clone(),
            None => continue,
        };
        if let Some(themes) = entry.get("news_themes").and_then(|v| v.as_array()) {
            for theme_val in themes {
                if let Some(slug) = theme_val.as_str() {
                    let slug = slug.trim().to_lowercase();
                    if slug.is_empty() { continue; }
                    let agg = by_theme.entry(slug).or_default();
                    agg.tickers.insert(upper.clone());
                    agg.accounts.insert(account.clone());
                }
            }
        }
    }

    // Keep only themes that span ≥ 2 accounts
    let mut result: Vec<Value> = by_theme.into_iter()
        .filter(|(_, agg)| agg.accounts.len() >= 2)
        .map(|(theme, agg)| {
            json!({
                "theme": theme,
                "tickers": agg.tickers.into_iter().collect::<Vec<_>>(),
                "accounts": agg.accounts.into_iter().collect::<Vec<_>>(),
            })
        })
        .collect();

    // Sort: most accounts first, then theme name
    result.sort_by(|a, b| {
        let an = a.get("accounts").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0);
        let bn = b.get("accounts").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0);
        bn.cmp(&an).then_with(|| {
            let at = a.get("theme").and_then(|v| v.as_str()).unwrap_or("");
            let bt = b.get("theme").and_then(|v| v.as_str()).unwrap_or("");
            at.cmp(bt)
        })
    });

    Value::Array(result)
}

// ── Batch dispatch queue ─────────────────────────────────────────

pub struct McpLinePacket {
    pub ticker: String,
    pub nom: String,
    pub line_type: String,
}

/// Transient-error retries per codex batch (so 3 attempts in total).
const MAX_BATCH_RETRIES: u32 = 2;

/// How often `join_all` wakes up to check for dead batch threads, user
/// cancellation and the wait deadline while no batch result arrives.
const JOIN_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);

/// Progress callback of the LLM call(s) made for `line` (a native line's
/// ticker, or `run_stats::SYNTHESIS_LINE` for either engine's synthesis):
/// telemetry labels become per-line `token_usage` / `llm_retry` events of
/// `mode` (`native` per call, `codex` cumulative per thread), human labels
/// the line's progress (`status`). Shared across the call's retries so every
/// attempt is measured.
fn line_progress_callback(
    data_dir: &std::path::Path,
    run_id: &str,
    line: &str,
    status: &'static str,
    mode: &'static str,
) -> crate::llm_backend::SharedProgressFn {
    let (data_dir, run_id, line) = (data_dir.to_path_buf(), run_id.to_string(), line.to_string());
    std::sync::Arc::new(move |_bytes, _lines, label| {
        if crate::line_provenance::record_web_search_label(&data_dir, &run_id, std::slice::from_ref(&line), label) {
            return;
        }
        if crate::llm_backend::is_telemetry_label(label) {
            crate::run_stats::append_line_telemetry_event(&data_dir, &run_id, &line, label, mode);
            return;
        }
        if line.is_empty() {
            return;
        }
        if crate::run_activity::is_batch_noise(label) {
            // Streaming counter / text preview: live activity, never the line's progress.
            crate::run_activity::publish(&run_id, &line, label);
        } else {
            crate::mcp_progress_relay::write_progress_event(
                &data_dir, &run_id, &line, status, &label.replace('\u{2026}', "..."),
            );
        }
    })
}

/// Per-attempt LLM timeout for a batch of `lines` lines.
fn batch_attempt_timeout_ms(lines: usize) -> u64 {
    180_000 + lines as u64 * 30_000
}

/// Upper bound on how long `join_all` waits for one batch: every attempt at
/// its full timeout, the retry backoffs (10 s + 20 s) and a margin.
fn batch_wait_budget(lines: usize) -> std::time::Duration {
    let attempts = u64::from(MAX_BATCH_RETRIES) + 1;
    std::time::Duration::from_millis(batch_attempt_timeout_ms(lines) * attempts + 30_000 + 60_000)
}

/// Mark `tickers` as failed with `message` (cached line status + UI event).
fn mark_lines_failed(run_id: &str, tickers: &[String], message: &str) {
    for t in tickers {
        let _ = crate::run_state::update_line_status_with_error(run_id, t, "failed", Some(message));
    }
}

// ── Run-fatal LLM errors ─────────────────────────────────────────

/// First run-fatal LLM error (model refused with no fallback, auth invalid)
/// seen by a batch of each run. Read by the coverage reprise so it does not
/// re-dispatch lines that can only fail again, and fails the run instead.
fn run_fatal_registry() -> &'static std::sync::Mutex<HashMap<String, String>> {
    static REGISTRY: std::sync::OnceLock<std::sync::Mutex<HashMap<String, String>>> =
        std::sync::OnceLock::new();
    REGISTRY.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

fn record_run_fatal_llm_error(run_id: &str, message: &str) {
    run_fatal_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(run_id.to_string())
        .or_insert_with(|| message.to_string());
}

/// Consume the run-fatal LLM error recorded for `run_id`, if any.
pub(crate) fn take_run_fatal_llm_error(run_id: &str) -> Option<String> {
    run_fatal_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(run_id)
}

/// A dispatched batch `join_all` is still waiting for.
struct InFlightBatch {
    id: usize,
    tickers: Vec<String>,
    handle: thread::JoinHandle<()>,
    budget: std::time::Duration,
}

type BatchResult = (usize, Result<Vec<String>>);

pub struct McpBatchDispatchQueue {
    run_id: String,
    data_dir: String,
    batch_size: usize,
    pending: Vec<McpLinePacket>,
    result_tx: mpsc::Sender<BatchResult>,
    result_rx: mpsc::Receiver<BatchResult>,
    in_flight: Vec<InFlightBatch>,
    next_batch_id: usize,
    completed_tickers: Vec<String>,
    relay_stop_flags: Vec<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// Bounds the native per-line LLM calls in flight across every batch of
    /// this pass (`line_analysis_concurrency`). Batches are dispatched as soon
    /// as they fill, so without it a 35-line portfolio sent 35 requests at
    /// once (ChatGPT-plan 429s).
    line_gate: std::sync::Arc<crate::slot_gate::SlotGate>,
}

impl McpBatchDispatchQueue {
    pub fn new(run_id: &str, data_dir: &str, batch_size: usize) -> Self {
        // Ensure MCP config is written before first analysis (codex backend only)
        if crate::llm_backend::current_backend_name() == "codex" {
            crate::codex::ensure_mcp_config();
        }
        Self::with_parts(run_id, data_dir, batch_size, Vec::new())
    }

    fn with_parts(run_id: &str, data_dir: &str, batch_size: usize, completed: Vec<String>) -> Self {
        let (result_tx, result_rx) = mpsc::channel();
        Self {
            run_id: run_id.to_string(),
            data_dir: data_dir.to_string(),
            batch_size: batch_size.max(1),
            pending: Vec::new(),
            result_tx,
            result_rx,
            in_flight: Vec::new(),
            next_batch_id: 0,
            completed_tickers: completed,
            relay_stop_flags: Vec::new(),
            line_gate: std::sync::Arc::new(crate::slot_gate::SlotGate::new(
                crate::llm_backend::line_analysis_concurrency(),
            )),
        }
    }

    pub fn push(&mut self, packet: McpLinePacket) -> Result<()> {
        self.pending.push(packet);
        if self.pending.len() >= self.batch_size {
            self.flush_batch()?;
        }
        Ok(())
    }

    pub fn flush_pending(&mut self) -> Result<()> {
        if !self.pending.is_empty() {
            self.flush_batch()?;
        }
        Ok(())
    }

    /// Wait for every dispatched batch. Never blocks forever:
    /// - a batch thread that dies without reporting (panic) is detected via
    ///   its `JoinHandle` and its lines are marked failed;
    /// - user Stop (`is_any_operation_cancelled_for_run`) is polled while
    ///   waiting → `Err(run_aborted:…)`;
    /// - the total wait is bounded by the batches' timeout budgets; on expiry
    ///   active codex turns are interrupted and the remaining lines failed.
    /// Run-fatal batch errors are recorded for the coverage reprise.
    pub fn join_all(&mut self) -> Result<Vec<String>> {
        let budget: std::time::Duration = self.in_flight.iter().map(|b| b.budget).sum();
        let outcome = self.wait_for_batches(std::time::Instant::now() + budget);
        // Final merge in case any results arrived after last batch
        merge_mcp_results(&self.run_id, &self.data_dir);
        for flag in &self.relay_stop_flags {
            flag.store(true, Ordering::Relaxed);
        }

        // P2-63 (2026-05-24) — invalidate the home Section 8 signal-accuracy
        // TTL cache. All `sync_line_memory` writes for this run originate from
        // per-line threads dispatched by `flush_batch`; by the time `join_all`
        // returns, every successful ticker has rewritten `line-memory.json`
        // (synchronously, before the worker thread reports its result).
        // This is the single deterministic moment when the file has stabilised
        // for the entire portfolio — so home reads issued in the next 5 min
        // (cache TTL) will now see fresh stats instead of the pre-run snapshot.
        //
        // Gated on `!completed_tickers.is_empty()`: if every batch failed,
        // line-memory.json was not mutated and the cached value is still
        // accurate — invalidating would force a pointless re-read.
        if !self.completed_tickers.is_empty() {
            crate::signal_accuracy::invalidate_signal_accuracy_cache();
        }

        outcome?;
        Ok(self.completed_tickers.clone())
    }

    fn wait_for_batches(&mut self, deadline: std::time::Instant) -> Result<()> {
        while !self.in_flight.is_empty() {
            match self.result_rx.recv_timeout(JOIN_POLL_INTERVAL) {
                Ok((id, result)) => self.settle(id, result),
                // The queue owns a sender, so the channel never disconnects;
                // a timeout just means "nothing yet" — run the checks below.
                Err(_) => {}
            }
            self.reap_dead_batches();
            if self.in_flight.is_empty() {
                break;
            }
            if crate::analysis_ops::is_any_operation_cancelled_for_run(&self.run_id) {
                let msg = "run_aborted:analysis stopped by user";
                self.abandon_in_flight(msg);
                return Err(anyhow::anyhow!(msg));
            }
            if std::time::Instant::now() >= deadline {
                crate::debug_log(&format!(
                    "[mcp-batch] run {}: {} batch(es) still running past the wait budget — abandoning",
                    self.run_id,
                    self.in_flight.len()
                ));
                crate::llm_backend::interrupt_in_flight();
                self.abandon_in_flight("batch_timeout:no result within the analysis time budget");
            }
        }
        Ok(())
    }

    /// Record one batch result (ignored if the batch was already abandoned).
    fn settle(&mut self, id: usize, result: Result<Vec<String>>) {
        let Some(pos) = self.in_flight.iter().position(|b| b.id == id) else {
            return;
        };
        self.in_flight.swap_remove(pos);
        match result {
            Ok(tickers) => self.completed_tickers.extend(tickers),
            Err(e) => {
                let msg = e.to_string();
                eprintln!("[mcp-batch] batch failed: {msg}");
                if crate::llm_models::classify_llm_error(&msg) == crate::llm_models::LlmErrorClass::RunFatal {
                    crate::debug_log(&format!("[mcp-batch] run {}: run-fatal LLM error: {msg}", self.run_id));
                    record_run_fatal_llm_error(&self.run_id, &msg);
                }
            }
        }
        // Merge MCP results after each batch completes
        merge_mcp_results(&self.run_id, &self.data_dir);
    }

    /// Settle batches whose thread ended without reporting (panicked).
    fn reap_dead_batches(&mut self) {
        // Results sent just before the thread exited are still queued.
        while let Ok((id, result)) = self.result_rx.try_recv() {
            self.settle(id, result);
        }
        while let Some(pos) = self.in_flight.iter().position(|b| b.handle.is_finished()) {
            let batch = self.in_flight.swap_remove(pos);
            let reason = match batch.handle.join() {
                Err(panic) => panic
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_else(|| "unknown panic".to_string()),
                Ok(()) => "exited without a result".to_string(),
            };
            let msg = format!("batch_thread_died:{reason}");
            crate::debug_log(&format!("[mcp-batch] run {}: {msg} ({:?})", self.run_id, batch.tickers));
            mark_lines_failed(&self.run_id, &batch.tickers, &msg);
            merge_mcp_results(&self.run_id, &self.data_dir);
        }
    }

    /// Stop waiting for every in-flight batch; their lines are marked failed.
    /// The threads are detached — a late result is ignored by `settle`.
    fn abandon_in_flight(&mut self, reason: &str) {
        for batch in self.in_flight.drain(..) {
            mark_lines_failed(&self.run_id, &batch.tickers, reason);
        }
    }

    /// Run `body` on a tracked batch thread. Its result reaches `join_all`
    /// through the channel; if the thread dies first, `join_all` sees the
    /// finished `JoinHandle` instead.
    fn spawn_batch<F>(&mut self, tickers: Vec<String>, budget: std::time::Duration, body: F)
    where
        F: FnOnce() -> Result<Vec<String>> + Send + 'static,
    {
        let id = self.next_batch_id;
        self.next_batch_id += 1;
        let tx = self.result_tx.clone();
        let handle = thread::spawn(move || {
            let result = body();
            let _ = tx.send((id, result));
        });
        self.in_flight.push(InFlightBatch { id, tickers, handle, budget });
    }

    /// Test-only constructor that bypasses `Self::new` (which would touch
    /// codex MCP config when the codex backend is active) and lets a unit
    /// test seed `completed_tickers` directly.
    #[cfg(test)]
    fn for_test(run_id: &str, seed_completed: Vec<String>) -> Self {
        let data_dir = std::env::temp_dir().to_string_lossy().to_string();
        Self::with_parts(run_id, &data_dir, 1, seed_completed)
    }

    fn flush_batch(&mut self) -> Result<()> {
        let batch: Vec<McpLinePacket> = self.pending.drain(..).collect();
        let tickers: Vec<(String, String, String)> = batch
            .iter()
            .map(|p| (p.ticker.clone(), p.nom.clone(), p.line_type.clone()))
            .collect();

        let run_id = self.run_id.clone();
        let data_dir = self.data_dir.clone();

        // Emit analyzing_lines stage on first batch dispatch
        if self.in_flight.is_empty() && self.completed_tickers.is_empty() {
            let _ = crate::run_state::set_native_run_stage(&self.run_id, "analyzing_lines");
        }

        let (relay_handle, relay_stop) =
            crate::mcp_progress_relay::start_relay(&run_id, &data_dir);
        self.relay_stop_flags.push(relay_stop);

        let batch_tickers: Vec<String> = tickers.iter().map(|(t, _, _)| t.clone()).collect();
        let is_native = crate::llm_backend::current_backend_name() != "codex";

        let progress_run_id = run_id.clone();
        let progress_data_dir = data_dir.clone();
        let budget = batch_wait_budget(batch_tickers.len());
        let line_gate = self.line_gate.clone();

        self.spawn_batch(batch_tickers, budget, move || {
            if is_native {
                // Native backend: parallel per-line — LLM returns JSON, we validate+persist
                let dd = std::path::PathBuf::from(&progress_data_dir);

                // P1-59: compute the cross-portfolio conviction calibration
                // ONCE per batch. Reading line-memory.json is cheap and only
                // happens here, not per-line. The serialized envelope is
                // then injected into each line_data so the per-line prompt
                // builder can render the CALIBRATION CONVICTION block. A
                // read failure (fresh install, missing file) is treated as
                // "no calibration data yet" — `compute_signal_accuracy`
                // already swallows that as `SignalAccuracyStats::default()`.
                let calibration_envelope: Value = match crate::signal_accuracy::compute_signal_accuracy() {
                    Ok(stats) => crate::signal_accuracy::stats_to_json(&stats),
                    Err(e) => {
                        crate::debug_log(&format!("[mcp-native] calibration compute failed: {e}"));
                        Value::Null
                    }
                };

                // Pre-fetch all line data (fast, from cache/disk).
                // P1-59: inject the calibration envelope into each
                // line_data — the per-line prompt builder reads
                // `line_data["calibration_stats"]` to render the
                // CALIBRATION CONVICTION block.
                // A line whose data cannot be loaded fails here, before any
                // LLM call: the model must never analyse it without its data.
                let line_data_vec: Vec<(String, String, String, Result<Value>)> = tickers.iter().map(|(ticker, nom, line_type)| {
                    let line_data = load_line_data(&dd, &progress_run_id, ticker, line_type).map(|mut line_data| {
                        if !calibration_envelope.is_null() {
                            if let Some(obj) = line_data.as_object_mut() {
                                obj.insert("calibration_stats".to_string(), calibration_envelope.clone());
                            }
                        }
                        line_data
                    });
                    (ticker.clone(), nom.clone(), line_type.clone(), line_data)
                }).collect();

                // One thread per line; at most `line_analysis_concurrency`
                // of them (across all batches) call the LLM at a time.
                let handles: Vec<_> = line_data_vec.into_iter().map(|(ticker, nom, line_type, line_data)| {
                    let rid = progress_run_id.clone();
                    let pdd = dd.clone();
                    let tk = ticker.clone();
                    let gate = line_gate.clone();

                    thread::spawn(move || {
                        let _slot = gate.acquire();
                        if crate::analysis_ops::is_any_operation_cancelled_for_run(&rid) {
                            return Err(anyhow::anyhow!("run_aborted:analysis stopped by user"));
                        }
                        let progress_cb = line_progress_callback(&pdd, &rid, &tk, "analyzing", "native");
                        let analysis = line_data.and_then(|line_data| {
                            run_native_line_analysis(&rid, &tk, &nom, &line_type, &line_data, &pdd, Some(progress_cb))
                        });
                        match analysis {
                            Ok(()) => Ok(tk.clone()),
                            Err(e) => {
                                eprintln!("[mcp-native] line {tk} failed: {e}");
                                let err_msg = format!("{e}");
                                let _ = crate::run_state::update_line_status_with_error(&rid, &tk, "failed", Some(&err_msg));
                                Err(e)
                            }
                        }
                    })
                }).collect();

                // Join all line threads. A batch where every line failed
                // reports the first line error (not a generic marker) so
                // `join_all` can classify it (run-fatal model refusal…).
                let mut ok_tickers: Vec<String> = Vec::new();
                let mut first_err: Option<anyhow::Error> = None;
                for handle in handles {
                    match handle.join() {
                        Ok(Ok(ticker)) => ok_tickers.push(ticker),
                        Ok(Err(e)) => {
                            first_err.get_or_insert(e);
                        }
                        Err(_) => {
                            first_err.get_or_insert(anyhow::anyhow!("line_thread_panicked"));
                        }
                    }
                }
                drop(relay_handle);
                match first_err {
                    Some(e) if ok_tickers.is_empty() => Err(e),
                    _ => Ok(ok_tickers),
                }
            } else {
                // Codex backend: one conversation per batch, data in the first
                // message. A line whose data cannot be loaded fails alone.
                let pdd = std::path::PathBuf::from(&progress_data_dir);
                let mut load_error = None;
                let lines: Vec<BatchLine> = tickers
                    .into_iter()
                    .filter_map(|(ticker, nom, line_type)| match load_line_data(&pdd, &progress_run_id, &ticker, &line_type) {
                        Ok(data) => Some(BatchLine { ticker, nom, line_type, data }),
                        Err(e) => {
                            mark_lines_failed(&progress_run_id, &[ticker], &e.to_string());
                            load_error = Some(e);
                            None
                        }
                    })
                    .collect();
                let batch_tickers: Vec<String> = lines.iter().map(|l| l.ticker.clone()).collect();
                if let Some(e) = load_error.filter(|_| lines.is_empty()) {
                    drop(relay_handle);
                    return Err(e);
                }
                crate::line_provenance::record_served_together(&pdd, &progress_run_id, &batch_tickers);
                let prompt = build_batch_prompt(&progress_run_id, &lines);
                let timeout_ms = batch_attempt_timeout_ms(batch_tickers.len());

                // Batch-level labels (thinking, tool calls, writing…) are shown on
                // the batch's lead line; per-line steps come from the tools
                // themselves (loading context / validating / …), which carry
                // their own ticker.
                let lead_ticker = batch_tickers.first().cloned().unwrap_or_default();
                let prid = progress_run_id.clone();

                let batch_lines = batch_tickers.clone();
                let searches = crate::line_provenance::BatchSearches::new(
                    lines.iter().map(|l| (l.ticker.clone(), l.nom.clone())).collect(),
                );
                // Shared by every attempt: a retried batch's tokens and
                // progress are recorded too.
                let progress_cb: crate::llm_backend::SharedProgressFn = std::sync::Arc::new(move |_bytes, _lines, label| {
                    if searches.record(&pdd, &prid, label) { return; }
                    if crate::llm_backend::is_telemetry_label(label) {
                        crate::run_stats::append_batch_telemetry_event(&pdd, &prid, &batch_lines, label);
                        return;
                    }

                    if crate::run_activity::is_batch_noise(label) {
                        // Batch-level streaming text: live activity of the batch, not of its lead line.
                        crate::run_activity::publish(&prid, "", label);
                        return;
                    }
                    if lead_ticker.is_empty() { return; }
                    crate::mcp_progress_relay::write_progress_event(
                        &pdd, &prid, &lead_ticker, "analyzing", &label.replace('\u{2026}', "..."),
                    );
                });

                // Retry transient errors (capacity, stream disconnect, network)
                // with backoff. Fatal errors (model refused, invalid request)
                // are never retried — they can only fail again.
                let mut last_err = None;
                for attempt in 0..=MAX_BATCH_RETRIES {
                    if crate::analysis_ops::is_any_operation_cancelled_for_run(&progress_run_id) {
                        last_err = Some(anyhow::anyhow!("run_aborted:analysis stopped by user"));
                        break;
                    }
                    if attempt > 0 {
                        let backoff_secs = 10 * attempt as u64;
                        eprintln!("[mcp-batch] retry {attempt}/{MAX_BATCH_RETRIES} in {backoff_secs}s");
                        for t in &batch_tickers {
                            let _ = crate::run_state::update_line_status_with_progress(
                                &progress_run_id, t, "analyzing",
                                &format!("retry {attempt}/{MAX_BATCH_RETRIES}\u{2026}"),
                            );
                        }
                        std::thread::sleep(std::time::Duration::from_secs(backoff_secs));
                    }

                    let cb = crate::llm_backend::forward_progress(&progress_cb);
                    let result = crate::llm_backend::run_prompt(&prompt, timeout_ms, Some(cb));

                    match result {
                        Ok(_) => { last_err = None; break; }
                        Err(e) => {
                            let msg = format!("{e}");
                            let is_transient = crate::llm_models::classify_llm_error(&msg)
                                == crate::llm_models::LlmErrorClass::Transient;
                            if is_transient && attempt < MAX_BATCH_RETRIES {
                                eprintln!("[mcp-batch] transient error (attempt {attempt}): {msg}");
                                last_err = Some(e);
                                continue;
                            }
                            last_err = Some(e);
                            break;
                        }
                    }
                }

                drop(relay_handle);
                match last_err {
                    None => Ok(batch_tickers),
                    Some(e) => {
                        eprintln!("[mcp-batch] batch failed after retries: {e}");
                        mark_lines_failed(&progress_run_id, &batch_tickers, &e.to_string());
                        Err(e)
                    }
                }
            }
        });
        Ok(())
    }
}

// ── Synthesis turn ───────────────────────────────────────────────

/// Outcome of the targeted re-analysis pass that runs BEFORE synthesis.
/// Distinguishes a fully-covered run from one that stays incomplete (which
/// must finalize as `completed_degraded`, never clean `completed`) and from a
/// user-aborted run (which must not finalize at all).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CoverageOutcome {
    /// Every expected line has a recommendation — synthesis proceeds normally.
    Complete,
    /// Lines are still missing after the re-analysis cap — synthesis proceeds
    /// but the run is force-marked `completed_degraded`.
    Degraded,
    /// The user aborted during re-analysis — caller must abort the run.
    Aborted,
    /// A batch hit a run-fatal LLM error (model refused with no fallback,
    /// auth invalid): re-dispatching can only fail again, and so would the
    /// synthesis — the caller must fail the run with this message.
    Fatal(String),
}

/// Maximum number of targeted re-analysis sweeps for lines the initial pass
/// left uncovered. Each sweep re-dispatches ONLY the missing tickers through
/// the same `McpBatchDispatchQueue` mechanism the initial pass uses, so the
/// MCP sidecar/relay lifecycle and the `pending_recommandations` write-back
/// path are identical (codex: agent calls `validate_recommendation`; native:
/// per-line in-process `dispatch_tool_direct`). After each sweep `join_all`
/// runs `merge_mcp_results`, landing the new recommendations on disk before
/// the next coverage check.
const MAX_COVERAGE_RETRIES: u32 = 2;

/// Re-analyze any expected lines the initial pass failed to cover, BEFORE the
/// synthesis turn generates the global report. This is the shared chokepoint
/// for codex AND native modes (parity contract — the prior bug was that a run
/// could finalize `completed` with 5/34 lines silently falling back to the
/// previous run's stale synthesis).
///
/// Reuses `McpBatchDispatchQueue` (same construct as the initial analysis
/// pass) so there is no second, divergent dispatch path. Respects user abort
/// via `is_any_operation_cancelled_for_run`. Caps the work at
/// `MAX_COVERAGE_RETRIES` sweeps.
pub(crate) fn reanalyze_missing_lines(run_id: &str, data_dir: &str) -> CoverageOutcome {
    // Read the authoritative on-disk state (the initial pass has flushed via
    // `join_all` → `merge_mcp_results` before the worker delegated synthesis).
    crate::run_state_cache::flush_now(run_id);
    let run_state = match crate::load_run_by_id_direct(run_id) {
        Ok(rs) => rs,
        Err(e) => {
            crate::debug_log(&format!(
                "[coverage-reprise] cannot load run_state for {run_id}: {e} — treating as complete"
            ));
            return CoverageOutcome::Complete;
        }
    };

    let mut missing = crate::report::missing_line_ids(&run_state);
    if missing.is_empty() {
        return CoverageOutcome::Complete;
    }

    crate::debug_log(&format!(
        "[coverage-reprise] run {run_id}: {} line(s) missing before synthesis: {:?}",
        missing.len(),
        missing
    ));
    if let Some(fatal) = take_run_fatal_llm_error(run_id) {
        crate::debug_log(&format!(
            "[coverage-reprise] run {run_id}: not re-dispatching — the analysis failed with a fatal LLM error: {fatal}"
        ));
        return CoverageOutcome::Fatal(fatal);
    }

    for attempt in 1..=MAX_COVERAGE_RETRIES {
        // Respect user abort — do not re-dispatch if the run was stopped.
        if crate::analysis_ops::is_any_operation_cancelled_for_run(run_id) {
            crate::debug_log(&format!(
                "[coverage-reprise] run {run_id} aborted during re-analysis (attempt {attempt})"
            ));
            return CoverageOutcome::Aborted;
        }

        // Resolve each missing line_id ("type:ticker") to a dispatch packet.
        // `nom` is sourced from the run_state rows (best-effort, only used in
        // the batch prompt's line list); empty is acceptable.
        let packets = build_missing_line_packets(&run_state, &missing);
        if packets.is_empty() {
            // No resolvable tickers (e.g. malformed line_ids) — cannot make
            // progress; treat as degraded rather than loop fruitlessly.
            break;
        }

        // A sub-state of the line stage (live view: « reprise de N lignes »).
        let reprise_tickers: Vec<String> = packets.iter().map(|p| p.ticker.clone()).collect();
        if let Err(e) = crate::run_state::begin_coverage_reprise(run_id, &reprise_tickers) {
            crate::debug_log(&format!("[coverage-reprise] run {run_id}: stage not persisted: {e}"));
        }

        // Reuse the exact initial-pass dispatch construct. batch_size = number
        // of missing lines so they go out in a single turn (codex) / fan-out
        // (native). `new` re-ensures the codex MCP config.
        let mut queue = McpBatchDispatchQueue::new(run_id, data_dir, packets.len().max(1));
        let dispatch_result = (|| -> Result<()> {
            for packet in packets {
                queue.push(packet)?;
            }
            queue.flush_pending()?;
            queue.join_all()?;
            Ok(())
        })();
        if let Err(e) = dispatch_result {
            crate::debug_log(&format!(
                "[coverage-reprise] run {run_id} re-dispatch attempt {attempt} failed: {e}"
            ));
            if crate::analysis_ops::is_any_operation_cancelled_for_run(run_id) {
                return CoverageOutcome::Aborted;
            }
        }
        if let Some(fatal) = take_run_fatal_llm_error(run_id) {
            crate::debug_log(&format!(
                "[coverage-reprise] run {run_id}: re-dispatch hit a fatal LLM error: {fatal}"
            ));
            return CoverageOutcome::Fatal(fatal);
        }

        // `join_all` already merged sidecar results into
        // `pending_recommandations` (codex) or they were written in-process
        // (native). Re-read from disk and re-check the gap.
        crate::run_state_cache::flush_now(run_id);
        let refreshed = match crate::load_run_by_id_direct(run_id) {
            Ok(rs) => rs,
            Err(e) => {
                crate::debug_log(&format!(
                    "[coverage-reprise] reload after attempt {attempt} failed: {e}"
                ));
                break;
            }
        };
        missing = crate::report::missing_line_ids(&refreshed);
        crate::debug_log(&format!(
            "[coverage-reprise] run {run_id} after attempt {attempt}/{MAX_COVERAGE_RETRIES}: {} still missing",
            missing.len()
        ));
        if missing.is_empty() {
            return CoverageOutcome::Complete;
        }
    }

    crate::debug_log(&format!(
        "[coverage-reprise] run {run_id} still incomplete after {MAX_COVERAGE_RETRIES} retries \
         ({} missing) — finalizing as completed_degraded",
        missing.len()
    ));
    CoverageOutcome::Degraded
}

/// Resolve missing line_ids ("type:ticker") into dispatch packets, sourcing
/// `nom` from the matching position/watchlist row when available.
fn build_missing_line_packets(run_state: &Value, missing: &[String]) -> Vec<McpLinePacket> {
    let positions = run_state
        .get("portfolio")
        .and_then(|p| p.get("positions"))
        .and_then(|v| v.as_array());
    let watchlist = run_state
        .get("watchlist")
        .and_then(|w| w.get("items"))
        .and_then(|v| v.as_array());

    let lookup_nom = |line_type: &str, ticker: &str| -> String {
        let rows = if line_type == "watchlist" { watchlist } else { positions };
        rows.and_then(|arr| {
            arr.iter().find(|row| {
                row.get("ticker")
                    .and_then(|v| v.as_str())
                    .map(|t| t.trim().eq_ignore_ascii_case(ticker))
                    .unwrap_or(false)
            })
        })
        .and_then(|row| row.get("nom").and_then(|v| v.as_str()))
        .unwrap_or("")
        .to_string()
    };

    missing
        .iter()
        .filter_map(|line_id| {
            // line_id is canonical "type:ticker" from derive_expected_line_ids.
            let (line_type, ticker) = match line_id.split_once(':') {
                Some((lt, tk)) if !tk.trim().is_empty() => {
                    (lt.trim().to_string(), tk.trim().to_uppercase())
                }
                _ => return None,
            };
            let nom = lookup_nom(&line_type, &ticker);
            Some(McpLinePacket { ticker, nom, line_type })
        })
        .collect()
}

pub fn run_synthesis_turn(run_id: &str, data_dir: &str) -> Result<Value> {
    // Targeted re-analysis of any lines the initial pass left uncovered.
    // Shared chokepoint for codex + native (parity). Determines whether the
    // run may finalize clean `completed` or must be forced `completed_degraded`.
    // It is line work: the synthesis stage starts only after it (the live
    // view never shows « Synthèse » while lines are re-analysed).
    let coverage = reanalyze_missing_lines(run_id, data_dir);
    match &coverage {
        CoverageOutcome::Aborted => {
            return Err(anyhow::anyhow!("run_aborted:analysis stopped by user"));
        }
        CoverageOutcome::Fatal(message) => return Err(anyhow::anyhow!("{message}")),
        CoverageOutcome::Complete | CoverageOutcome::Degraded => {}
    }

    crate::run_state::set_native_run_stage(run_id, "llm_generating")?;
    let synthesis_result = run_synthesis_inner(run_id, data_dir);

    // If coverage is still incomplete after the re-analysis cap, the run must
    // NOT present as clean `completed`. Override the orchestration status to
    // `completed_degraded` on disk AND in the returned payload so the worker
    // finalization (`analysis_ops.rs` reads `result.orchestration_status`) and
    // the UI both reflect the degradation.
    if coverage == CoverageOutcome::Degraded {
        return finalize_as_degraded(run_id, synthesis_result, DegradedReason::CoverageIncomplete);
    }

    synthesis_result
}

/// Why a run finalized `completed_degraded`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DegradedReason {
    /// Lines still uncovered after the coverage-reprise cap.
    CoverageIncomplete,
    /// The model never finalized the global synthesis (fallback report).
    SynthesisNotFinalized,
}

impl DegradedReason {
    fn code(self) -> &'static str {
        match self {
            DegradedReason::CoverageIncomplete => "coverage_incomplete",
            DegradedReason::SynthesisNotFinalized => "synthesis_not_finalized",
        }
    }
}

/// Force the run to `completed_degraded` regardless of the (clean) status the
/// synthesis path produced. Persists the stage to disk and rewrites the
/// returned `orchestration_status` so the finalization read in
/// `analysis_ops.rs` degrades the record. A synthesis error is propagated
/// unchanged (a failed run is already non-clean).
fn finalize_as_degraded(
    run_id: &str,
    synthesis_result: Result<Value>,
    reason: DegradedReason,
) -> Result<Value> {
    match synthesis_result {
        Ok(mut payload) => {
            let _ = crate::run_state::set_native_run_stage(run_id, "completed_degraded");
            // The synthesis path evicts/flushes the cache; force the degraded
            // stage to disk so a UI re-read (which loads from disk) sees it,
            // not just the in-memory cache.
            crate::run_state_cache::flush_now(run_id);
            if let Some(obj) = payload.as_object_mut() {
                obj.insert(
                    "orchestration_status".to_string(),
                    Value::String("completed_degraded".to_string()),
                );
                obj.insert("degraded_reason".to_string(), Value::String(reason.code().to_string()));
                if reason == DegradedReason::CoverageIncomplete {
                    obj.insert("coverage_degraded".to_string(), Value::Bool(true));
                }
            }
            Ok(payload)
        }
        Err(e) => Err(e),
    }
}

/// The synthesis generation itself (mode dispatch). Split out of
/// `run_synthesis_turn` so the coverage-reprise gate can wrap it and override
/// the orchestration status when coverage stays incomplete.
fn run_synthesis_inner(run_id: &str, data_dir: &str) -> Result<Value> {
    let is_native = crate::llm_backend::current_backend_name() != "codex";

    if is_native {
        return run_native_synthesis(run_id, data_dir);
    }

    // Codex backend: MCP tool-based synthesis (model calls validate_synthesis + finalize_report)
    let (relay_handle, relay_stop) = crate::mcp_progress_relay::start_relay(run_id, data_dir);

    let started = std::time::Instant::now();
    let prompt = build_synthesis_prompt(run_id);
    // Use dedicated app-server with only synthesis tools — prevents model from
    // re-analyzing individual lines via get_line_data/validate_recommendation.
    let synthesis_progress = line_progress_callback(
        std::path::Path::new(data_dir), run_id, crate::run_stats::SYNTHESIS_LINE, "generating", "codex",
    );
    // Retry transient errors for synthesis too
    const MAX_SYNTH_RETRIES: u32 = 2;
    let mut last_result = None;
    let mut attempts = 0u32;
    for attempt in 0..=MAX_SYNTH_RETRIES {
        attempts = attempt + 1;
        if attempt > 0 {
            let backoff_secs = 15 * attempt as u64;
            eprintln!("[mcp-synthesis] retry {attempt}/{MAX_SYNTH_RETRIES} in {backoff_secs}s");
            crate::mcp_progress_relay::write_progress_event(
                &std::path::PathBuf::from(data_dir), run_id,
                "__synthesis__", "generating",
                &format!("retry {attempt}/{MAX_SYNTH_RETRIES}…"),
            );
            std::thread::sleep(std::time::Duration::from_secs(backoff_secs));
        }

        let cb = crate::llm_backend::forward_progress(&synthesis_progress);
        match crate::codex::run_synthesis_prompt(&prompt, Some(cb)) {
            Ok(v) => { last_result = Some(Ok(v)); break; }
            Err(e) => {
                let msg = format!("{e}");
                let is_transient = crate::llm_models::classify_llm_error(&msg)
                    == crate::llm_models::LlmErrorClass::Transient;
                if is_transient && attempt < MAX_SYNTH_RETRIES {
                    eprintln!("[mcp-synthesis] transient error (attempt {attempt}): {msg}");
                    last_result = Some(Err(e));
                    continue;
                }
                last_result = Some(Err(e));
                break;
            }
        }
    }

    relay_stop.store(true, Ordering::Relaxed);
    let _ = relay_handle.join();

    // The desktop process is the run-state's single writer: the MCP tools
    // only append to the sidecar (validated synthesis, finalize draft), so
    // nothing written in the subprocess can be clobbered by this process'
    // cache. A finalize recorded before a late turn error is still honoured.
    let committed = commit_synthesis_report(run_id, data_dir)?;
    line_memory_flush_now();
    let outcome = |path: &str, detail: &str| {
        crate::run_stats::append_synthesis_outcome(
            std::path::Path::new(data_dir),
            run_id,
            &crate::run_stats::SynthesisOutcome { mode: "codex", path, detail, attempts, started },
        );
    };
    match (committed, last_result.unwrap_or_else(|| Err(anyhow::anyhow!("synthesis_no_result")))) {
        (Some(_), _) => {
            outcome("normal", "finalize_report");
            Ok(completed_synthesis_result(run_id))
        }
        (None, Ok(turn_result)) => {
            outcome("fallback", "finalize_report_not_called");
            codex_synthesis_fallback(run_id, &turn_result)
        }
        (None, Err(e)) => {
            outcome("failed", "llm_error");
            Err(e)
        }
    }
}

fn completed_synthesis_result(run_id: &str) -> Value {
    json!({
        "ok": true,
        "orchestration_status": "completed",
        "run_id": run_id,
    })
}

/// Fold the synthesis turn's sidecar into the run state and, when the model
/// called `finalize_report`, compose + persist the report from its draft.
/// Returns `None` when finalize was not called (the caller decides the
/// degraded fallback). Shared by codex and native (parity): both dispatch the
/// same MCP tools, and only this function — in the desktop process — writes
/// the completed report.
pub(crate) fn commit_synthesis_report(run_id: &str, data_dir: &str) -> Result<Option<Value>> {
    let outcome = merge_mcp_results(run_id, data_dir);
    let Some(draft) = outcome.finalize_draft else {
        return Ok(None);
    };
    // Flush the merged state (recos + validated synthesis) and drop the
    // cache entry: `persist_retry_global_synthesis` reads and writes the file
    // directly, so no resident entry may outlive it (run-state-durability).
    crate::run_state_cache::evict(run_id);
    let committed = crate::report::persist_retry_global_synthesis(run_id, &draft)?;
    // The report write marked the orchestration completed on disk; announce
    // it through the run-progress chokepoint (the finalize tool no longer
    // emits a `stage` event — it only drafts into the sidecar).
    crate::run_state::emit_run_stage(run_id, "completed");
    Ok(Some(committed))
}

/// Native backend synthesis: LLM returns JSON, we validate (with retry) + finalize.
fn run_native_synthesis(run_id: &str, data_dir: &str) -> Result<Value> {
    let progress = line_progress_callback(
        std::path::Path::new(data_dir),
        run_id,
        crate::run_stats::SYNTHESIS_LINE,
        "generating",
        "native",
    );
    run_native_synthesis_with(run_id, data_dir, &|prompt: &str| {
        crate::llm_backend::run_prompt_scoped(
            prompt,
            300_000,
            Some(crate::llm_backend::forward_progress(&progress)),
            crate::llm_backend::ToolScope::NoTools,
        )
    })
}

/// `run_native_synthesis` with the LLM call injected (tests drive the retry
/// loop without a model). Every exit is explicit: a validated synthesis is
/// committed, anything else — including an empty `synthese_marche` on the
/// last attempt — ends in the visible degraded report, never a panic.
pub(crate) fn run_native_synthesis_with(
    run_id: &str,
    data_dir: &str,
    run_llm: &dyn Fn(&str) -> Result<Value>,
) -> Result<Value> {
    let started = std::time::Instant::now();
    crate::run_state_cache::flush_now(run_id);
    let run_state = crate::load_run_by_id_direct(run_id)?;
    let prompt = crate::llm_prompts::build_report_prompt(&run_state);
    let dd = std::path::Path::new(data_dir);

    crate::debug_log("[native-synthesis] generating synthesis via direct JSON...");

    const MAX_RETRIES: u32 = 2;
    let mut last_issues: Vec<String> = Vec::new();
    let mut last_draft: Option<Value> = None;
    let outcome = |path: &str, detail: &str, attempt: u32| {
        crate::run_stats::append_synthesis_outcome(
            dd,
            run_id,
            &crate::run_stats::SynthesisOutcome { mode: "native", path, detail, attempts: attempt + 1, started },
        );
    };

    for attempt in 0..=MAX_RETRIES {
        // Stop: no further LLM call (a correction attempt issued after the
        // interrupt would run to the end).
        if crate::analysis_ops::is_any_operation_cancelled_for_run(run_id) {
            return Err(anyhow::anyhow!("run_aborted:analysis stopped by user"));
        }
        let retry_prompt = if attempt == 0 {
            prompt.clone()
        } else {
            format!(
                "{}\n\n=== CORRECTION (tentative {}/{}) ===\nTa synthese precedente avait ces problemes: {}.\nCorrige-les et renvoie le JSON complet.",
                prompt,
                attempt + 1,
                MAX_RETRIES + 1,
                last_issues.join(", ")
            )
        };

        let result = run_llm(&retry_prompt).inspect_err(|_| outcome("failed", "llm_error", attempt))?;

        // Extract synthesis JSON
        let draft = if result.get("synthese_marche").is_some() {
            result.clone()
        } else if result.get("draft").is_some() {
            result.get("draft").cloned().unwrap_or(result.clone())
        } else {
            result.clone()
        };

        let synthese = draft.get("synthese_marche")
            .and_then(|v| v.as_str())
            .unwrap_or_default();

        if synthese.len() < 20 {
            crate::debug_log(&format!("[native-synthesis] attempt {}: no synthese_marche in response", attempt + 1));
            last_issues = vec!["synthese_marche_missing_or_empty".to_string()];
            continue;
        }

        // Validate
        let actions_str = serde_json::to_string(
            draft.get("actions_immediates").unwrap_or(&json!([]))
        ).unwrap_or_else(|_| "[]".to_string());

        let validation = crate::mcp_server::dispatch_tool_direct(dd, "validate_synthesis", &json!({
            "run_id": run_id,
            "synthese_marche": synthese,
            "actions_immediates": actions_str,
            "prochaine_analyse": draft.get("prochaine_analyse").and_then(|v| v.as_str()).unwrap_or(""),
            "opportunites_watchlist": draft.get("opportunites_watchlist").and_then(|v| v.as_str()).unwrap_or(""),
            "allocation_enveloppe": draft.get("allocation_enveloppe").cloned().unwrap_or(Value::Null),
        }));

        let valid = validation.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
        if valid {
            outcome("normal", "validated", attempt);
            crate::debug_log(&format!("[native-synthesis] synthesis ({} chars), finalizing", synthese.len()));
            let finalize = crate::mcp_server::dispatch_tool_direct(dd, "finalize_report", &json!({"run_id": run_id}));
            if let Some(err) = finalize.get("error") {
                return Err(anyhow::anyhow!("synthesis_finalize_failed:{err}"));
            }
            let committed = commit_synthesis_report(run_id, data_dir)?;
            line_memory_flush_now();
            return match committed {
                Some(_) => Ok(completed_synthesis_result(run_id)),
                None => Err(anyhow::anyhow!("synthesis_finalize_failed:no finalize draft recorded")),
            };
        }

        // Validation failed — collect issues for retry prompt
        last_draft = Some(draft.clone());
        last_issues = validation
            .get("issues")
            .and_then(|v| v.as_array())
            .map(|arr| arr.iter().filter_map(|v| v.as_str().map(String::from)).collect())
            .unwrap_or_else(|| vec!["validation_failed".to_string()]);

        crate::debug_log(&format!(
            "[native-synthesis] attempt {}: issues: {:?}",
            attempt + 1, last_issues
        ));
    }

    // Retries exhausted without a valid synthesis: the same visible degraded
    // fallback as a codex turn that never finalized (parity).
    crate::debug_log(&format!(
        "[native-synthesis] no valid synthesis after {} attempts: {:?}",
        MAX_RETRIES + 1, last_issues
    ));
    outcome("fallback", "synthesis_not_finalized", MAX_RETRIES);
    merge_mcp_results(run_id, data_dir);
    compose_degraded_synthesis(run_id, last_draft)
}

/// Codex: the model ended its turn without calling `finalize_report`.
fn codex_synthesis_fallback(run_id: &str, turn_result: &Value) -> Result<Value> {
    let agent_text = turn_result.get("agent_text")
        .or_else(|| turn_result.get("text"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let from_text = crate::llm_parsing::extract_json_object(agent_text);
    compose_degraded_synthesis(run_id, from_text)
}

/// Placeholder synthesis when the model produced none we can use. Says so —
/// never dressed up as a real synthesis.
const UNFINALIZED_SYNTHESIS_TEXT: &str = "Synthèse globale non finalisée : je n'ai pas terminé la \
synthèse de cette analyse. Les recommandations par ligne sont complètes et restent valables ; \
relance la synthèse pour obtenir les arbitrages d'ensemble.";

/// The synthesis was NOT finalized by the model (codex turn ended without
/// `finalize_report`, or native retries exhausted). Compose the report from
/// what exists — the validated synthesis if `validate_synthesis` accepted one,
/// else a synthesis JSON found in the model's text, else an explicit
/// placeholder — and mark the run `completed_degraded` so the UI shows it as
/// partial (with « Relancer la synthèse »), never as a normal synthesis.
fn compose_degraded_synthesis(run_id: &str, from_text: Option<Value>) -> Result<Value> {
    crate::run_state_cache::evict(run_id);
    line_memory_flush_now();
    let run_state = crate::load_run_by_id_direct(run_id)?;
    let reco_count = run_state
        .get("pending_recommandations")
        .and_then(|v| v.as_array())
        .map(|a| a.len())
        .unwrap_or(0);
    if reco_count == 0 {
        return Err(anyhow::anyhow!("synthesis_incomplete:no_recommendations_and_finalize_not_called"));
    }
    let has_synthesis = |v: &Value| {
        v.get("synthese_marche").and_then(|s| s.as_str()).is_some_and(|s| s.chars().count() > 20)
    };
    let composed = run_state
        .get("composed_payload")
        .filter(|v| has_synthesis(v))
        .cloned()
        .or(from_text.filter(has_synthesis))
        .unwrap_or_else(|| json!({ "synthese_marche": UNFINALIZED_SYNTHESIS_TEXT }));
    crate::debug_log(&format!(
        "[synthesis-fallback] finalize_report not called for {run_id} — composing a DEGRADED report \
         from {reco_count} recommendations"
    ));
    let draft = json!({
        "synthese_marche": composed.get("synthese_marche").cloned().unwrap_or(json!("")),
        "actions_immediates": composed.get("actions_immediates").cloned().unwrap_or(json!([])),
        "prochaine_analyse": composed.get("prochaine_analyse").cloned().unwrap_or(json!("")),
        "opportunites_watchlist": composed.get("opportunites_watchlist").cloned().unwrap_or(json!("")),
        "allocation_enveloppe": composed.get("allocation_enveloppe").cloned().unwrap_or(Value::Null),
        "llm_utilise": "codex-mcp-partial",
    });
    crate::report::persist_retry_global_synthesis(run_id, &draft)?;
    finalize_as_degraded(
        run_id,
        Ok(completed_synthesis_result(run_id)),
        DegradedReason::SynthesisNotFinalized,
    )
}

// ── Bug B follow-up — line-memory zero-price repair (one-shot) ─────
//
// When Bug B (or any other long-running price-provider outage) leaves a
// ticker with `price_tracking.current_price == 0` AND every
// `signal_history[].price_at_signal == 0`, the prompt renderer happily emits
// `prix: 0.00€` and the LLM concludes "no usable quote", feeding the next
// run's `memory_narrative` with the same conclusion.
//
// `repair_line_memory_zero_prices` walks `line-memory.json` once and tags
// such tickers with `price_data_unavailable: true` so downstream rendering
// (see `build_memory_section` in `llm_prompts.rs`) can skip the "prix au
// signal" line instead of printing a zero. Signal history is preserved as-is
// — only the metadata flag is added.

/// Decide if a single ticker entry is contaminated by an all-zero price
/// history. Caller is responsible for not flagging an entry that is already
/// flagged (re-flagging is a no-op, but skipping is cheaper).
pub(crate) fn ticker_needs_zero_price_repair(entry: &Value) -> bool {
    // Skip entries the LLM hasn't built up history for yet — these are
    // legitimate first-run states (`price_at_signal == current_price`, no
    // contamination).
    let history = match entry.get("signal_history").and_then(|v| v.as_array()) {
        Some(arr) if !arr.is_empty() => arr,
        _ => return false,
    };
    let current_price = entry
        .get("price_tracking")
        .and_then(|pt| pt.get("current_price"))
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    if current_price != 0.0 {
        return false;
    }
    // ALL entries must have price_at_signal == 0 — a single non-zero entry
    // means the chain was healthy at some point, so we let the existing
    // history stand without flagging.
    history.iter().all(|item| {
        item.get("price_at_signal")
            .and_then(|v| v.as_f64())
            .map(|v| v == 0.0)
            .unwrap_or(true)
    })
}

/// Outcome of a repair pass — separates new flags from cleared flags so the
/// Tauri command result is informative (operator can see "0 flagged, 4
/// cleared" instead of just "0").
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ZeroPriceRepairOutcome {
    pub flagged: usize,
    pub cleared: usize,
}

impl ZeroPriceRepairOutcome {
    pub fn changed(&self) -> bool {
        self.flagged > 0 || self.cleared > 0
    }
}

/// One-shot repair. Returns `(flagged, cleared)`. Pure transform on the store
/// value so it can be exercised directly from tests.
///
/// Two branches now:
/// 1. Entry NOT flagged but `ticker_needs_zero_price_repair` matches → set
///    `price_data_unavailable: true`.
/// 2. Entry currently flagged but `ticker_needs_zero_price_repair` no longer
///    matches (prices recovered, history has at least one real
///    `price_at_signal > 0`, or `current_price > 0`) → clear the flag.
///
/// Without branch 2 an operator-triggered `repair_line_memory_local` could
/// never un-flag a ticker that had healed: the auto-clear in
/// `sync_line_memory` only fires when a fresh run happens.
pub fn apply_zero_price_repair(store: &mut Value) -> ZeroPriceRepairOutcome {
    let by_ticker = match store
        .get_mut("by_ticker")
        .and_then(|v| v.as_object_mut())
    {
        Some(m) => m,
        None => return ZeroPriceRepairOutcome::default(),
    };
    let mut outcome = ZeroPriceRepairOutcome::default();
    for (_, entry) in by_ticker.iter_mut() {
        let currently_flagged = entry
            .get("price_data_unavailable")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let needs_flag = ticker_needs_zero_price_repair(entry);
        if currently_flagged {
            if needs_flag {
                // Still contaminated — leave the flag in place (idempotent).
                continue;
            }
            // Recovered — clear the flag so the next prompt build renders
            // prices again.
            if let Some(obj) = entry.as_object_mut() {
                obj.insert("price_data_unavailable".to_string(), Value::Bool(false));
                outcome.cleared += 1;
            }
        } else if needs_flag {
            if let Some(obj) = entry.as_object_mut() {
                obj.insert("price_data_unavailable".to_string(), Value::Bool(true));
                outcome.flagged += 1;
            }
        }
    }
    outcome
}

/// Run the repair against the persisted line-memory store. Always flushes to
/// disk if any tickers were touched, so the change survives a process exit.
pub fn repair_line_memory_zero_prices() -> Result<ZeroPriceRepairOutcome> {
    let mut outcome = ZeroPriceRepairOutcome::default();
    line_memory_patch(|store| {
        outcome = apply_zero_price_repair(store);
    });
    if outcome.changed() {
        line_memory_flush_now();
        crate::debug_log(&format!(
            "repair_line_memory_zero_prices: flagged {} tickers, cleared {} tickers",
            outcome.flagged, outcome.cleared
        ));
    } else {
        crate::debug_log("repair_line_memory_zero_prices: no contaminated tickers found");
    }
    Ok(outcome)
}

/// Startup gate — runs the repair exactly once per install, tracked via the
/// `line_memory_repaired_v1` runtime setting. Errors are swallowed: a repair
/// failure must NOT block the app from booting; the next launch will retry.
pub fn maybe_run_zero_price_repair_at_startup() {
    if crate::runtime_settings::integer_direct("line_memory_repaired_v1", 0) >= 1 {
        return;
    }
    match repair_line_memory_zero_prices() {
        Ok(_) => {
            let _ = crate::runtime_settings::patch(&json!({
                "line_memory_repaired_v1": 1
            }));
        }
        Err(e) => {
            crate::debug_log(&format!(
                "maybe_run_zero_price_repair_at_startup: failed, will retry on next launch: {e}"
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn batch_line(ticker: &str, line_type: &str) -> BatchLine {
        BatchLine { ticker: ticker.into(), nom: format!("{ticker} SA"), line_type: line_type.into(), data: json!({ "ticker": ticker }) }
    }

    /// Every `tool(name=…)` call the codex batch prompt documents must use the
    /// tool's real argument names, with all required ones present. Run
    /// of 2026-12-26: the prompt said `get_line_data(…, ticker=…)` while the
    /// schema requires `line_id` — a whole batch never loaded its data.
    #[test]
    fn batch_prompt_tool_calls_match_the_tool_schemas() {
        let prompt = build_batch_prompt(
            "run-x",
            &[batch_line("MC", "position"), batch_line("ASML", "watchlist")],
        );
        let schemas = crate::mcp_server::tool_definitions_openai();
        let mut checked = 0;
        for schema in &schemas {
            let name = schema["name"].as_str().unwrap_or_default();
            let needle = format!("`{name}(");
            for (start, _) in prompt.match_indices(&needle) {
                let call = &prompt[start + needle.len()..];
                let call = &call[..call.find(")`").expect("documented call is closed")];
                let args: Vec<&str> = call
                    .split(", ")
                    .filter_map(|arg| arg.split_once('=').map(|(k, _)| k.trim()))
                    .collect();
                let props = schema["parameters"]["properties"].as_object().expect("properties");
                for arg in &args {
                    assert!(props.contains_key(*arg), "`{name}` has no `{arg}` argument (prompt: {call})");
                }
                for required in schema["parameters"]["required"].as_array().expect("required") {
                    let required = required.as_str().unwrap_or_default();
                    assert!(args.contains(&required), "`{name}` call misses required `{required}` (prompt: {call})");
                }
                checked += 1;
            }
        }
        assert!(checked >= 1, "the prompt documents the validate_recommendation call");
    }

    /// The data of each line is in the first message, exactly as
    /// `get_line_data` serves it, and what comes before is the same for every
    /// batch of the same kinds (prefix cache).
    #[test]
    fn batch_prompt_carries_the_line_data_after_a_shared_prefix() {
        let a = build_batch_prompt("run-a", &[batch_line("MC", "position")]);
        let b = build_batch_prompt("run-b", &[batch_line("AI", "position"), batch_line("OR", "position")]);
        assert!(a.contains("--- position:MC ---\n{\"ticker\":\"MC\"}"), "{a}");
        assert!(b.contains("--- position:OR ---\n{\"ticker\":\"OR\"}"));
        let shared = a.split("=== Lignes a analyser ===").next().unwrap();
        assert!(b.starts_with(shared), "instructions do not depend on the batch");
        assert!(shared.contains("DEUX lignes"));
    }

    /// Native parity of the data-loading contract: a line whose data cannot be
    /// loaded is failed before any LLM call (the model would otherwise analyse
    /// an error envelope and the validate gate would refuse it anyway).
    #[test]
    fn native_line_data_load_error_is_a_line_failure() {
        let dir = tempfile::tempdir().expect("tempdir");
        let err = load_line_data(dir.path(), "no-such-run", "MC", "position")
            .expect_err("a run without state cannot provide line data");
        assert!(err.to_string().starts_with("line_data_unavailable:"), "{err}");
    }

    // ── P2-63 (2026-05-24) — Pin the wiring between `join_all` returning
    // with at least one completed ticker and the signal-accuracy TTL cache
    // being invalidated.
    //
    // The full path under test:
    //   1. Seed `compute_signal_accuracy()` cache with a known
    //      `SignalAccuracyStats` (1 signal).
    //   2. Write a different `line-memory.json` to disk (5 signals).
    //   3. Call `McpBatchDispatchQueue::join_all` — the unit under test.
    //      With `active_batches=0` and `completed_tickers=["X"]` seeded,
    //      the function short-circuits the recv loop and goes straight to
    //      the tail (final merge + relay-flag flip + invalidation hook).
    //   4. Assert the NEXT `compute_signal_accuracy()` call returns the
    //      NEW 5-signal stats (i.e. the cache was actually dropped).
    //
    // Pairs with `services/signal_accuracy.rs::cache_recomputes_after_invalidate`
    // which pins the same property at the cache layer; this test pins the
    // CALL SITE.

    fn unique_state_dir(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "alfred-p2-63-wiring-{tag}-{}-{}",
            crate::now_epoch_ms(),
            std::process::id()
        ))
    }

    fn write_line_memory_with_n_correct(dir: &std::path::Path, n: usize) {
        std::fs::create_dir_all(dir).expect("create state dir");
        let mut by_ticker = serde_json::Map::new();
        // Shape mirrors `signal_accuracy::tests::entry`: the aggregator
        // counts a ticker as "scored" iff `price_tracking.signal_accuracy`
        // is exactly `"correct"` or `"incorrect"`.
        for i in 0..n {
            by_ticker.insert(
                format!("WIRE_T{i}"),
                json!({
                    "price_tracking": {
                        "last_signal": "ACHAT",
                        "signal_accuracy": "correct",
                        "return_since_signal_pct": 5.0,
                        "current_price": 100.0,
                        "price_at_signal": 100.0,
                    }
                }),
            );
        }
        let store = json!({ "by_ticker": by_ticker });
        std::fs::write(
            dir.join("line-memory.json"),
            serde_json::to_string(&store).unwrap(),
        )
        .expect("write line-memory.json");
    }

    #[test]
    fn join_all_invalidates_signal_accuracy_cache_when_tickers_completed() {
        let _guard = crate::helpers::test_env_lock();
        crate::signal_accuracy::invalidate_signal_accuracy_cache();

        let base = unique_state_dir("invalidate");
        std::env::set_var("ALFRED_STATE_DIR", base.as_os_str());

        // 1. Seed cache with 1 signal.
        write_line_memory_with_n_correct(&base, 1);
        let before = crate::signal_accuracy::compute_signal_accuracy()
            .expect("populate cache");
        assert_eq!(before.total_signals, 1, "preconditions: cache holds 1");

        // 2. Rewrite the file to 5 signals (no invalidate yet).
        write_line_memory_with_n_correct(&base, 5);
        let cached = crate::signal_accuracy::compute_signal_accuracy()
            .expect("read still-cached value");
        assert_eq!(
            cached.total_signals, 1,
            "preconditions: cache still serves the OLD value before join_all"
        );

        // 3. Run the unit under test — `join_all` with one completed
        //    ticker. `active_batches` is 0 so it falls straight to the
        //    tail block (where the invalidation lives).
        let mut q = McpBatchDispatchQueue::for_test("test-run", vec!["WIRE_T0".to_string()]);
        let completed = q.join_all().expect("join_all ok");
        assert_eq!(completed, vec!["WIRE_T0".to_string()]);

        // 4. Cache must now reflect the on-disk 5-signal state.
        let after = crate::signal_accuracy::compute_signal_accuracy()
            .expect("read after join_all");
        assert_eq!(
            after.total_signals, 5,
            "join_all must invalidate the signal-accuracy cache when \
             completed_tickers is non-empty"
        );

        // Cleanup
        crate::signal_accuracy::invalidate_signal_accuracy_cache();
        std::env::remove_var("ALFRED_STATE_DIR");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn join_all_preserves_cache_when_no_tickers_completed() {
        // Symmetric guard: a run where every batch failed (no completed
        // tickers) MUST NOT invalidate — the on-disk file wasn't touched
        // and invalidating would just force a pointless re-read.
        let _guard = crate::helpers::test_env_lock();
        crate::signal_accuracy::invalidate_signal_accuracy_cache();

        let base = unique_state_dir("preserve");
        std::env::set_var("ALFRED_STATE_DIR", base.as_os_str());

        write_line_memory_with_n_correct(&base, 2);
        let before = crate::signal_accuracy::compute_signal_accuracy()
            .expect("populate cache");
        assert_eq!(before.total_signals, 2);

        // Rewrite file to 9 signals — cache still serves OLD (2) because
        // no invalidate happened yet.
        write_line_memory_with_n_correct(&base, 9);

        // join_all with EMPTY completed_tickers — the invalidation branch
        // must NOT fire.
        let mut q = McpBatchDispatchQueue::for_test("test-run", Vec::new());
        let completed = q.join_all().expect("join_all ok");
        assert!(completed.is_empty(), "no completed tickers expected");

        // Cache should still hold the OLD value.
        let after = crate::signal_accuracy::compute_signal_accuracy()
            .expect("read after empty join_all");
        assert_eq!(
            after.total_signals, 2,
            "join_all with zero completed tickers must NOT invalidate the cache"
        );

        // Cleanup
        crate::signal_accuracy::invalidate_signal_accuracy_cache();
        std::env::remove_var("ALFRED_STATE_DIR");
        let _ = std::fs::remove_dir_all(&base);
    }

    // ── join_all never blocks forever (run 01a297ab1294) ─────────────

    /// Run `q.join_all()` on a helper thread and give it `limit` to return.
    fn join_all_within(
        mut q: McpBatchDispatchQueue,
        limit: std::time::Duration,
    ) -> std::result::Result<Vec<String>, String> {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            tx.send(q.join_all().map_err(|e| e.to_string())).ok();
        });
        rx.recv_timeout(limit).expect("join_all blocked past its limit")
    }

    fn unique_run(tag: &str) -> String {
        format!("join-{tag}-{}", crate::helpers::now_epoch_ms())
    }

    #[test]
    fn join_all_returns_when_a_batch_thread_panics() {
        let _guard = crate::helpers::test_env_lock();
        let mut q = McpBatchDispatchQueue::for_test(&unique_run("panic"), Vec::new());
        q.spawn_batch(vec!["OK_T".into()], std::time::Duration::from_secs(600), || {
            Ok(vec!["OK_T".to_string()])
        });
        q.spawn_batch(vec!["PANIC_T".into()], std::time::Duration::from_secs(600), || {
            panic!("simulated batch crash")
        });
        let completed = join_all_within(q, std::time::Duration::from_secs(10))
            .expect("a dead batch is a failed batch, not a join_all error");
        assert_eq!(completed, vec!["OK_T".to_string()]);
    }

    #[test]
    fn join_all_stops_waiting_when_the_run_is_cancelled() {
        let _guard = crate::helpers::test_env_lock();
        let run_id = unique_run("cancel");
        let op_id = format!("op-{run_id}");
        let mut q = McpBatchDispatchQueue::for_test(&run_id, Vec::new());
        let release = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let r = std::sync::Arc::clone(&release);
        q.spawn_batch(vec!["HANG_T".into()], std::time::Duration::from_secs(600), move || {
            while !r.load(Ordering::Relaxed) {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Ok(vec!["HANG_T".to_string()])
        });
        let canceller = {
            let (op, run) = (op_id.clone(), run_id.clone());
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(300));
                crate::analysis_ops::test_register_and_trip_cancel_flag(&op, &run);
            })
        };
        let outcome = join_all_within(q, std::time::Duration::from_secs(10));
        canceller.join().unwrap();
        release.store(true, Ordering::Relaxed);
        crate::analysis_ops::test_clear_cancel_flag(&op_id);

        let err = outcome.expect_err("cancelled join_all must report the abort");
        assert!(err.starts_with("run_aborted:"), "{err}");
    }

    #[test]
    fn join_all_gives_up_after_the_wait_budget() {
        let _guard = crate::helpers::test_env_lock();
        // Abandoning past the budget moves the process-wide interrupt epoch.
        let _epoch = crate::llm_backend::interrupt_test_lock();
        let mut q = McpBatchDispatchQueue::for_test(&unique_run("budget"), Vec::new());
        let release = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let r = std::sync::Arc::clone(&release);
        q.spawn_batch(vec!["SLOW_T".into()], std::time::Duration::from_millis(100), move || {
            while !r.load(Ordering::Relaxed) {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Ok(vec!["SLOW_T".to_string()])
        });
        let outcome = join_all_within(q, std::time::Duration::from_secs(10));
        release.store(true, Ordering::Relaxed);
        assert_eq!(outcome, Ok(Vec::new()), "the stuck batch is abandoned as failed");
    }

    #[test]
    fn join_all_records_run_fatal_batch_errors_only() {
        let _guard = crate::helpers::test_env_lock();
        let fatal_run = unique_run("fatal");
        let mut q = McpBatchDispatchQueue::for_test(&fatal_run, Vec::new());
        q.spawn_batch(vec!["A".into()], std::time::Duration::from_secs(600), || {
            Err(anyhow::anyhow!("llm_model_unavailable:the AI model 'gpt-5.5' is not available"))
        });
        assert_eq!(join_all_within(q, std::time::Duration::from_secs(10)), Ok(Vec::new()));
        assert!(
            take_run_fatal_llm_error(&fatal_run)
                .expect("run-fatal error recorded")
                .starts_with("llm_model_unavailable:")
        );

        let transient_run = unique_run("transient");
        let mut q = McpBatchDispatchQueue::for_test(&transient_run, Vec::new());
        q.spawn_batch(vec!["B".into()], std::time::Duration::from_secs(600), || {
            Err(anyhow::anyhow!("stream disconnected before completion"))
        });
        assert_eq!(join_all_within(q, std::time::Duration::from_secs(10)), Ok(Vec::new()));
        assert_eq!(take_run_fatal_llm_error(&transient_run), None);
    }

    // ── Signal vocabulary parity (watchlist verdict frame) ──────────────
    //
    // Per line kind, the signal set rendered by the native line prompt, the
    // codex batch prompt and the shared `LineSchemaFrame` (codex MCP + repair
    // builders) must be exactly the set `validate_recommendation` accepts —
    // a watchlist verdict the prompt asks for and the validator rejected cost
    // two retries per watchlist line on every native run.

    /// The `|`-separated values after the first `signal:` occurrence in
    /// `prompt` (up to the end of that line).
    fn signal_set_in(prompt: &str) -> Vec<String> {
        let line = prompt
            .lines()
            .find(|l| l.trim_start().starts_with("- signal:"))
            .unwrap_or_else(|| panic!("no signal line in prompt:\n{prompt}"));
        line.split_once("signal:")
            .unwrap()
            .1
            .split('|')
            .map(|v| v.trim().to_string())
            .collect()
    }

    fn rec_with_signal(line_id: &str, signal: &str) -> Value {
        let verdict = crate::llm_prompts::watchlist_verdict_for_signal(signal).unwrap_or("");
        json!({
            "line_id": line_id,
            "signal": signal,
            "verdict_validation": verdict,
            "conviction": "moderee",
            "synthese": "x".repeat(120),
            "analyse_technique": "t", "analyse_fondamentale": "f", "analyse_sentiment": "s",
            "raisons_principales": ["a", "b"],
            "action_recommandee": "plan",
            "deep_news_summary": "n",
        })
    }

    #[test]
    fn signal_sets_are_identical_across_prompts_and_validator_per_line_kind() {
        use crate::llm_prompts::{line_signals, LineSchemaFrame};
        for (line_type, watchlist) in [("position", false), ("watchlist", true)] {
            let expected: Vec<String> = line_signals(watchlist).iter().map(|s| s.to_string()).collect();
            let other: Vec<&str> = line_signals(!watchlist).to_vec();

            let frame: Vec<String> = LineSchemaFrame::for_line(watchlist)
                .signal_enum
                .split('|')
                .map(str::to_string)
                .collect();
            assert_eq!(frame, expected, "{line_type}: LineSchemaFrame (codex MCP + repair builders)");

            let native = build_native_line_prompt("r", "MC", "LVMH", line_type, &json!({}));
            assert_eq!(signal_set_in(&native), expected, "{line_type}: native line prompt");

            let batch = build_batch_prompt(
                "r",
                &[batch_line("MC", line_type)],
            );
            let rules = batch.split("Vocabulaire par type de ligne :").nth(1).expect("rules section");
            assert_eq!(signal_set_in(rules), expected, "{line_type}: codex batch prompt");

            let line_id = format!("{line_type}:MC");
            for signal in &expected {
                let (hard, soft) = crate::mcp_server::classify_recommendation_issues(&rec_with_signal(&line_id, signal));
                assert!(hard.is_empty(), "{line_id} {signal} must validate: {hard:?}");
                assert!(!soft.contains(&"verdict_validation_mismatch".to_string()), "{line_id} {signal}: {soft:?}");
            }
            for signal in other {
                let (hard, _) = crate::mcp_server::classify_recommendation_issues(&rec_with_signal(&line_id, signal));
                assert_eq!(hard, vec!["invalid_signal".to_string()], "{line_id} must reject {signal}");
            }
        }
    }

    #[test]
    fn watchlist_verdict_mismatch_is_a_soft_warning_only() {
        let mut rec = rec_with_signal("watchlist:ASML", "SURVEILLER");
        rec["verdict_validation"] = json!("valide");
        let (hard, soft) = crate::mcp_server::classify_recommendation_issues(&rec);
        assert!(hard.is_empty(), "{hard:?}");
        assert!(soft.contains(&"verdict_validation_mismatch".to_string()));
    }

    #[test]
    fn codex_batch_prompt_renders_only_the_line_kinds_present() {
        let held = build_batch_prompt("r", &[batch_line("MC", "position")]);
        assert!(!held.contains("ENTRER"), "no watchlist frame for a held-only batch");
        assert!(!held.contains("verdict_validation:"));

        let mixed = build_batch_prompt(
            "r",
            &[batch_line("MC", "position"), batch_line("ASML", "watchlist")],
        );
        assert!(mixed.contains(crate::llm_prompts::WATCHLIST_FRAMING_INTRO));
        assert!(mixed.contains("ENTRER | ACHAT_SUR_REPLI | SURVEILLER | ECARTER"));
        assert!(mixed.contains("ACHAT_FORT | ACHAT | RENFORCEMENT"));
        assert!(mixed.contains("verdict_validation: valide | a_surveiller | ecartee"));
    }

    // Stop (2026-12): once the run is cancelled, a native line issues no
    // further LLM call — checked before every attempt, so the error is
    // `run_aborted` (never an LLM / transport error).
    #[test]
    fn native_line_issues_no_llm_call_after_stop() {
        let run_id = "run-native-stop-test";
        let op_id = "op-native-stop-test";
        crate::analysis_ops::test_register_and_trip_cancel_flag(op_id, run_id);
        let dir = std::env::temp_dir().join("alfred-native-stop-test");
        let line = run_native_line_analysis(run_id, "ACME", "Acme Corp", "position", &json!({}), &dir, None);
        crate::analysis_ops::test_clear_cancel_flag(op_id);
        let err = line.expect_err("a stopped run analyses no line").to_string();
        assert!(err.starts_with("run_aborted"), "{err}");
    }
}
