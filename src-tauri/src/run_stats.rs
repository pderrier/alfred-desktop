//! Run statistics — collected from MCP progress JSONL + Codex notifications.
//! Aggregated at run end and persisted to run_state.

use std::collections::{BTreeMap, BTreeSet};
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
    let mut lines_checked = 0u32;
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
    let mut batches = BatchTally::default();
    let mut timeline = LineTimeline::default();
    let mut synthesis_outcome = Value::Null;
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
                timeline.done(&event);
                if !ticker.is_empty() { tickers_done.push(ticker); }
                let signal = event.get("recommendation")
                    .and_then(|r| r.get("signal"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("?")
                    .to_string();
                *signals.entry(signal).or_insert(0) += 1;
            }
            LINE_CHECKED_EVENT => lines_checked += 1,
            "line_progress" => {
                if status == "repairing" {
                    validation_failures += 1;
                }
                timeline.progress(&event);
                // Count activity from streaming progress
                if progress.contains("searching:") || progress.contains("web search") || progress.contains("searching the web") { web_searches += 1; }
                if progress.contains("analyzing data") || progress.contains("evaluating") || progress.contains("assessing") || progress.contains("thinking:") {
                    reasoning_steps += 1;
                }
            }
            "token_usage" => {
                tokens.add(&event);
                calls.add_call(&event);
                batches.add(&event);
                token_updates += 1;
            }
            LLM_RETRY_EVENT => calls.add_retry(&event),
            SYNTHESIS_OUTCOME_EVENT => synthesis_outcome = event.clone(),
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
        "lines_checked": lines_checked,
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
        "per_line": per_line_summary(&calls, &batches, &timeline),
        "per_batch": batches.summary(),
        "synthesis_llm": calls.synthesis_summary(&synthesis_outcome),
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

/// Pseudo-ticker of the synthesis call in telemetry events.
pub const SYNTHESIS_LINE: &str = "__synthesis__";

/// Pseudo-ticker of the turns that read the news of the lines whose card may
/// be kept (`services/stable_lines.rs`).
pub const NEWS_CHECK_LINE: &str = "__news_check__";

/// Progress-event type of a line whose card was kept after a light check.
pub const LINE_CHECKED_EVENT: &str = "line_checked";

/// Progress-event type recording how the synthesis ended (see
/// [`append_synthesis_outcome`]).
pub const SYNTHESIS_OUTCOME_EVENT: &str = "synthesis_outcome";

/// Progress text `get_line_data` writes when it serves a line's data: the
/// start of the line's analysis in `per_line.duration_ms`.
pub const LINE_CONTEXT_PROGRESS: &str = "loading context\u{2026}";

/// Progress text `validate_recommendation` writes for each validation
/// attempt (`per_line.validations`).
pub const LINE_VALIDATION_PROGRESS: &str = "validating recommendation\u{2026}";

/// JSONL progress event for a telemetry label (`tokens:` / `retry:` /
/// `rate_limit:`), read back by `aggregate_from_progress_file`. `mode` tells
/// the aggregator how to total: `native` = one event per call (summed),
/// `codex` = cumulative per app-server thread (`stream`; max per stream,
/// summed across streams), `narration` = run-narration toasts (separate
/// bucket). `line` is the ticker a native call analysed, or
/// `SYNTHESIS_LINE` / `NEWS_CHECK_LINE`; `auth_kind` / `model` record the engine that served it.
pub fn telemetry_progress_event(label: &str, mode: &str, line: Option<&str>) -> Value {
    let mut event = if let Some(t) = crate::llm_backend::TokenTelemetry::parse(label) {
        json!({
            "type": "token_usage",
            "mode": mode,
            "total": t.total,
            "input": t.input,
            "output": t.output,
            "cached_input": t.cached_input,
            "last_input": t.last_input,
            "last_output": t.last_output,
            "stream": t.stream,
            "auth_kind": t.auth_kind,
            "model": t.model,
            "at": crate::helpers::now_iso_string(),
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
/// analysis) or the synthesis (`SYNTHESIS_LINE`, both engines): feeds
/// `per_line` / `synthesis_llm`.
pub fn append_line_telemetry_event(data_dir: &std::path::Path, run_id: &str, line: &str, label: &str, mode: &str) {
    write_telemetry_event(data_dir, run_id, &telemetry_progress_event(label, mode, Some(line)));
}

/// `append_telemetry_event` for a codex batch thread analysing `lines`:
/// its token events carry the batch's lines, so `per_batch` and the lines'
/// `per_line` entries can be attributed to the thread.
pub fn append_batch_telemetry_event(data_dir: &std::path::Path, run_id: &str, lines: &[String], label: &str) {
    let mut event = telemetry_progress_event(label, "codex", None);
    if event.get("type").and_then(Value::as_str) == Some("token_usage") {
        event["lines"] = json!(lines);
    }
    write_telemetry_event(data_dir, run_id, &event);
}

/// How the synthesis ended. `path` is `normal` (the model's synthesis was
/// validated and finalized), `fallback` (a report was composed without it:
/// codex never called `finalize_report`, or native accepted a draft still
/// failing validation) or `failed`; `detail` names the exact branch.
pub struct SynthesisOutcome<'a> {
    pub mode: &'a str,
    pub path: &'a str,
    pub detail: &'a str,
    pub attempts: u32,
    pub started: std::time::Instant,
}

/// Record a line whose card was kept (`web`: its news were looked up online).
pub fn append_line_checked(data_dir: &std::path::Path, run_id: &str, ticker: &str, web: bool) {
    write_telemetry_event(
        data_dir,
        run_id,
        &json!({ "type": LINE_CHECKED_EVENT, "ticker": ticker, "web": web, "at": crate::helpers::now_iso_string() }),
    );
}

/// Record the synthesis outcome (read back into `synthesis_llm`).
pub fn append_synthesis_outcome(data_dir: &std::path::Path, run_id: &str, outcome: &SynthesisOutcome) {
    write_telemetry_event(
        data_dir,
        run_id,
        &json!({
            "type": SYNTHESIS_OUTCOME_EVENT,
            "mode": outcome.mode,
            "path": outcome.path,
            "detail": outcome.detail,
            "attempts": outcome.attempts,
            "duration_ms": outcome.started.elapsed().as_millis() as u64,
            "at": crate::helpers::now_iso_string(),
        }),
    );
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
    stored: BTreeMap<String, u32>,
    failed: BTreeMap<String, u32>,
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

// ── Token accounting ──
//
// Every engine reports "tokens consumed by the run":
// - native (`mode: "native"`) and direct narration calls: one event per
//   completed call → summed.
// - codex (`mode: "codex"`, and legacy untagged events) and codex
//   narration: each app-server thread reports its CUMULATIVE usage → max per
//   thread (`stream`), then summed across threads. Batches run on parallel
//   threads, so a single max over the whole run under-counted codex runs.
//   Legacy events carry no stream and share one bucket (the former max
//   behaviour).
// `last_input` (the context one model response re-sent) is never summed:
// its max is the largest context the run sent (`max_context_tokens`).

fn text_of(event: &Value, key: &str) -> String {
    event.get(key).and_then(|v| v.as_str()).unwrap_or("").trim().to_string()
}

fn count_of(event: &Value, key: &str) -> u64 {
    event.get(key).and_then(|v| v.as_u64()).unwrap_or(0)
}

#[derive(Default, Clone, Copy)]
struct Counts {
    total: u64,
    input: u64,
    output: u64,
    cached_input: u64,
}

impl Counts {
    fn of(event: &Value) -> Self {
        Self {
            total: count_of(event, "total"),
            input: count_of(event, "input"),
            output: count_of(event, "output"),
            cached_input: count_of(event, "cached_input"),
        }
    }
    fn add(&mut self, o: Counts) {
        self.total += o.total;
        self.input += o.input;
        self.output += o.output;
        self.cached_input += o.cached_input;
    }
    fn max(&mut self, o: Counts) {
        self.total = self.total.max(o.total);
        self.input = self.input.max(o.input);
        self.output = self.output.max(o.output);
        self.cached_input = self.cached_input.max(o.cached_input);
    }
}

/// Usage of a set of token events, totalled per their semantics: per-call
/// events summed (`direct`), cumulative thread events max'd per `stream`.
#[derive(Default)]
struct Usage {
    direct: Counts,
    direct_calls: u32,
    by_stream: BTreeMap<String, Counts>,
    responses: u32,
    max_context: u64,
}

impl Usage {
    /// Per-call event: native calls, and narration calls made without a
    /// codex thread. Everything else is a codex thread's cumulative usage.
    fn is_per_call(event: &Value) -> bool {
        let mode = text_of(event, "mode");
        mode == "native" || (mode == NARRATION_MODE && text_of(event, "stream").is_empty())
    }

    fn add(&mut self, event: &Value) {
        let counts = Counts::of(event);
        if Self::is_per_call(event) {
            self.direct.add(counts);
            self.direct_calls += 1;
        } else {
            self.by_stream.entry(text_of(event, "stream")).or_default().max(counts);
        }
        self.responses += 1;
        self.max_context = self.max_context.max(count_of(event, "last_input"));
    }

    fn streamed(&self) -> Counts {
        let mut sum = Counts::default();
        for c in self.by_stream.values() {
            sum.add(*c);
        }
        sum
    }

    fn all(&self) -> Counts {
        let mut all = self.direct;
        all.add(self.streamed());
        all
    }

    /// The shared token fields of every usage summary.
    fn token_fields(&self) -> serde_json::Map<String, Value> {
        let all = self.all();
        let mut fields = serde_json::Map::new();
        fields.insert("total_tokens".into(), json!(all.total));
        fields.insert("input_tokens".into(), json!(all.input));
        fields.insert("output_tokens".into(), json!(all.output));
        fields.insert("cached_input_tokens".into(), json!(all.cached_input));
        fields.insert("model_responses".into(), json!(self.responses));
        fields.insert("max_context_tokens".into(), json!(self.max_context));
        fields
    }
}

/// Run-narration tokens (cosmetic toasts), kept OUT of the run's analysis
/// totals and engine.
#[derive(Default)]
struct NarrationTally {
    usage: Usage,
    models: BTreeSet<String>,
}

impl NarrationTally {
    fn add(&mut self, event: &Value) {
        self.usage.add(event);
        let model = text_of(event, "model");
        if !model.is_empty() {
            self.models.insert(model);
        }
    }

    fn summary(&self) -> Value {
        let all = self.usage.all();
        json!({
            "total_tokens": all.total,
            "input_tokens": all.input,
            "output_tokens": all.output,
            "calls": self.usage.direct_calls as usize + self.usage.by_stream.len(),
            "models": self.models.iter().collect::<Vec<_>>(),
        })
    }
}

#[derive(Default)]
struct TokenTally {
    analysis: Usage,
    auth_kinds: BTreeSet<String>,
    models: BTreeSet<String>,
    narration: NarrationTally,
}

impl TokenTally {
    fn add(&mut self, event: &Value) {
        if text_of(event, "mode") == NARRATION_MODE {
            self.narration.add(event);
            return;
        }
        self.analysis.add(event);
        for (set, value) in [(&mut self.auth_kinds, text_of(event, "auth_kind")), (&mut self.models, text_of(event, "model"))] {
            if !value.is_empty() {
                set.insert(value);
            }
        }
    }

    fn summary(&self, token_updates: u32, last_rate_limit_pct: u64) -> Value {
        let all = self.analysis.all();
        let mut summary = self.analysis.token_fields();
        for (key, value) in [
            ("token_updates", json!(token_updates)),
            ("rate_limit_pct", json!(last_rate_limit_pct)),
            ("model", self.model_label()),
            ("cost_eur", json!(compute_cost_eur(all.input, all.cached_input, all.output, self.single_model()))),
            // Per-engine sub-totals (same "consumed by the run" meaning).
            ("native_total_tokens", json!(self.analysis.direct.total)),
            ("codex_total_tokens", json!(self.analysis.streamed().total)),
            ("codex_threads", json!(self.analysis.by_stream.keys().filter(|k| !k.is_empty()).count())),
        ] {
            summary.insert(key.into(), value);
        }
        Value::Object(summary)
    }

    /// The one model that served the analysis (`None` when none or several
    /// were reported) — what the cost estimate prices.
    fn single_model(&self) -> Option<&str> {
        match self.models.len() {
            1 => self.models.iter().next().map(String::as_str),
            _ => None,
        }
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
        let backends: BTreeSet<&str> = self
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

// ── LLM calls per line and retries ──
//
// A token event tagged with a `ticker` was made for that line (native
// per-line calls) or for the synthesis (`SYNTHESIS_LINE`, both engines).
// `llm_calls` counts model responses (validation retries and tool rounds
// included).

#[derive(Default)]
struct LineCalls {
    usage: Usage,
    retries: u32,
    models: BTreeSet<String>,
}

impl LineCalls {
    fn summary(&self) -> serde_json::Map<String, Value> {
        let mut summary = self.usage.token_fields();
        summary.insert("llm_calls".into(), json!(self.usage.responses));
        summary.insert("retries".into(), json!(self.retries));
        summary
    }
}

#[derive(Default)]
struct CallTally {
    by_line: BTreeMap<String, LineCalls>,
    retries_by_reason: BTreeMap<String, u32>,
}

impl CallTally {
    fn line_of(event: &Value) -> Option<String> {
        if text_of(event, "mode") == NARRATION_MODE {
            return None;
        }
        Some(text_of(event, "ticker")).filter(|t| !t.is_empty())
    }

    fn add_call(&mut self, event: &Value) {
        if let Some(line) = Self::line_of(event) {
            let entry = self.by_line.entry(line).or_default();
            entry.usage.add(event);
            let model = text_of(event, "model");
            if !model.is_empty() {
                entry.models.insert(model);
            }
        }
    }

    fn add_retry(&mut self, event: &Value) {
        if text_of(event, "mode") == NARRATION_MODE {
            return;
        }
        let reason = text_of(event, "reason");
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

    /// The synthesis call(s) — tokens, model, rounds — and how the synthesis
    /// ended (`SYNTHESIS_OUTCOME_EVENT`: path, detail, attempts, duration).
    /// `null` when neither was recorded.
    fn synthesis_summary(&self, outcome: &Value) -> Value {
        let calls = self.by_line.get(SYNTHESIS_LINE);
        if calls.is_none() && outcome.is_null() {
            return Value::Null;
        }
        let mut summary = calls.map(LineCalls::summary).unwrap_or_default();
        let models: Vec<&String> = calls.map(|c| c.models.iter().collect()).unwrap_or_default();
        summary.insert("model".into(), if models.is_empty() { Value::Null } else { json!(models.iter().map(|m| m.as_str()).collect::<Vec<_>>().join(", ")) });
        for key in ["mode", "path", "detail", "attempts", "duration_ms"] {
            summary.insert(key.into(), outcome.get(key).cloned().unwrap_or(Value::Null));
        }
        Value::Object(summary)
    }
}

// ── Codex batches ──
//
// A codex batch analyses several lines on one app-server thread whose
// context grows with every tool round, so its usage cannot be split per line:
// it is reported per thread (`per_batch`) and each line points at its
// batch thread(s).

#[derive(Default)]
struct BatchUsage {
    lines: BTreeSet<String>,
    usage: Usage,
    first_context: u64,
}

#[derive(Default)]
struct BatchTally {
    order: Vec<String>,
    by_thread: BTreeMap<String, BatchUsage>,
}

impl BatchTally {
    fn add(&mut self, event: &Value) {
        let Some(lines) = event.get("lines").and_then(Value::as_array) else { return };
        let thread = text_of(event, "stream");
        if !self.by_thread.contains_key(&thread) {
            self.order.push(thread.clone());
        }
        let batch = self.by_thread.entry(thread).or_default();
        if batch.usage.responses == 0 {
            batch.first_context = count_of(event, "last_input");
        }
        batch.usage.add(event);
        batch.lines.extend(lines.iter().filter_map(Value::as_str).map(str::to_string));
    }

    fn threads_of(&self, line: &str) -> Vec<&str> {
        self.order
            .iter()
            .filter(|t| self.by_thread[t.as_str()].lines.contains(line))
            .map(String::as_str)
            .collect()
    }

    fn summary(&self) -> Value {
        let batches: Vec<Value> = self
            .order
            .iter()
            .map(|thread| {
                let batch = &self.by_thread[thread];
                let mut summary = batch.usage.token_fields();
                summary.insert("thread".into(), json!(thread));
                summary.insert("lines".into(), json!(batch.lines));
                summary.insert("first_context_tokens".into(), json!(batch.first_context));
                summary.insert(
                    "tokens_per_line".into(),
                    json!(batch.usage.all().total / (batch.lines.len().max(1) as u64)),
                );
                Value::Object(summary)
            })
            .collect();
        Value::Array(batches)
    }
}

// ── Line timeline ──
//
// From the MCP tool events (both engines): a line's analysis starts when
// `get_line_data` serves its data and ends at its `line_done`. A line
// analysed twice (coverage re-analysis) sums both spans.

#[derive(Default)]
struct LineSpan {
    open_at: Option<i64>,
    duration_ms: i64,
    analyses: u32,
    validations: u32,
}

#[derive(Default)]
struct LineTimeline {
    by_line: BTreeMap<String, LineSpan>,
}

impl LineTimeline {
    fn epoch_ms(event: &Value) -> Option<i64> {
        chrono::DateTime::parse_from_rfc3339(&text_of(event, "at")).ok().map(|t| t.timestamp_millis())
    }

    fn progress(&mut self, event: &Value) {
        let ticker = text_of(event, "ticker");
        if ticker.is_empty() || ticker == SYNTHESIS_LINE {
            return;
        }
        match text_of(event, "progress").as_str() {
            LINE_CONTEXT_PROGRESS => {
                let span = self.by_line.entry(ticker).or_default();
                if span.open_at.is_none() {
                    span.open_at = Self::epoch_ms(event);
                }
            }
            LINE_VALIDATION_PROGRESS => self.by_line.entry(ticker).or_default().validations += 1,
            _ => {}
        }
    }

    fn done(&mut self, event: &Value) {
        let ticker = text_of(event, "ticker");
        if ticker.is_empty() {
            return;
        }
        let span = self.by_line.entry(ticker).or_default();
        span.analyses += 1;
        if let (Some(start), Some(end)) = (span.open_at.take(), Self::epoch_ms(event)) {
            span.duration_ms += (end - start).max(0);
        }
    }
}

/// Per-line statistics: `attribution` `line` (native: the line's own LLM
/// calls and tokens) or `batch` (codex: tokens are the batch thread's, see
/// `per_batch`; `batch_threads` names them), plus — both engines — the
/// line's `duration_ms` (data served → validated), `analyses` and
/// `validations` (validate_recommendation attempts).
fn per_line_summary(calls: &CallTally, batches: &BatchTally, timeline: &LineTimeline) -> Value {
    let mut lines: BTreeSet<&str> = calls.by_line.keys().map(String::as_str).filter(|l| ![SYNTHESIS_LINE, NEWS_CHECK_LINE].contains(l)).collect();
    lines.extend(batches.by_thread.values().flat_map(|b| b.lines.iter().map(String::as_str)));
    lines.extend(timeline.by_line.keys().map(String::as_str));
    let map: serde_json::Map<String, Value> = lines
        .into_iter()
        .map(|line| {
            let mut entry = serde_json::Map::new();
            if let Some(own) = calls.by_line.get(line) {
                entry.insert("attribution".into(), json!("line"));
                entry.extend(own.summary());
            } else {
                let threads = batches.threads_of(line);
                if !threads.is_empty() {
                    entry.insert("attribution".into(), json!("batch"));
                    entry.insert("batch_threads".into(), json!(threads));
                }
            }
            if let Some(span) = timeline.by_line.get(line) {
                entry.insert("duration_ms".into(), json!(span.duration_ms));
                entry.insert("analyses".into(), json!(span.analyses));
                entry.insert("validations".into(), json!(span.validations));
            }
            (line.to_string(), Value::Object(entry))
        })
        .collect();
    Value::Object(map)
}

// ── Cost exposure for the report footer (« Coût estimé ») ──
//
// Published OpenAI pricing, USD per 1M tokens. Conversion rate USD→EUR
// defaults to 0.92 (broad mid-2025 average) and is overridable via
// `ALFRED_USD_TO_EUR` for users on different rate desks.

/// USD per 1M tokens of one model.
struct ModelPricing {
    input: f64,
    /// Prompt-cache hits (`cached_input_tokens`). `None` = no known cached
    /// rate for the model: cached tokens are billed at the full input rate.
    cached_input: Option<f64>,
    output: f64,
}

/// GPT-5 (2025): $1.25 input, $0.125 cached input, $10 output.
const GPT5_PRICING: ModelPricing = ModelPricing { input: 1.25, cached_input: Some(0.125), output: 10.0 };

/// Rates per provider model id (exact match).
const MODEL_PRICING: &[(&str, ModelPricing)] = &[
    ("gpt-5", GPT5_PRICING),
    ("gpt-5-codex", GPT5_PRICING),
    ("gpt-5-mini", ModelPricing { input: 0.25, cached_input: Some(0.025), output: 2.0 }),
];

/// Estimate for a model absent from [`MODEL_PRICING`] (or a run that mixed
/// models): the GPT-5 input/output rates the footer always used. Its cached
/// rate is not known, so cached tokens keep the full input rate — the
/// estimate overstates such runs rather than guessing a discount.
const UNKNOWN_MODEL_PRICING: ModelPricing = ModelPricing { cached_input: None, ..GPT5_PRICING };

const DEFAULT_USD_TO_EUR: f64 = 0.92;

/// USD cost of a run's tokens on `model` (`None` when the run reported no
/// single model). `cached_input` is the part of `input` served from cache.
fn cost_usd(input: u64, cached_input: u64, output: u64, model: Option<&str>) -> f64 {
    let pricing = model
        .and_then(|m| MODEL_PRICING.iter().find(|(id, _)| *id == m))
        .map(|(_, p)| p)
        .unwrap_or(&UNKNOWN_MODEL_PRICING);
    let cached = cached_input.min(input);
    let per_m = |tokens: u64, rate: f64| tokens as f64 * rate / 1_000_000.0;
    per_m(input - cached, pricing.input)
        + per_m(cached, pricing.cached_input.unwrap_or(pricing.input))
        + per_m(output, pricing.output)
}

/// Estimated EUR cost of a run's tokens (see [`cost_usd`]) at the resolved
/// USD→EUR rate. `0.0` when no tokens were used.
pub fn compute_cost_eur(input: u64, cached_input: u64, output: u64, model: Option<&str>) -> f64 {
    if input == 0 && output == 0 {
        return 0.0;
    }
    let usd_to_eur = std::env::var("ALFRED_USD_TO_EUR")
        .ok()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|r| r.is_finite() && *r > 0.0)
        .unwrap_or(DEFAULT_USD_TO_EUR);
    cost_usd(input, cached_input, output, model) * usd_to_eur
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
            total, input: total - 100, output: 100, last_input: total - 100, last_output: 100,
            auth_kind: "siwc".into(), model: "gpt-6.2-sol".into(), ..Default::default()
        }
        .label()
    }

    /// A codex thread's cumulative usage after a response that re-sent
    /// `last_input` tokens of context.
    fn thread_tokens(thread: &str, input: u64, cached: u64, last_input: u64) -> String {
        crate::llm_backend::TokenTelemetry {
            total: input + 100, input, output: 100, cached_input: cached, last_input, last_output: 50,
            stream: thread.into(), auth_kind: "codex-oauth".into(), model: "gpt-6.3-astra".into(),
        }
        .label()
    }

    fn line_event(ticker: &str, progress: &str, at: &str) -> Value {
        json!({"type": "line_progress", "ticker": ticker, "status": "analyzing", "progress": progress, "at": at})
    }

    fn done_event(ticker: &str, at: &str) -> Value {
        json!({"type": "line_done", "ticker": ticker, "at": at, "recommendation": {"signal": "CONSERVER"}})
    }

    /// Cached input is billed at the model's cached-input rate when known;
    /// a model without a known cached rate keeps the full input rate.
    #[test]
    fn cost_prices_cached_input_at_the_models_cached_rate() {
        let close = |a: f64, b: f64| (a - b).abs() < 1e-9;
        // gpt-5: 1M input of which 900k cached → 100k × $1.25 + 900k × $0.125.
        assert!(close(cost_usd(1_000_000, 900_000, 0, Some("gpt-5")), 0.125 + 0.1125));
        assert!(close(cost_usd(0, 0, 1_000_000, Some("gpt-5")), 10.0));
        // No cached tokens: unchanged from the uncached formula.
        assert!(close(cost_usd(1_000_000, 0, 1_000_000, Some("gpt-5")), 11.25));
        // Unknown model (or a mixed run): GPT-5 rates, cached at the FULL
        // input rate (no known cached rate for it).
        assert!(close(cost_usd(1_000_000, 900_000, 0, Some("gpt-6.3-astra")), 1.25));
        assert!(close(cost_usd(1_000_000, 900_000, 0, None), 1.25));
        // cached > input (inconsistent event) never makes the cost negative.
        assert!(cost_usd(100, 500, 0, Some("gpt-5")) >= 0.0);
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
        assert_eq!(stats["per_line"]["ASML"]["attribution"], json!("line"));
        assert_eq!(stats["per_line"]["ASML"]["llm_calls"], json!(2));
        assert_eq!(stats["per_line"]["ASML"]["retries"], json!(1));
        assert_eq!(stats["per_line"]["ASML"]["total_tokens"], json!(18500));
        assert_eq!(stats["per_line"]["ASML"]["max_context_tokens"], json!(9400));
        assert_eq!(stats["per_line"]["MC"]["llm_calls"], json!(1));
        assert!(stats["per_line"].get(SYNTHESIS_LINE).is_none(), "synthesis is not a line");
        assert_eq!(stats["synthesis_llm"]["llm_calls"], json!(1));
        assert_eq!(stats["synthesis_llm"]["model"], json!("gpt-6.2-sol"));
        assert_eq!(stats["llm_retries"], json!({"total": 1, "by_reason": {"status_429": 1}}), "narration retries excluded");
        assert_eq!(stats["token_usage"]["total_tokens"], json!(9000 + 9500 + 8000 + 30000), "every attempt and the synthesis counted");
        assert_eq!(stats["token_usage"]["model_responses"], json!(4), "narration excluded");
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
    fn codex_thread_usage_without_batch_lines_stays_out_of_per_line() {
        let (dir, run) = write_events(&[telemetry_progress_event(&thread_tokens("thr1", 4900, 0, 4900), "codex", None)]);
        let stats = aggregate_from_progress_file(dir.to_str().unwrap(), &run);
        assert_eq!(stats["per_line"], json!({}));
        assert_eq!(stats["per_batch"], json!([]));
        assert_eq!(stats["token_usage"]["codex_total_tokens"], json!(5000));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A real codex run (2026-12-26): each `thread/tokenUsage/updated`
    /// carries the thread's CUMULATIVE usage (12.7k → 26k → 40k …), so a
    /// plain sum of the events read 17.1M input for a 2.48M run. The totals
    /// take the last cumulative value per thread; `last_input` (the context
    /// one response re-sent) gives the context growth; the batch's lines
    /// point at their thread.
    #[test]
    fn codex_batch_usage_is_cumulative_per_thread_and_attributed_to_its_lines() {
        let lines = vec!["CAP".to_string(), "MC".to_string()];
        let batch = |input, cached, last| {
            let mut event = telemetry_progress_event(&thread_tokens("thr-a", input, cached, last), "codex", None);
            event["lines"] = json!(lines);
            event
        };
        let (dir, run) = write_events(&[
            line_event("CAP", LINE_CONTEXT_PROGRESS, "2026-12-26T13:01:36.000Z"),
            batch(12_700, 0, 12_700),
            line_event("CAP", LINE_VALIDATION_PROGRESS, "2026-12-26T13:01:50.000Z"),
            line_event("CAP", LINE_VALIDATION_PROGRESS, "2026-12-26T13:01:55.000Z"),
            batch(26_000, 12_000, 13_300),
            done_event("CAP", "2026-12-26T13:02:06.500Z"),
            line_event("MC", LINE_CONTEXT_PROGRESS, "2026-12-26T13:02:07.000Z"),
            batch(40_500, 25_000, 14_500),
            done_event("MC", "2026-12-26T13:02:37.000Z"),
        ]);
        let stats = aggregate_from_progress_file(dir.to_str().unwrap(), &run);
        let _ = std::fs::remove_dir_all(dir);

        let usage = &stats["token_usage"];
        assert_eq!(usage["input_tokens"], json!(40_500), "last cumulative value, not the 79.2k sum");
        assert_eq!(usage["cached_input_tokens"], json!(25_000));
        assert_eq!(usage["max_context_tokens"], json!(14_500));
        assert_eq!(usage["model_responses"], json!(3));

        let per_batch = stats["per_batch"].as_array().unwrap();
        assert_eq!(per_batch.len(), 1);
        assert_eq!(per_batch[0]["thread"], json!("thr-a"));
        assert_eq!(per_batch[0]["lines"], json!(["CAP", "MC"]));
        assert_eq!(per_batch[0]["first_context_tokens"], json!(12_700));
        assert_eq!(per_batch[0]["model_responses"], json!(3));
        assert_eq!(per_batch[0]["tokens_per_line"], json!(40_600 / 2));

        let cap = &stats["per_line"]["CAP"];
        assert_eq!(cap["attribution"], json!("batch"));
        assert_eq!(cap["batch_threads"], json!(["thr-a"]));
        assert_eq!(cap["duration_ms"], json!(30_500));
        assert_eq!(cap["validations"], json!(2));
        assert_eq!(cap["analyses"], json!(1));
        assert!(cap.get("total_tokens").is_none(), "batch tokens are not split per line");
        assert_eq!(stats["per_line"]["MC"]["duration_ms"], json!(30_000));
    }

    /// A real codex run (2026-12-26): the codex synthesis thread's token
    /// labels were written as `__synthesis__` progress TEXT, so its 302k
    /// tokens were missing from the run total and `synthesis_llm` was null.
    #[test]
    fn codex_synthesis_tokens_and_outcome_fill_synthesis_llm() {
        let synth = |input, last| telemetry_progress_event(&thread_tokens("thr-s", input, 0, last), "codex", Some(SYNTHESIS_LINE));
        let (dir, run) = write_events(&[
            synth(19_400, 19_400),
            synth(39_300, 19_900),
            json!({"type": SYNTHESIS_OUTCOME_EVENT, "mode": "codex", "path": "fallback", "detail": "finalize_report_not_called", "attempts": 1, "duration_ms": 61_000}),
        ]);
        let stats = aggregate_from_progress_file(dir.to_str().unwrap(), &run);
        let _ = std::fs::remove_dir_all(dir);

        let synthesis = &stats["synthesis_llm"];
        assert_eq!(synthesis["input_tokens"], json!(39_300), "cumulative thread usage, max not sum");
        assert_eq!(synthesis["llm_calls"], json!(2));
        assert_eq!(synthesis["max_context_tokens"], json!(19_900));
        assert_eq!(synthesis["model"], json!("gpt-6.3-astra"));
        assert_eq!(synthesis["path"], json!("fallback"));
        assert_eq!(synthesis["detail"], json!("finalize_report_not_called"));
        assert_eq!(synthesis["duration_ms"], json!(61_000));
        assert_eq!(stats["token_usage"]["input_tokens"], json!(39_300), "synthesis counted in the run total");
        assert!(stats["per_line"].get(SYNTHESIS_LINE).is_none());
    }

    #[test]
    fn synthesis_llm_is_null_when_nothing_was_recorded() {
        let (dir, run) = write_events(&[done_event("MC", "2026-12-26T13:02:37.000Z")]);
        let stats = aggregate_from_progress_file(dir.to_str().unwrap(), &run);
        let _ = std::fs::remove_dir_all(dir);
        assert_eq!(stats["synthesis_llm"], Value::Null);
        assert_eq!(stats["per_line"]["MC"], json!({"duration_ms": 0, "analyses": 1, "validations": 0}));
    }

    #[test]
    fn batch_telemetry_event_carries_lines_only_on_token_events() {
        let dir = std::env::temp_dir().join(format!("alfred-run-stats-batch-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("runtime-state")).unwrap();
        let lines = vec!["MC".to_string()];
        append_batch_telemetry_event(&dir, "r2", &lines, &thread_tokens("thr", 10, 0, 10));
        append_batch_telemetry_event(&dir, "r2", &lines, "rate_limit:12%");
        let body = std::fs::read_to_string(dir.join("runtime-state").join("r2_mcp_progress.jsonl")).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let events: Vec<Value> = body.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(events[0]["lines"], json!(["MC"]));
        assert_eq!(events[0]["mode"], json!("codex"));
        assert!(events[1].get("lines").is_none());
    }

    #[test]
    fn codex_label_engine_fields_reach_the_run_engine() {
        let label = crate::llm_backend::TokenTelemetry {
            total: 5000, input: 4900, output: 100, stream: "thr1".into(),
            auth_kind: "codex-oauth".into(), model: "gpt-6.3-astra".into(), ..Default::default()
        }
        .label();
        let (dir, run) = write_events(&[telemetry_progress_event(&label, "codex", None)]);
        let stats = aggregate_from_progress_file(dir.to_str().unwrap(), &run);
        let _ = std::fs::remove_dir_all(dir);
        assert_eq!(stats["llm_engine"]["backend"], json!("codex"));
        assert_eq!(stats["token_usage"]["codex_threads"], json!(1));
    }
}
