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
    let mut calls = CallTally::default();
    let mut memory_writes = MemoryWriteTally::default();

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
                // Count activity from streaming progress
                if progress.contains("searching:") || progress.contains("web search") || progress.contains("searching the web") { web_searches += 1; }
                if progress.contains("analyzing data") || progress.contains("evaluating") || progress.contains("assessing") || progress.contains("thinking:") {
                    reasoning_steps += 1;
                }
            }
            "token_usage" => {
                tokens.add(&event);
                calls.add_call(&event);
                token_updates += 1;
            }
            LLM_RETRY_EVENT => calls.add_retry(&event),
            MEMORY_WRITE_EVENT => memory_writes.add(&event),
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
        "collective_memory": memory_writes.summary(),
        "codex_activity": {
            "web_searches": web_searches,
            "reasoning_steps": reasoning_steps,
            "total_progress_events": total_progress_events,
        },
        "token_usage": tokens.summary(token_updates, last_rate_limit_pct),
        "llm_retries": calls.retries_summary(),
        "per_line": calls.per_line_summary(),
        "synthesis_llm": calls.synthesis_summary(),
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

/// Progress-event type of one retried LLM request (`retry:` label).
pub const LLM_RETRY_EVENT: &str = "llm_retry";

/// Pseudo-ticker of the native synthesis call in telemetry events.
pub const SYNTHESIS_LINE: &str = "__synthesis__";

/// JSONL progress event for a telemetry label (`tokens:` / `retry:` /
/// `rate_limit:`), read back by `aggregate_from_progress_file`. `mode` tells
/// the aggregator how to total: `native` = one event per call (summed),
/// `codex` = cumulative per app-server thread (`stream`; max per stream,
/// summed across streams), `narration` = run-narration toasts (separate
/// bucket). `line` (native only) is the ticker the call analysed, or
/// `SYNTHESIS_LINE`; `auth_kind` / `model` record the engine that served it.
pub fn telemetry_progress_event(label: &str, mode: &str, line: Option<&str>) -> Value {
    let mut event = if let Some(t) = crate::llm_backend::TokenTelemetry::parse(label) {
        json!({
            "type": "token_usage",
            "mode": mode,
            "total": t.total,
            "input": t.input,
            "output": t.output,
            "stream": t.stream,
            "auth_kind": t.auth_kind,
            "model": t.model,
        })
    } else if let Some(reason) = crate::llm_backend::parse_retry_label(label) {
        json!({ "type": LLM_RETRY_EVENT, "mode": mode, "reason": reason })
    } else {
        json!({
            "type": "rate_limit",
            "used_pct": label.trim_start_matches("rate_limit:").trim_end_matches('%'),
        })
    };
    if let Some(line) = line.filter(|l| !l.is_empty()) {
        event["ticker"] = json!(line);
    }
    event
}

/// Append a telemetry label of `run_id` to its progress JSONL
/// (`<data_dir>/runtime-state/<run_id>_mcp_progress.jsonl`). Best-effort:
/// statistics never fail a run.
pub fn append_telemetry_event(data_dir: &std::path::Path, run_id: &str, label: &str, mode: &str) {
    write_telemetry_event(data_dir, run_id, &telemetry_progress_event(label, mode, None));
}

/// `append_telemetry_event` for a call made for one line (native per-line
/// analysis) or the synthesis (`SYNTHESIS_LINE`): feeds `per_line` /
/// `synthesis_llm`.
pub fn append_line_telemetry_event(data_dir: &std::path::Path, run_id: &str, line: &str, label: &str, mode: &str) {
    write_telemetry_event(data_dir, run_id, &telemetry_progress_event(label, mode, Some(line)));
}

fn write_telemetry_event(data_dir: &std::path::Path, run_id: &str, event: &Value) {
    use std::io::Write;
    let path = data_dir.join("runtime-state").join(format!("{run_id}_mcp_progress.jsonl"));
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(file, "{}", serde_json::to_string(event).unwrap_or_default());
    }
}

// ── Collective-memory writes ──

