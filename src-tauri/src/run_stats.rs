//! Run statistics — collected from MCP progress JSONL + Codex notifications.
//! Aggregated at run end and persisted to run_state.

use std::path::PathBuf;

use serde_json::{json, Value};

/// Aggregate statistics from the MCP progress JSONL file.
pub fn aggregate_from_progress_file(data_dir: &str, run_id: &str) -> Value {
    let path = PathBuf::from(data_dir)
        .join("runtime-state")
        .join(format!("{run_id}_mcp_progress.jsonl"));

    if !path.exists() {
        return json!({"error": "no_progress_file"});
    }

    let content = match std::fs::read_to_string(&path) {
        Ok(c) => c,
        Err(_) => return json!({"error": "read_failed"}),
    };

    let mut lines_analyzed = 0u32;
    let mut validation_passes = 0u32;
    let mut validation_failures = 0u32;
    let mut deep_news_persisted = 0u32;
    let mut deep_news_banned = 0u32;
    let mut fundamentals_persisted = 0u32;
    let mut insights_persisted = 0u32;
    let mut web_searches = 0u32;
    let mut reasoning_steps = 0u32;
    let mut total_progress_events = 0u32;
    let mut tickers_done: Vec<String> = Vec::new();
    let mut signals: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
    let mut first_event_ts = String::new();
    let mut last_event_ts = String::new();
    let mut tokens = TokenTally::default();
    let mut token_updates = 0u32;
    let mut last_rate_limit_pct = 0u64;

    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() { continue; }
        let event: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        total_progress_events += 1;

        let ts = event.get("at").and_then(|v| v.as_str()).unwrap_or("").to_string();
        if !ts.is_empty() {
            if first_event_ts.is_empty() { first_event_ts = ts.clone(); }
            last_event_ts = ts;
        }

        let event_type = event.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let status = event.get("status").and_then(|v| v.as_str()).unwrap_or("");
        let progress = event.get("progress").and_then(|v| v.as_str()).unwrap_or("");

        match event_type {
            "line_done" => {
                lines_analyzed += 1;
                validation_passes += 1;
                let ticker = event.get("ticker").and_then(|v| v.as_str()).unwrap_or("").to_string();
                if !ticker.is_empty() { tickers_done.push(ticker); }
                let signal = event.get("recommendation")
                    .and_then(|r| r.get("signal"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("?")
                    .to_string();
                *signals.entry(signal).or_insert(0) += 1;
            }
            "line_progress" => {
                if status == "repairing" {
                    validation_failures += 1;
                }
                // Count tool calls from progress text (Codex + native patterns)
                if progress.contains("persisting fundamentals") || progress.contains("persist_extracted_fundamentals") { fundamentals_persisted += 1; }
                if progress.contains("sharing insights") || progress.contains("persist_shared_insights") { insights_persisted += 1; }
                if progress.contains("caching deep news") || progress.contains("persist_deep_news") { deep_news_persisted += 1; }
                if progress.contains("banning noise") || progress.contains("ban_deep_news") { deep_news_banned += 1; }
                // Count activity from streaming progress
                if progress.contains("searching:") || progress.contains("web search") || progress.contains("searching the web") { web_searches += 1; }
                if progress.contains("analyzing data") || progress.contains("evaluating") || progress.contains("assessing") || progress.contains("thinking:") {
                    reasoning_steps += 1;
                }
            }
            "token_usage" => {
                tokens.add(&event);
                token_updates += 1;
            }
            "rate_limit" => {
                let pct = event.get("used_pct").and_then(|v| v.as_str())
                    .and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
                if pct > last_rate_limit_pct { last_rate_limit_pct = pct; }
            }
            _ => {}
        }
    }

    json!({
        "lines_analyzed": lines_analyzed,
        "tickers_done": tickers_done,
        "validation": {
            "passes": validation_passes,
            "failures": validation_failures,
            "retry_rate_pct": if validation_passes + validation_failures > 0 {
                validation_failures * 100 / (validation_passes + validation_failures)
            } else { 0 },
        },
        "collective_memory": {
            "deep_news_persisted": deep_news_persisted,
            "deep_news_banned": deep_news_banned,
            "fundamentals_persisted": fundamentals_persisted,
            "insights_persisted": insights_persisted,
        },
        "codex_activity": {
            "web_searches": web_searches,
            "reasoning_steps": reasoning_steps,
            "total_progress_events": total_progress_events,
        },
        "token_usage": tokens.summary(token_updates, last_rate_limit_pct),
        "llm_engine": tokens.engine(),
        "narration_tokens": tokens.narration.summary(),
        "signals": signals,
        "timing": {
            "first_event": first_event_ts,
            "last_event": last_event_ts,
        },
    })
}

// ── Telemetry events (writer) ──

/// `mode` of run-narration token events (see `NarrationTally`).
pub const NARRATION_MODE: &str = "narration";

/// JSONL progress event for a telemetry label (`tokens:` / `rate_limit:`),
/// read back by `aggregate_from_progress_file`. `mode` tells the aggregator
/// how to total: `native` = one event per call (summed), `codex` =
/// cumulative per app-server thread (`stream`; max per stream, summed across
/// streams), `narration` = run-narration toasts (separate bucket).
/// `auth_kind` / `model` record the engine that served it.
pub fn telemetry_progress_event(label: &str, mode: &str) -> Value {
    match crate::llm_backend::TokenTelemetry::parse(label) {
        Some(t) => json!({
            "type": "token_usage",
            "mode": mode,
            "total": t.total,
            "input": t.input,
            "output": t.output,
            "stream": t.stream,
            "auth_kind": t.auth_kind,
            "model": t.model,
        }),
        None => json!({
            "type": "rate_limit",
            "used_pct": label.trim_start_matches("rate_limit:").trim_end_matches('%'),
        }),
    }
}

/// Append a telemetry label of `run_id` to its progress JSONL
/// (`<data_dir>/runtime-state/<run_id>_mcp_progress.jsonl`). Best-effort:
/// statistics never fail a run.
pub fn append_telemetry_event(data_dir: &std::path::Path, run_id: &str, label: &str, mode: &str) {
    use std::io::Write;
    let path = data_dir.join("runtime-state").join(format!("{run_id}_mcp_progress.jsonl"));
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let event = telemetry_progress_event(label, mode);
        let _ = writeln!(file, "{}", serde_json::to_string(&event).unwrap_or_default());
    }
}

