//! LLM backend abstraction — dispatches between Codex app-server and native
//! OpenAI API client. Both backends share the same prompts, tools, and parsing.
//!
//! Backend selection: runtime setting `llm_backend` ("codex" | "native").
//! Default: "codex" (preserves existing behavior for installs that never chose).

use anyhow::Result;
use serde_json::{json, Value};
use std::env;
use std::time::Instant;

/// Progress callback: `(bytes_received, line_count, latest_label)`.
pub type ProgressFn = Box<dyn Fn(usize, usize, &str) + Send>;

/// A progress callback shared by several calls (e.g. a line's validation
/// retries): each call gets its own `ProgressFn` via `forward_progress`.
pub type SharedProgressFn = std::sync::Arc<dyn Fn(usize, usize, &str) + Send + Sync>;

/// A `ProgressFn` that forwards to `shared`.
pub fn forward_progress(shared: &SharedProgressFn) -> ProgressFn {
    let shared = shared.clone();
    Box::new(move |bytes, lines, label| shared(bytes, lines, label))
}

/// How many line analyses may call the LLM at once (`line_analysis_concurrency`
/// runtime setting; its schema default and range). Sizes the codex
/// app-server pool and the native per-line gate.
pub fn line_analysis_concurrency() -> usize {
    crate::runtime_setting_integer_direct("line_analysis_concurrency", 6).clamp(1, 12) as usize
}

/// Progress labels that carry LLM telemetry, not human progress text:
/// `tokens:<total>:<input>:<output>…`, `rate_limit:<pct>%` and
/// `retry:<reason>` (emitted by the codex / native clients through the same
/// callback). Consumers route them to `token_usage` / `rate_limit` /
/// `llm_retry` events; they must never reach a line status.
pub fn is_telemetry_label(label: &str) -> bool {
    label.starts_with("tokens:")
        || label.starts_with("rate_limit:")
        || label.starts_with(RETRY_LABEL_PREFIX)
        || label.starts_with(crate::line_provenance::WEB_SEARCH_LABEL_PREFIX)
}

const RETRY_LABEL_PREFIX: &str = "retry:";

/// Telemetry label of one retried LLM request (`reason`: `status_429`,
/// `status_503`, `transport`, `stream`).
pub fn retry_label(reason: &str) -> String {
    format!("{RETRY_LABEL_PREFIX}{reason}")
}

/// The reason carried by a `retry:` telemetry label.
pub fn parse_retry_label(label: &str) -> Option<&str> {
    label.strip_prefix(RETRY_LABEL_PREFIX)
}

/// Which tools a native-backend (Responses API) call may offer the model.
/// The codex backend ignores it: its tools are set by the app-server spawn
/// profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolScope {
    /// Every alfred-mcp function tool + web search, long tool loop: prompts
    /// that ask the model to call MCP tools.
    McpTools,
    /// Web search only (hosted, runs inside the response), one model
    /// response: prompts that ask for a JSON answer the caller validates and
    /// persists in Rust (native line analysis, native synthesis). Under the
    /// ChatGPT plan (store:false) every extra round would resend the whole
    /// conversation, so none is allowed.
    WebSearchOnly,
}

impl ToolScope {
    /// Model responses one call may chain (each function-tool round is one).
    pub fn max_rounds(self) -> usize {
        match self {
            Self::McpTools => 30,
            Self::WebSearchOnly => 1,
        }
    }
}

/// Token usage carried by a `tokens:` progress label:
/// `tokens:<total>:<input>:<output>:<stream>:<auth_kind>:<model>`.
///
/// - native: one label per completed call (`stream` empty) → summed.
/// - codex: cumulative usage of one app-server thread (`stream` = thread id)
///   → max per stream, summed across streams (batches run on parallel
///   threads), so both engines' totals mean "tokens consumed by the run".
///
/// `auth_kind` is `codex-oauth` | `codex-apikey` | `siwc` | `apikey`;
/// `model` is the model the provider reports having used.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TokenTelemetry {
    pub total: u64,
    pub input: u64,
    pub output: u64,
    pub stream: String,
    pub auth_kind: String,
    pub model: String,
}

