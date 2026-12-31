//! LLM backend abstraction — dispatches between Codex app-server and native
//! OpenAI API client. Both backends share the same prompts, tools, and parsing.
//!
//! Backend selection: runtime setting `llm_backend` ("codex" | "native").
//! Default: "codex" (preserves existing behavior for installs that never chose).

use anyhow::Result;
use serde_json::{json, Value};
use std::env;
use std::sync::atomic::{AtomicU64, Ordering};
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

// ── Interrupting in-flight analysis calls (Stop, batch timeout) ─────────
//
// `interrupt_in_flight` bumps a process-wide epoch. Every analysis-class call
// captures an `InterruptToken` when it is issued — before it waits for a
// codex pool slot or the native line gate — and is interrupted once the epoch
// has moved past it: a running codex turn gets `turn/interrupt` (its
// app-server is killed if the turn does not end within a grace period), a
// call still queued for a slot never starts its turn, and a native call stops
// reading its response stream (dropping the HTTP connection) and starts no
// further request or round. Run narration never captures a token.

static INTERRUPT_EPOCH: AtomicU64 = AtomicU64::new(0);

/// Error code of an interrupted LLM call. Classified `Other` by
/// `llm_models::classify_llm_error`: never retried, never run-fatal.
pub const LLM_INTERRUPTED: &str = "llm_interrupted";

/// Error returned by an interrupted call.
pub fn interrupted_error() -> anyhow::Error {
    anyhow::anyhow!("{LLM_INTERRUPTED}:the LLM call was interrupted (analysis stopped)")
}

/// Interrupt marker of one analysis-class LLM call (see the section comment).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InterruptToken(u64);

impl InterruptToken {
    /// Token for a call issued now.
    pub fn capture() -> Self {
        Self(INTERRUPT_EPOCH.load(Ordering::SeqCst))
    }

    /// An `interrupt_in_flight` happened since the call was issued.
    pub fn is_interrupted(self) -> bool {
        INTERRUPT_EPOCH.load(Ordering::SeqCst) != self.0
    }

    /// `Err(interrupted_error())` once interrupted.
    pub fn check(self) -> Result<()> {
        if self.is_interrupted() {
            Err(interrupted_error())
        } else {
            Ok(())
        }
    }
}

/// Interrupt every analysis-class LLM call issued so far (user Stop, batch
/// wait budget exhausted). Calls issued afterwards are unaffected.
pub fn interrupt_in_flight() {
    INTERRUPT_EPOCH.fetch_add(1, Ordering::SeqCst);
    crate::codex::interrupt_active_turns();
}

/// Serializes the tests that move the process-wide interrupt epoch (or that
/// need it to stay put while a call runs): a concurrent bump would interrupt
/// another test's call at an arbitrary point.
#[cfg(test)]
pub fn interrupt_test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// A response body reader that fails as soon as `token` is interrupted, so a
/// streaming HTTP read stops at its next chunk and the connection is dropped
/// with the reader. The error kind is not `Interrupted` (which `BufRead`
/// retries transparently).
pub struct InterruptibleRead<R> {
    inner: R,
    token: InterruptToken,
}

impl<R> InterruptibleRead<R> {
    pub fn new(inner: R, token: InterruptToken) -> Self {
        Self { inner, token }
    }
}

impl<R: std::io::Read> std::io::Read for InterruptibleRead<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.token.is_interrupted() {
            return Err(std::io::Error::other(LLM_INTERRUPTED));
        }
        self.inner.read(buf)
    }
}

/// Sleep `d`, waking early (`Err(interrupted_error())`) once `token` is
/// interrupted. Polls every 100 ms.
pub fn sleep_unless_interrupted(d: std::time::Duration, token: InterruptToken) -> Result<()> {
    let until = Instant::now() + d;
    loop {
        token.check()?;
        let now = Instant::now();
        if now >= until {
            return Ok(());
        }
        std::thread::sleep((until - now).min(std::time::Duration::from_millis(100)));
    }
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
    /// persists in Rust (native line analysis). Under the
    /// ChatGPT plan (store:false) every extra round would resend the whole
    /// conversation, so none is allowed.
    WebSearchOnly,
    /// No tool at all, one model response: the prompt carries everything
    /// (native synthesis, discussion summary).
    NoTools,
    /// A discussion with the user: the read-only line dossier and the web
    /// search, a short tool loop.
    Chat,
}

impl ToolScope {
    /// Model responses one call may chain (each function-tool round is one).
    pub fn max_rounds(self) -> usize {
        match self {
            Self::McpTools => 30,
            Self::WebSearchOnly | Self::NoTools => 1,
            Self::Chat => 4,
        }
    }