// ── Token accounting ──
//
// Both engines report "tokens consumed by the run":
// - native (`mode: "native"`): one event per completed LLM call → summed.
// - codex (`mode: "codex"`, and legacy untagged events): each app-server
//   thread reports its CUMULATIVE usage → max per thread (`stream`), then
//   summed across threads. Batches run on parallel threads, so a single
//   max over the whole run under-counted codex runs. Legacy events carry no
//   stream and share one bucket (the former max behaviour).

#[derive(Default, Clone, Copy)]
struct Counts {
    total: u64,
    input: u64,
    output: u64,
}

impl Counts {
    fn of(event: &Value) -> Self {
        let n = |k: &str| event.get(k).and_then(|v| v.as_u64()).unwrap_or(0);
        Self { total: n("total"), input: n("input"), output: n("output") }
    }
    fn add(&mut self, o: Counts) {
        self.total += o.total;
        self.input += o.input;
        self.output += o.output;
    }
    fn max(&mut self, o: Counts) {
        self.total = self.total.max(o.total);
        self.input = self.input.max(o.input);
        self.output = self.output.max(o.output);
    }
}

/// Run-narration tokens (cosmetic toasts), kept OUT of the run's analysis
/// totals and engine: one event per direct call (no stream → summed) or a
/// codex thread's cumulative usage (stream → max per thread, summed).
#[derive(Default)]
struct NarrationTally {
    direct: Counts,
    direct_calls: u32,
    by_stream: std::collections::BTreeMap<String, Counts>,
    models: std::collections::BTreeSet<String>,
}

impl NarrationTally {
    fn add(&mut self, counts: Counts, stream: String, model: String) {
        if stream.is_empty() {
            self.direct.add(counts);
            self.direct_calls += 1;
        } else {
            self.by_stream.entry(stream).or_default().max(counts);
        }
        if !model.is_empty() {
            self.models.insert(model);
        }
    }

    fn summary(&self) -> Value {
        let mut all = self.direct;
        for c in self.by_stream.values() {
            all.add(*c);
        }
        json!({
            "total_tokens": all.total,
            "input_tokens": all.input,
            "output_tokens": all.output,
            "calls": self.direct_calls as usize + self.by_stream.len(),
            "models": self.models.iter().collect::<Vec<_>>(),
        })
    }
}

#[derive(Default)]
struct TokenTally {
    native: Counts,
    codex_by_stream: std::collections::BTreeMap<String, Counts>,
    auth_kinds: std::collections::BTreeSet<String>,
    models: std::collections::BTreeSet<String>,
    narration: NarrationTally,
}

impl TokenTally {
    fn add(&mut self, event: &Value) {
        let counts = Counts::of(event);
        let text = |k: &str| event.get(k).and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        if text("mode") == NARRATION_MODE {
            self.narration.add(counts, text("stream"), text("model"));
            return;
        }
        if text("mode") == "native" {
            self.native.add(counts);
        } else {
            self.codex_by_stream.entry(text("stream")).or_default().max(counts);
        }
        for (set, value) in [(&mut self.auth_kinds, text("auth_kind")), (&mut self.models, text("model"))] {
            if !value.is_empty() {
                set.insert(value);
            }
        }
    }

    fn codex(&self) -> Counts {
        let mut sum = Counts::default();
        for c in self.codex_by_stream.values() {
            sum.add(*c);
        }
        sum
    }

    fn summary(&self, token_updates: u32, last_rate_limit_pct: u64) -> Value {
        let codex = self.codex();
        let mut all = self.native;
        all.add(codex);
        json!({
            "total_tokens": all.total,
            "input_tokens": all.input,
            "output_tokens": all.output,
            "token_updates": token_updates,
            "rate_limit_pct": last_rate_limit_pct,
            "model": self.model_label(),
            "cost_eur": compute_cost_eur(all.input, all.output),
            // Per-engine sub-totals (same "consumed by the run" meaning).
            "native_total_tokens": self.native.total,
            "codex_total_tokens": codex.total,
            "codex_threads": self.codex_by_stream.keys().filter(|k| !k.is_empty()).count(),
        })
    }