/// Progress-event type of one collective-memory write to the Alfred API
/// (`kind` = `deep_news` | `deep_news_ban` | `fundamentals` | `insights`,
/// `ok` = the server stored it). Written by the `persist_*` / `ban_*` MCP
/// tools AFTER the request, so the run statistics count what the server
/// actually accepted — not attempts.
pub const MEMORY_WRITE_EVENT: &str = "memory_write";

pub fn memory_write_event(kind: &str, ticker: &str, ok: bool) -> Value {
    json!({ "type": MEMORY_WRITE_EVENT, "kind": kind, "ticker": ticker, "ok": ok })
}

#[derive(Default)]
struct MemoryWriteTally {
    stored: std::collections::BTreeMap<String, u32>,
    failed: std::collections::BTreeMap<String, u32>,
}

impl MemoryWriteTally {
    fn add(&mut self, event: &Value) {
        let kind = event.get("kind").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let ok = event.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
        let bucket = if ok { &mut self.stored } else { &mut self.failed };
        *bucket.entry(kind).or_insert(0) += 1;
    }

    fn summary(&self) -> Value {
        let stored = |k: &str| self.stored.get(k).copied().unwrap_or(0);
        json!({
            "deep_news_persisted": stored("deep_news"),
            "deep_news_banned": stored("deep_news_ban"),
            "fundamentals_persisted": stored("fundamentals"),
            "insights_persisted": stored("insights"),
            "failed_writes": self.failed.values().sum::<u32>(),
            "failed_by_kind": self.failed,
        })
    }
}

// ── LLM calls and retries ──
//
// One native `token_usage` event = one completed model response, so the
// per-line count includes validation retries and tool rounds. Codex batches
// run many lines on one app-server thread: their usage cannot be split per
// line and only feeds `token_usage` (`codex_threads`).

#[derive(Default, Clone, Copy)]
struct LineCalls {
    llm_calls: u32,
    retries: u32,
    tokens: Counts,
}

impl LineCalls {
    fn summary(&self) -> Value {
        json!({
            "llm_calls": self.llm_calls,
            "retries": self.retries,
            "total_tokens": self.tokens.total,
            "input_tokens": self.tokens.input,
            "output_tokens": self.tokens.output,
        })
    }
}

#[derive(Default)]
struct CallTally {
    by_line: std::collections::BTreeMap<String, LineCalls>,
    retries_by_reason: std::collections::BTreeMap<String, u32>,
}

impl CallTally {
    fn line_of(event: &Value) -> Option<String> {
        let mode = event.get("mode").and_then(|v| v.as_str()).unwrap_or("");
        if mode == NARRATION_MODE {
            return None;
        }
        event.get("ticker").and_then(|v| v.as_str()).filter(|t| !t.is_empty()).map(str::to_string)
    }

    fn add_call(&mut self, event: &Value) {
        if let Some(line) = Self::line_of(event) {
            let entry = self.by_line.entry(line).or_default();
            entry.llm_calls += 1;
            entry.tokens.add(Counts::of(event));
        }
    }

    fn add_retry(&mut self, event: &Value) {
        if event.get("mode").and_then(|v| v.as_str()) == Some(NARRATION_MODE) {
            return;
        }
        let reason = event.get("reason").and_then(|v| v.as_str()).unwrap_or("").to_string();
        *self.retries_by_reason.entry(reason).or_insert(0) += 1;
        if let Some(line) = Self::line_of(event) {
            self.by_line.entry(line).or_default().retries += 1;
        }
    }

    fn retries_summary(&self) -> Value {
        json!({
            "total": self.retries_by_reason.values().sum::<u32>(),
            "by_reason": self.retries_by_reason,
        })
    }

    fn per_line_summary(&self) -> Value {
        let map: serde_json::Map<String, Value> = self
            .by_line
            .iter()
            .filter(|(line, _)| line.as_str() != SYNTHESIS_LINE)
            .map(|(line, calls)| (line.clone(), calls.summary()))
            .collect();
        Value::Object(map)
    }