    /// Whether the hosted web search may be offered.
    pub fn allows_web_search(self) -> bool {
        self != Self::NoTools
    }

    /// Whether an alfred-mcp function tool may be offered and executed.
    pub fn allows_function(self, name: &str) -> bool {
        match self {
            Self::McpTools => name != crate::chat_context::DOSSIER_TOOL,
            Self::Chat => name == crate::chat_context::DOSSIER_TOOL,
            Self::WebSearchOnly | Self::NoTools => false,
        }
    }
}

/// Token usage carried by a `tokens:` progress label:
/// `tokens:<total>:<input>:<output>:<cached_input>:<last_input>:<last_output>:<stream>:<auth_kind>:<model>`.
///
/// - native: one label per completed call (`stream` empty) → summed; the
///   `last_*` counters equal the call's own.
/// - codex: `total`/`input`/`output`/`cached_input` are the CUMULATIVE usage
///   of one app-server thread (`tokenUsage.total`, `stream` = thread id) →
///   max per stream, summed across streams (batches run on parallel
///   threads), so both engines' totals mean "tokens consumed by the run".
///   `last_input`/`last_output` are the latest model response alone
///   (`tokenUsage.last`): `last_input` is the context that response re-sent.
///
/// `cached_input` is the part of `input` served from the provider's prompt
/// cache. `auth_kind` is `codex-oauth` | `codex-apikey` | `siwc` | `apikey`;
/// `model` is the model the provider reports having used.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TokenTelemetry {
    pub total: u64,
    pub input: u64,
    pub output: u64,
    pub cached_input: u64,
    pub last_input: u64,
    pub last_output: u64,
    pub stream: String,
    pub auth_kind: String,
    pub model: String,
}

impl TokenTelemetry {
    pub fn label(&self) -> String {
        let field = |s: &str| s.replace(':', "_");
        format!(
            "tokens:{}:{}:{}:{}:{}:{}:{}:{}:{}",
            self.total,
            self.input,
            self.output,
            self.cached_input,
            self.last_input,
            self.last_output,
            field(&self.stream),
            field(&self.auth_kind),
            self.model
        )
    }

    /// Parse a `tokens:` label. The three totals are required; the other
    /// counters are 0 and the engine fields empty when absent.
    pub fn parse(label: &str) -> Option<Self> {
        let mut parts = label.strip_prefix("tokens:")?.splitn(9, ':');
        let mut next = || parts.next().unwrap_or_default().trim().to_string();
        let required = |s: String| s.parse::<u64>().ok();
        let (total, input, output) = (required(next())?, required(next())?, required(next())?);
        let optional = |s: String| s.parse::<u64>().unwrap_or(0);
        let (cached_input, last_input, last_output) = (optional(next()), optional(next()), optional(next()));
        Some(Self {
            total, input, output, cached_input, last_input, last_output,
            stream: next(), auth_kind: next(), model: next(),
        })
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

/// One prompt whose answer is TEXT for the user (discussion, its summary):
/// the model's final answer only, in either mode. `scope` is what the native
/// call may use; codex discussions run on their own app-server, limited to the
/// same read-only tool (`codex::CHAT_PROFILE`).
pub fn run_text_prompt(prompt: &str, timeout_ms: u64, scope: ToolScope) -> Result<String> {
    if resolve_backend() == "native" {
        return crate::openai_client::run_text_prompt(prompt, timeout_ms, scope);
    }
    crate::codex::run_chat_prompt(prompt, timeout_ms)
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
            total: 300, input: 250, output: 50, cached_input: 200, last_input: 120, last_output: 20,
            stream: "thr:1".into(), auth_kind: "codex-oauth".into(), model: "gpt-5.1-codex".into(),
        };
        let parsed = TokenTelemetry::parse(&t.label()).unwrap();
        assert_eq!(parsed.stream, "thr_1", "':' in a stream id cannot break the label");
        assert_eq!((parsed.total, parsed.input, parsed.output), (300, 250, 50));
        assert_eq!((parsed.cached_input, parsed.last_input, parsed.last_output), (200, 120, 20));
        assert_eq!(parsed.auth_kind, "codex-oauth");
        assert_eq!(parsed.model, "gpt-5.1-codex");
    }

    #[test]
    fn legacy_token_label_parses_without_engine_fields() {
        let parsed = TokenTelemetry::parse("tokens:279262:277909:1353").unwrap();
        assert_eq!(parsed.total, 279262);
        assert_eq!((parsed.cached_input, parsed.last_input, parsed.last_output), (0, 0, 0));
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