    /// Models the provider reported, joined (`null` when no event named one:
    /// runs recorded before engine fields existed).
    fn model_label(&self) -> Value {
        if self.models.is_empty() {
            Value::Null
        } else {
            json!(self.models.iter().cloned().collect::<Vec<_>>().join(", "))
        }
    }

    /// Engine that actually served the run, from the token events:
    /// `backend` codex | native | mixed, `auth_kind` codex-oauth |
    /// codex-apikey | siwc | apikey | mixed, `model`. `null` when no event
    /// carried engine fields.
    fn engine(&self) -> Value {
        if self.auth_kinds.is_empty() && self.models.is_empty() {
            return Value::Null;
        }
        let backends: std::collections::BTreeSet<&str> = self
            .auth_kinds
            .iter()
            .map(|k| if k.starts_with("codex-") { "codex" } else { "native" })
            .collect();
        let single = |set: Vec<String>| match set.len() {
            0 => Value::Null,
            1 => json!(set[0]),
            _ => json!("mixed"),
        };
        json!({
            "backend": single(backends.iter().map(|b| b.to_string()).collect()),
            "auth_kind": single(self.auth_kinds.iter().cloned().collect()),
            "model": self.model_label(),
            "auth_kinds": self.auth_kinds.iter().collect::<Vec<_>>(),
            "models": self.models.iter().collect::<Vec<_>>(),
        })
    }
}

// ── Cost exposure for the report footer ──
//
// GPT-5 published pricing (2025): $1.25 per 1M input tokens, $10 per 1M
// output tokens. Conversion rate USD→EUR defaults to 0.92 (broad mid-2025
// average) and is overridable via `ALFRED_USD_TO_EUR` for users on
// different rate desks.
const GPT5_USD_PER_INPUT_M: f64 = 1.25;
const GPT5_USD_PER_OUTPUT_M: f64 = 10.0;
const DEFAULT_USD_TO_EUR: f64 = 0.92;

/// Compute the EUR cost for a given pair of token counts using GPT-5
/// pricing and the resolved USD→EUR rate. Returns `0.0` when no tokens
/// were used.
pub fn compute_cost_eur(input_tokens: u64, output_tokens: u64) -> f64 {
    if input_tokens == 0 && output_tokens == 0 {
        return 0.0;
    }
    let usd_to_eur = std::env::var("ALFRED_USD_TO_EUR")
        .ok()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|r| r.is_finite() && *r > 0.0)
        .unwrap_or(DEFAULT_USD_TO_EUR);
    let input_usd = (input_tokens as f64) * GPT5_USD_PER_INPUT_M / 1_000_000.0;
    let output_usd = (output_tokens as f64) * GPT5_USD_PER_OUTPUT_M / 1_000_000.0;
    (input_usd + output_usd) * usd_to_eur
}

/// Persist stats to run_state. Called at run end (success or failure).
pub fn persist_to_run_state(run_id: &str, stats: &Value) {
    let _ = crate::patch_run_state_direct_with(run_id, |rs| {
        if let Some(obj) = rs.as_object_mut() {
            obj.insert("run_statistics".to_string(), stats.clone());
            // Top-level copy: the engine that served the run (backend, auth
            // kind, model) — read by the run index to compare engines.
            if let Some(engine) = stats.get("llm_engine").filter(|e| !e.is_null()) {
                obj.insert("llm_engine".to_string(), engine.clone());
            }
        }
    });
}

/// Collect and persist all stats for a run. Call from analysis_ops on finalization.
pub fn collect_and_persist(run_id: &str, data_dir: &str) {
    let stats = aggregate_from_progress_file(data_dir, run_id);
    crate::debug_log(&format!(
        "[run-stats] {}: lines={} validation={}/{}({}% retry) deep_news=+{} banned=+{} web={}",
        run_id,
        stats.get("lines_analyzed").and_then(|v| v.as_u64()).unwrap_or(0),
        stats.get("validation").and_then(|v| v.get("passes")).and_then(|v| v.as_u64()).unwrap_or(0),
        stats.get("validation").and_then(|v| v.get("failures")).and_then(|v| v.as_u64()).unwrap_or(0),
        stats.get("validation").and_then(|v| v.get("retry_rate_pct")).and_then(|v| v.as_u64()).unwrap_or(0),
        stats.get("collective_memory").and_then(|v| v.get("deep_news_persisted")).and_then(|v| v.as_u64()).unwrap_or(0),
        stats.get("collective_memory").and_then(|v| v.get("deep_news_banned")).and_then(|v| v.as_u64()).unwrap_or(0),
        stats.get("codex_activity").and_then(|v| v.get("web_searches")).and_then(|v| v.as_u64()).unwrap_or(0),
    ));
    persist_to_run_state(run_id, &stats);
}