impl TokenTelemetry {
    pub fn label(&self) -> String {
        let field = |s: &str| s.replace(':', "_");
        format!(
            "tokens:{}:{}:{}:{}:{}:{}",
            self.total,
            self.input,
            self.output,
            field(&self.stream),
            field(&self.auth_kind),
            self.model
        )
    }

    /// Parse a `tokens:` label. The three counters are required; the engine
    /// fields are empty on labels that predate them.
    pub fn parse(label: &str) -> Option<Self> {
        let mut parts = label.strip_prefix("tokens:")?.splitn(6, ':');
        let mut count = || parts.next().and_then(|s| s.trim().parse::<u64>().ok());
        let (total, input, output) = (count()?, count()?, count()?);
        let mut text = || parts.next().unwrap_or_default().to_string();
        Some(Self { total, input, output, stream: text(), auth_kind: text(), model: text() })
    }
}

/// Resolve which backend to use. Priority:
/// 1. `ALFRED_LLM_BACKEND` env var
/// 2. `llm_backend` runtime setting (a persisted removed value is migrated by
///    `runtime_settings` when the settings file is read)
/// 3. Default: "codex"
fn resolve_backend() -> String {
    if let Ok(v) = env::var("ALFRED_LLM_BACKEND") {
        if let Some(backend) = backend_from_env(&v) {
            return backend.to_string();
        }
    }
    match crate::runtime_settings::string_direct("llm_backend") {
        Ok(raw) if raw.trim() == "native" => "native".to_string(),
        _ => "codex".to_string(),
    }
}

/// Map an `ALFRED_LLM_BACKEND` value to a backend. The removed `native-oauth`
/// mode (codex login + transport) maps to `codex`, which uses the same login.
fn backend_from_env(raw: &str) -> Option<&'static str> {
    match raw.trim().to_lowercase().as_str() {
        "" => None,
        "native" | "openai" => Some("native"),
        "native-oauth" => {
            crate::runtime_settings::log_removed_backend_once("ALFRED_LLM_BACKEND env");
            Some("codex")
        }
        _ => Some("codex"),
    }
}

/// Execute a run-narration prompt (short cosmetic toast). Transport:
/// - ChatGPT sign-in (SIWC) available — whatever the analysis backend — or
///   the native backend: DIRECT Responses API call, no tool, light model;
/// - otherwise codex, on the reserved narration app-server slot spawned
///   without any MCP server or built-in tool (the codex OAuth token is only
///   valid on codex's own backend, so it is never called directly).
pub fn run_prompt_narration(
    prompt: &str,
    timeout_ms: u64,
    on_progress: Option<ProgressFn>,
) -> Result<Value> {
    if crate::openai_client::siwc_narration_available() || resolve_backend() == "native" {
        return crate::openai_client::run_narration_prompt(prompt, timeout_ms, on_progress);
    }
    crate::codex::run_codex_prompt_narration(prompt, timeout_ms, on_progress)
}

/// Execute a prompt through the active backend.
/// Drop-in replacement for `codex::run_codex_prompt_with_progress`.
///
/// This is the single sanctioned entry point for analysis-class LLM calls.
/// Run-narration must use `run_prompt_narration` instead (light model, no
/// tool, never blocks behind in-flight line analysis). Native calls offer
/// every MCP tool; callers that validate a JSON answer themselves use
/// `run_prompt_scoped(…, ToolScope::WebSearchOnly)`.
pub fn run_prompt(prompt: &str, timeout_ms: u64, on_progress: Option<ProgressFn>) -> Result<Value> {
    run_prompt_scoped(prompt, timeout_ms, on_progress, ToolScope::McpTools)
}