    fn synthesis_summary(&self) -> Value {
        self.by_line.get(SYNTHESIS_LINE).map(LineCalls::summary).unwrap_or(Value::Null)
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

#[cfg(test)]
mod tests {
    use super::*;

    fn write_events(events: &[Value]) -> (std::path::PathBuf, String) {
        let dir = std::env::temp_dir().join(format!(
            "alfred-run-stats-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(dir.join("runtime-state")).unwrap();
        let body: String = events.iter().map(|e| format!("{e}\n")).collect();
        std::fs::write(dir.join("runtime-state").join("r1_mcp_progress.jsonl"), body).unwrap();
        (dir, "r1".to_string())
    }

    fn tokens(total: u64) -> String {
        crate::llm_backend::TokenTelemetry {
            total, input: total - 100, output: 100, stream: String::new(),
            auth_kind: "siwc".into(), model: "gpt-6.2-sol".into(),
        }
        .label()
    }

    #[test]
    fn native_calls_and_retries_are_counted_per_line() {
        let ev = |line: &str, label: &str| telemetry_progress_event(label, "native", Some(line));
        let (dir, run) = write_events(&[
            // ASML: first answer rejected, second accepted, one 429 retry.
            ev("ASML", &tokens(9000)),
            ev("ASML", &crate::llm_backend::retry_label("status_429")),
            ev("ASML", &tokens(9500)),
            ev("MC", &tokens(8000)),
            ev(SYNTHESIS_LINE, &tokens(30000)),
            telemetry_progress_event(&tokens(700), NARRATION_MODE, None),
            telemetry_progress_event(&crate::llm_backend::retry_label("status_503"), NARRATION_MODE, None),
        ]);
        let stats = aggregate_from_progress_file(dir.to_str().unwrap(), &run);
        assert_eq!(stats["per_line"]["ASML"]["llm_calls"], json!(2));
        assert_eq!(stats["per_line"]["ASML"]["retries"], json!(1));
        assert_eq!(stats["per_line"]["ASML"]["total_tokens"], json!(18500));
        assert_eq!(stats["per_line"]["MC"]["llm_calls"], json!(1));
        assert!(stats["per_line"].get(SYNTHESIS_LINE).is_none(), "synthesis is not a line");
        assert_eq!(stats["synthesis_llm"]["llm_calls"], json!(1));
        assert_eq!(stats["llm_retries"], json!({"total": 1, "by_reason": {"status_429": 1}}), "narration retries excluded");
        assert_eq!(stats["token_usage"]["total_tokens"], json!(9000 + 9500 + 8000 + 30000), "every attempt and the synthesis counted");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn collective_memory_counts_only_writes_the_server_stored() {
        let progress = |text: &str| json!({"type": "line_progress", "ticker": "MC", "status": "analyzing", "progress": text});
        let (dir, run) = write_events(&[
            // Live progress labels are not writes.
            progress("sharing insights\u{2026}"),
            progress("caching deep news\u{2026}"),
            memory_write_event("insights", "MC", true),
            memory_write_event("deep_news", "MC", true),
            memory_write_event("insights", "ASML", false),
            memory_write_event("fundamentals", "ASML", false),
            memory_write_event("deep_news_ban", "MC", true),
        ]);
        let stats = aggregate_from_progress_file(dir.to_str().unwrap(), &run);
        assert_eq!(
            stats["collective_memory"],
            json!({
                "deep_news_persisted": 1,
                "deep_news_banned": 1,
                "fundamentals_persisted": 0,
                "insights_persisted": 1,
                "failed_writes": 2,
                "failed_by_kind": {"fundamentals": 1, "insights": 1},
            })
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn codex_thread_usage_stays_out_of_per_line() {
        let label = crate::llm_backend::TokenTelemetry {
            total: 5000, input: 4900, output: 100, stream: "thr1".into(),
            auth_kind: "codex-oauth".into(), model: "gpt-6.3-astra".into(),
        }
        .label();
        let (dir, run) = write_events(&[telemetry_progress_event(&label, "codex", None)]);
        let stats = aggregate_from_progress_file(dir.to_str().unwrap(), &run);
        assert_eq!(stats["per_line"], json!({}));
        assert_eq!(stats["token_usage"]["codex_total_tokens"], json!(5000));
        let _ = std::fs::remove_dir_all(dir);
    }
}
