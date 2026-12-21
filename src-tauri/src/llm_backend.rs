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

/// Progress labels that carry LLM telemetry, not human progress text:
/// `tokens:<total>:<input>:<output>` and `rate_limit:<pct>%` (emitted by the
/// codex / native clients through the same callback). Consumers route them to
/// `token_usage` / `rate_limit` events; they must never reach a line status.
pub fn is_telemetry_label(label: &str) -> bool {
    label.starts_with("tokens:") || label.starts_with("rate_limit:")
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

/// Execute a prompt through the active backend.
/// Drop-in replacement for `codex::run_codex_prompt_with_progress`.
///
/// This is the single sanctioned entry point for analysis-class LLM calls.
/// Run-narration must use `run_prompt_narration` instead so it routes to the
/// dedicated narration app-server slot (codex) and never blocks behind
/// in-flight line analysis.
pub fn run_prompt(prompt: &str, timeout_ms: u64, on_progress: Option<ProgressFn>) -> Result<Value> {
    run_prompt_inner(prompt, timeout_ms, on_progress, false)
}

/// Execute a run-narration prompt through the active backend.
///
/// Behaves exactly like `run_prompt` (same backend resolution, artifacts,
/// timeout handling) except that for the app-server-backed `codex` mode it
/// routes to the reserved narration slot via
/// `codex::run_codex_prompt_narration` instead of the shared analysis pool.
/// `native` mode (direct OpenAI HTTP) does not use the pool, so it is
/// unaffected either way and shares the same code path.
pub fn run_prompt_narration(
    prompt: &str,
    timeout_ms: u64,
    on_progress: Option<ProgressFn>,
) -> Result<Value> {
    run_prompt_inner(prompt, timeout_ms, on_progress, true)
}

fn run_prompt_inner(
    prompt: &str,
    timeout_ms: u64,
    on_progress: Option<ProgressFn>,
    narration: bool,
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
            // Direct OpenAI HTTP — no app-server pool, so narration and
            // analysis never contend here regardless of `narration`.
            crate::openai_client::run_prompt(prompt, timeout_ms, on_progress, Some(&artifacts))
        }
        _ if narration => {
            // Codex backend, narration: dedicated narration slot.
            crate::codex::ensure_mcp_config();
            crate::codex::run_codex_prompt_narration(prompt, timeout_ms, on_progress)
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
    use super::backend_from_env;

    #[test]
    fn env_backend_maps_removed_native_oauth_to_codex() {
        assert_eq!(backend_from_env("native-oauth"), Some("codex"));
        assert_eq!(backend_from_env(" NATIVE "), Some("native"));
        assert_eq!(backend_from_env("openai"), Some("native"));
        assert_eq!(backend_from_env("codex"), Some("codex"));
        assert_eq!(backend_from_env("  "), None);
    }
}