/// `run_prompt` with an explicit native tool scope.
pub fn run_prompt_scoped(
    prompt: &str,
    timeout_ms: u64,
    on_progress: Option<ProgressFn>,
    scope: ToolScope,
) -> Result<Value> {
    let backend = resolve_backend();
    let run_id = format!("llm-{}", crate::helpers::new_run_id());
    let started = Instant::now();
    let artifacts = crate::agentos_artifacts::start_run(
        &run_id,
        "llm.run_prompt",
        json!({ "timeout_ms": timeout_ms }),
    );
    crate::debug_log(&format!("llm_backend: using {backend}"));
    crate::agentos_artifacts::record_decision(
        &artifacts,
        "llm.backend.route",
        "llm.backend.route",
        json!({
            "backend": backend.clone(),
            "decision_type": "script",
        }),
        None,
        Some(json!({ "compilation_candidate": true })),
    );

    let result = match backend.as_str() {
        "native" => {
            crate::openai_client::run_prompt(prompt, timeout_ms, on_progress, Some(&artifacts), scope)
        }
        _ => {
            // Codex backend — analysis pool (existing path).
            crate::codex::ensure_mcp_config();
            crate::codex::run_codex_prompt_with_progress(prompt, timeout_ms, on_progress)
        }
    };

    let latency_ms = started.elapsed().as_millis() as u64;
    let mut outcome_data = json!({
        "latency_ms": latency_ms,
        "backend": backend.clone(),
    });
    if let Some(obj) = outcome_data.as_object_mut() {
        if let Some(runtime_obj) = crate::agentos_artifacts::runtime_data(&artifacts).as_object() {
            for (key, value) in runtime_obj {
                obj.insert(key.to_string(), value.clone());
            }
        }
    }
    let status = match &result {
        Ok(_) => "success",
        Err(error) if error.to_string().contains("timeout") => "timeout",
        Err(_) => "failure",
    };
    crate::agentos_artifacts::record_outcome(&artifacts, status, outcome_data);
    result
}

/// Get current backend name for UI display.
pub fn current_backend_name() -> String {
    resolve_backend()
}

#[cfg(test)]
mod tests {
    use super::{backend_from_env, is_telemetry_label, parse_retry_label, retry_label, TokenTelemetry};

    #[test]
    fn retry_labels_are_telemetry_never_progress_text() {
        let label = retry_label("status_429");
        assert!(is_telemetry_label(&label));
        assert_eq!(parse_retry_label(&label), Some("status_429"));
        assert_eq!(parse_retry_label("retrying in 10s"), None);
        assert!(!is_telemetry_label("retry 1/2\u{2026}"), "batch retry progress stays human text");
    }

    #[test]
    fn token_label_round_trips_engine_fields() {
        let t = TokenTelemetry {
            total: 300, input: 250, output: 50,
            stream: "thr:1".into(), auth_kind: "codex-oauth".into(), model: "gpt-5.1-codex".into(),
        };
        let parsed = TokenTelemetry::parse(&t.label()).unwrap();
        assert_eq!(parsed.stream, "thr_1", "':' in a stream id cannot break the label");
        assert_eq!((parsed.total, parsed.input, parsed.output), (300, 250, 50));
        assert_eq!(parsed.auth_kind, "codex-oauth");
        assert_eq!(parsed.model, "gpt-5.1-codex");
    }

    #[test]
    fn legacy_token_label_parses_without_engine_fields() {
        let parsed = TokenTelemetry::parse("tokens:279262:277909:1353").unwrap();
        assert_eq!(parsed.total, 279262);
        assert!(parsed.stream.is_empty() && parsed.auth_kind.is_empty() && parsed.model.is_empty());
        assert!(TokenTelemetry::parse("rate_limit:12%").is_none());
        assert!(TokenTelemetry::parse("tokens:x:1:2").is_none());
    }

    #[test]
    fn env_backend_maps_removed_native_oauth_to_codex() {
        assert_eq!(backend_from_env("native-oauth"), Some("codex"));
        assert_eq!(backend_from_env(" NATIVE "), Some("native"));
        assert_eq!(backend_from_env("openai"), Some("native"));
        assert_eq!(backend_from_env("codex"), Some("codex"));
        assert_eq!(backend_from_env("  "), None);
    }
}
