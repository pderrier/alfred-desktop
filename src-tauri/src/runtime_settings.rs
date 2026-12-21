use std::env;

use anyhow::{anyhow, Result};
use serde_json::json;

use crate::paths::resolve_runtime_settings_path;
use crate::storage::{read_json_file, write_json_file};

pub fn definitions_json() -> serde_json::Value {
    json!({
        "default_run_mode": {
            "type": "enum",
            "values": ["finary_resync", "finary_cached", "csv"],
            "defaultValue": "finary_resync",
            "section": "product",
            "restartRequired": false,
            "envName": "ALFRED_PORTFOLIO_SOURCE",
            "label": "Default analysis source",
            "description": "Choose which source Alfred should preselect when opening Run Analysis.",
            "whyItMatters": "This changes startup workflow speed versus data freshness.",
            "resetLabel": "Use recommended source"
        },
        "shell_theme": {
            "type": "enum",
            "values": ["dark", "midnight", "system"],
            "defaultValue": "dark",
            "section": "product",
            "restartRequired": false,
            "envName": "ALFRED_SHELL_THEME",
            "label": "Theme behavior",
            "description": "Control how the desktop shell resolves its color theme.",
            "whyItMatters": "Theme choice affects readability and contrast during long review sessions.",
            "resetLabel": "Use dark theme"
        },
        "llm_backend": {
            "type": "enum",
            "values": ["codex", "native"],
            "defaultValue": "codex",
            "section": "product",
            "restartRequired": false,
            "envName": "ALFRED_LLM_BACKEND",
            "label": "LLM backend",
            "description": "native: Alfred's own pipeline calling OpenAI directly, authenticated with the user's ChatGPT plan (Sign in with ChatGPT) or an OpenAI API key. codex (legacy): the Codex CLI signs in and drives the analysis.",
            "whyItMatters": "Decides who talks to OpenAI and how the analysis is billed (ChatGPT plan, pay-per-use API key, or the Codex login).",
            "resetLabel": "Use Codex"
        },
        "oauth_proposal_dismissed_until_ms": {
            "type": "integer",
            "min": 0,
            "max": 9007199254740991_i64,
            "defaultValue": 0,
            "section": "product",
            "restartRequired": false,
            "envName": serde_json::Value::Null,
            "label": "OAuth proposal dismiss-until (epoch ms)",
            "description": "Internal — epoch-ms timestamp before which the in-app banner proposing a switch to ChatGPT Plus OAuth will stay hidden. Set when the user clicks 'Later' on the banner; cleared on accept or permanent dismiss.",
            "whyItMatters": "Honors the user's 'don't ask again for a while' choice without making the banner permanently invisible.",
            "resetLabel": "Re-enable OAuth proposal banner"
        },
        "oauth_proposal_permanently_dismissed": {
            "type": "integer",
            "min": 0,
            "max": 1,
            "defaultValue": 0,
            "section": "product",
            "restartRequired": false,
            "envName": serde_json::Value::Null,
            "label": "OAuth proposal permanently dismissed",
            "description": "Internal — set to 1 when the user clicks 'Don't ask' on the OAuth-availability proposal banner. Suppresses the banner forever and also skips the OAuth probe at splash to avoid burning quota.",
            "whyItMatters": "Respects the user's explicit decline so the app never re-pesters them.",
            "resetLabel": "Re-enable OAuth proposal banner"
        },
        "agentos_artifacts_enabled": {
            "type": "integer",
            "min": 0,
            "max": 1,
            "defaultValue": 0,
            "section": "product",
            "restartRequired": false,
            "envName": "ALFRED_AGENTOS_ARTIFACTS_ENABLED",
            "label": "AgentOS artifact emission",
            "description": "Emit per-turn AgentOS decision and outcome artifacts to disk.",
            "whyItMatters": "Keeps rollout safe by leaving instrumentation off until explicitly enabled.",
            "resetLabel": "Disable artifacts"
        },
        "run_narration_enabled": {
            "type": "integer",
            "min": 0,
            "max": 1,
            "defaultValue": 1,
            "section": "product",
            "restartRequired": false,
            "envName": "ALFRED_RUN_NARRATION_ENABLED",
            "label": "Run-narration live toast",
            "description": "Emit short LLM-generated narration toasts during an analysis run (one every ~10s). When 0, the narrator never starts and its dedicated app-server slot is never spawned.",
            "whyItMatters": "The narration uses a dedicated app-server process; turning it off saves that process and the per-tick LLM calls for users who don't want live commentary.",
            "resetLabel": "Enable run narration"
        },
        "line_memory_repaired_v1": {
            "type": "integer",
            "min": 0,
            "max": 1,
            "defaultValue": 0,
            "section": "product",
            "restartRequired": false,
            "envName": serde_json::Value::Null,
            "label": "Line-memory zero-price repair v1 ran",
            "description": "Internal — set to 1 after the one-shot repair pass that flags tickers whose price_at_signal history is entirely 0 (price provider was unreachable for weeks). Stops downstream prompt renderers from quoting `0.00€` as a real price.",
            "whyItMatters": "Without this flag the contaminated entries keep feeding a negative-feedback loop into the memory narrative on every run.",
            "resetLabel": "Force the repair pass to run again"
        },
        "openai_api_key": {
            "type": "text",
            "maxLength": 200,
            "defaultValue": "",
            "section": "product",
            "restartRequired": false,
            "envName": "OPENAI_API_KEY",
            "label": "OpenAI API key",
            "description": "Required when using the native backend. Get your key at platform.openai.com/api-keys.",
            "whyItMatters": "The native backend calls the OpenAI API directly with your key. Your key stays on-device.",
            "resetLabel": "Clear API key"
        },
        "openai_model": {
            "type": "text",
            "maxLength": 50,
            "defaultValue": "gpt-4.1",
            "section": "product",
            "restartRequired": false,
            "envName": "ALFRED_MODEL",
            "label": "OpenAI model (native backend)",
            "description": "Model to use with the native backend. Leave empty for default.",
            "whyItMatters": "More capable models produce better analysis but cost more per call.",
            "resetLabel": "Use default model"
        },
        "openai_api_base": {
            "type": "text",
            "maxLength": 200,
            "defaultValue": "",
            "section": "product",
            "restartRequired": false,
            "envName": "OPENAI_API_BASE",
            "label": "OpenAI API base URL",
            "description": "Custom API endpoint. Leave empty for default (api.openai.com). Useful for proxies or compatible APIs.",
            "whyItMatters": "Allows routing API calls through a custom endpoint or compatible provider.",
            "resetLabel": "Use default endpoint"
        },
        "agent_guidelines": {
            "type": "text",
            "maxLength": 4000,
            "defaultValue": "",
            "section": "product",
            "restartRequired": false,
            "envName": serde_json::Value::Null,
            "label": "Global portfolio guidance",
            "description": "Default portfolio-level guidance injected into new analysis runs unless you edit it before launch.",
            "whyItMatters": "This keeps recurring portfolio constraints and execution discipline persistent across UI restarts.",
            "resetLabel": "Clear guidance"
        },
        "line_analysis_concurrency": {
            "type": "integer",
            "min": 1,
            "max": 12,
            "defaultValue": 6,
            "section": "analysis",
            "restartRequired": false,
            "envName": "ALFRED_LINE_ANALYSIS_CONCURRENCY",
            "label": "Line analysis concurrency",
            "description": "How many portfolio lines Alfred analyzes in parallel.",
            "whyItMatters": "Higher values improve throughput but can increase provider load and instability.",
            "resetLabel": "Use balanced concurrency"
        },
        "line_analysis_throttle_ms": {
            "type": "integer",
            "min": 0,
            "max": 5000,
            "defaultValue": 80,
            "section": "analysis",
            "restartRequired": false,
            "envName": "ALFRED_LINE_ANALYSIS_THROTTLE_MS",
            "label": "Line analysis throttle",
            "description": "Pause inserted between line-analysis dispatches.",
            "whyItMatters": "A small delay reduces burst load on sidecars and upstream providers.",
            "resetLabel": "Use default throttle"
        },
        "collection_concurrency": {
            "type": "integer",
            "min": 1,
            "max": 12,
            "defaultValue": 4,
            "section": "analysis",
            "restartRequired": false,
            "envName": "ALFRED_COLLECTION_CONCURRENCY",
            "label": "Collection concurrency",
            "description": "How many tickers Alfred enriches in parallel during collection.",
            "whyItMatters": "Higher values reduce collection time but increase concurrent calls to enrichment providers.",
            "resetLabel": "Use balanced concurrency"
        },
        "collection_throttle_ms": {
            "type": "integer",
            "min": 0,
            "max": 5000,
            "defaultValue": 40,
            "section": "analysis",
            "restartRequired": false,
            "envName": "ALFRED_COLLECTION_THROTTLE_MS",
            "label": "Collection throttle",
            "description": "Pause inserted between enrichment dispatches.",
            "whyItMatters": "A small delay reduces burst load on market/news providers.",
            "resetLabel": "Use default throttle"
        },
        "litellm_generation_timeout_ms": {
            "type": "integer",
            "min": 0,
            "max": 900000,
            "defaultValue": 0,
            "section": "analysis",
            "restartRequired": false,
            "envName": "ALFRED_LITELLM_GENERATION_TIMEOUT_MS",
            "label": "LLM generation kill timeout",
            "description": "Optional desktop-side kill timeout for line and report generation calls. Set to 0 to disable.",
            "whyItMatters": "Disabling this avoids burning valid long-running generations; use only if you explicitly want desktop-side aborts.",
            "resetLabel": "Disable timeout"
        },
        "stack_health_timeout_ms": {
            "type": "integer",
            "min": 500,
            "max": 15000,
            "defaultValue": 1500,
            "section": "health",
            "restartRequired": false,
            "envName": "ALFRED_STACK_HEALTH_TIMEOUT_MS",
            "label": "Stack health timeout",
            "description": "How long Alfred waits for service health checks before degrading.",
            "whyItMatters": "This controls how quickly startup shifts from waiting to explicit diagnostics.",
            "resetLabel": "Use fast health check"
        },
        "finary_connector_timeout_ms": {
            "type": "integer",
            "min": 0,
            "max": 120000,
            "defaultValue": 0,
            "section": "connector",
            "restartRequired": false,
            "envName": "ALFRED_FINARY_CONNECTOR_TIMEOUT_MS",
            "label": "Finary connector kill timeout",
            "description": "Optional desktop-side kill timeout for regular Finary connector requests. Set to 0 to disable.",
            "whyItMatters": "Disabling this avoids aborting valid but slow Finary requests; use a nonzero value only if you explicitly want desktop-side aborts.",
            "resetLabel": "Disable timeout"
        },
        "finary_connector_snapshot_timeout_ms": {
            "type": "integer",
            "min": 0,
            "max": 300000,
            "defaultValue": 0,
            "section": "connector",
            "restartRequired": false,
            "envName": "ALFRED_FINARY_CONNECTOR_SNAPSHOT_TIMEOUT_MS",
            "label": "Finary snapshot kill timeout",
            "description": "Optional desktop-side kill timeout for snapshot materialization and portfolio fetches. Set to 0 to disable.",
            "whyItMatters": "Disabling this avoids aborting valid but slow snapshot work; use a nonzero value only if you explicitly want desktop-side aborts.",
            "resetLabel": "Disable timeout"
        },
        "finary_connector_snapshot_retries": {
            "type": "integer",
            "min": 0,
            "max": 5,
            "defaultValue": 1,
            "section": "connector",
            "restartRequired": false,
            "envName": "ALFRED_FINARY_CONNECTOR_SNAPSHOT_RETRIES",
            "label": "Finary snapshot retries",
            "description": "How many times Alfred retries a snapshot request before degrading.",
            "whyItMatters": "More retries can recover transient failures but increase total wait time.",
            "resetLabel": "Retry once"
        }
    })
}

fn read_overrides() -> serde_json::Map<String, serde_json::Value> {
    let path = resolve_runtime_settings_path();
    if !path.exists() {
        return serde_json::Map::new();
    }
    let mut map = match read_json_file(&path) {
        Ok(serde_json::Value::Object(map)) => map,
        _ => return serde_json::Map::new(),
    };
    let migration = migrate_removed_settings(&mut map);
    if migration.changed {
        match write_json_file(&path, &serde_json::Value::Object(map.clone())) {
            Ok(()) => crate::debug_log("runtime_settings: migrated removed settings"),
            Err(e) => crate::debug_log(&format!("runtime_settings: settings migration not persisted: {e}")),
        }
    }
    if migration.undo_codex_auto_swap {
        undo_codex_auto_swap_once();
    }
    map
}

/// What `migrate_removed_settings` did.
#[derive(Debug, Default, PartialEq, Eq)]
struct Migration {
    /// The overrides changed (the caller persists them).
    changed: bool,
    /// The codex login had been swapped to the API key AUTOMATICALLY on a
    /// usage limit (`codex_auth_auto_fallback = 1`) — never the user's
    /// choice: their ChatGPT login is to be restored.
    undo_codex_auto_swap: bool,
}

/// Removed settings (pure — the caller persists and acts):
/// * the `native-oauth` backend (Alfred's pipeline over the Codex login): a
///   persisted choice becomes `codex`, which uses the same Codex login; its
///   `llm_backend_auto_fallback` marker goes with it;
/// * the automatic codex API-key swap on a usage limit (replaced by the
///   explicit per-analysis choice): its `codex_auth_auto_fallback` marker
///   and `codex_auth_oauth_retry_after_ms` restore throttle.
fn migrate_removed_settings(overrides: &mut serde_json::Map<String, serde_json::Value>) -> Migration {
    let mut changed = overrides.remove("llm_backend_auto_fallback").is_some();
    let removed_backend = overrides
        .get("llm_backend")
        .and_then(|v| v.as_str())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("native-oauth"));
    if removed_backend {
        overrides.insert("llm_backend".to_string(), json!("codex"));
        log_removed_backend_once("runtime-settings.json");
        changed = true;
    }
    changed |= overrides.remove("codex_auth_oauth_retry_after_ms").is_some();
    let auto_swap = overrides.remove("codex_auth_auto_fallback");
    changed |= auto_swap.is_some();
    let undo_codex_auto_swap = auto_swap.and_then(|v| v.as_i64()) == Some(1);
    Migration { changed, undo_codex_auto_swap }
}

/// Restore the ChatGPT login an older version swapped to the API key on its
/// own (once per process, in the background: it spawns codex and must never
/// run under a caller's lock). The restored login is verified locally
/// (`model/list`, no model call); a refused one is rolled back.
fn undo_codex_auto_swap_once() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        std::thread::spawn(|| match crate::codex::swap_to_oauth() {
            Ok(restored) => crate::debug_log(&format!(
                "runtime_settings: automatic codex API-key swap undone (ChatGPT login restored: {restored})"
            )),
            Err(e) => crate::debug_log(&format!("runtime_settings: automatic codex API-key swap not undone: {e}")),
        });
    });
}

/// One debug line per process for each place a removed `native-oauth`
/// backend value was found and mapped to `codex`.
pub fn log_removed_backend_once(source: &str) {
    static LOGGED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    let mut logged = LOGGED.lock().unwrap_or_else(|p| p.into_inner());
    if logged.iter().any(|s| s == source) {
        return;
    }
    logged.push(source.to_string());
    crate::debug_log(&format!(
        "llm_backend: removed mode native-oauth found in {source} -> using codex (same Codex login)"
    ));
}

fn normalize_value(key: &str, value: &serde_json::Value) -> Result<serde_json::Value> {
    match key {
        "default_run_mode" => {
            let normalized = value.as_str().unwrap_or_default().trim();
            if ["finary_resync", "finary_cached", "csv"].contains(&normalized) {
                Ok(json!(normalized))
            } else {
                Err(anyhow!("runtime_setting_invalid:{key}"))
            }
        }
        "shell_theme" => {
            let normalized = value.as_str().unwrap_or_default().trim();
            if ["dark", "midnight", "system"].contains(&normalized) {
                Ok(json!(normalized))
            } else {
                Err(anyhow!("runtime_setting_invalid:{key}"))
            }
        }
        "llm_backend" => {
            let normalized = value.as_str().unwrap_or_default().trim();
            if ["codex", "native"].contains(&normalized) {
                Ok(json!(normalized))
            } else {
                Err(anyhow!("runtime_setting_invalid:{key}"))
            }
        }
        "openai_api_key" | "openai_model" | "openai_api_base" => {
            let normalized = value.as_str().unwrap_or_default().trim();
            if normalized.len() > 200 {
                Err(anyhow!("runtime_setting_out_of_range:{key}"))
            } else {
                Ok(json!(normalized))
            }
        }
        "agent_guidelines" => {
            let normalized = value.as_str().unwrap_or_default().trim();
            if normalized.len() > 4000 {
                Err(anyhow!("runtime_setting_out_of_range:{key}"))
            } else {
                Ok(json!(normalized))
            }
        }
        "line_analysis_concurrency" => normalize_integer(key, value, 1, 12),
        "agentos_artifacts_enabled" => normalize_integer(key, value, 0, 1),
        "run_narration_enabled" => normalize_integer(key, value, 0, 1),
        "oauth_proposal_dismissed_until_ms" => {
            normalize_integer(key, value, 0, 9007199254740991_i64)
        }
        "oauth_proposal_permanently_dismissed" => normalize_integer(key, value, 0, 1),
        "line_analysis_throttle_ms" => normalize_integer(key, value, 0, 5000),
        "collection_concurrency" => normalize_integer(key, value, 1, 12),
        "collection_throttle_ms" => normalize_integer(key, value, 0, 5000),
        "litellm_generation_timeout_ms" => normalize_integer(key, value, 0, 900000),
        "stack_health_timeout_ms" => normalize_integer(key, value, 500, 15000),
        "finary_connector_timeout_ms" => normalize_integer(key, value, 0, 120000),
        "finary_connector_snapshot_timeout_ms" => normalize_integer(key, value, 0, 300000),
        "finary_connector_snapshot_retries" => normalize_integer(key, value, 0, 5),
        _ => Err(anyhow!("runtime_setting_unknown:{key}")),
    }
}

fn normalize_integer(
    key: &str,
    value: &serde_json::Value,
    min: i64,
    max: i64,
) -> Result<serde_json::Value> {
    let parsed = match value {
        serde_json::Value::Number(number) => number.as_i64(),
        serde_json::Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    }
    .ok_or_else(|| anyhow!("runtime_setting_invalid:{key}"))?;
    if parsed < min || parsed > max {
        return Err(anyhow!("runtime_setting_out_of_range:{key}"));
    }
    Ok(json!(parsed))
}

fn value_from_env(key: &str) -> Option<serde_json::Value> {
    match key {
        "shell_theme" => env::var("ALFRED_SHELL_THEME")
            .ok()
            .map(|value| json!(value)),
        "line_analysis_concurrency" => env::var("ALFRED_LINE_ANALYSIS_CONCURRENCY")
            .ok()
            .map(|value| json!(value)),
        "agentos_artifacts_enabled" => env::var("ALFRED_AGENTOS_ARTIFACTS_ENABLED")
            .ok()
            .map(|value| json!(value)),
        "run_narration_enabled" => env::var("ALFRED_RUN_NARRATION_ENABLED")
            .ok()
            .map(|value| json!(value)),
        "line_analysis_throttle_ms" => env::var("ALFRED_LINE_ANALYSIS_THROTTLE_MS")
            .ok()
            .map(|value| json!(value)),
        "collection_concurrency" => env::var("ALFRED_COLLECTION_CONCURRENCY")
            .ok()
            .map(|value| json!(value)),
        "collection_throttle_ms" => env::var("ALFRED_COLLECTION_THROTTLE_MS")
            .ok()
            .map(|value| json!(value)),
        "litellm_generation_timeout_ms" => env::var("ALFRED_LITELLM_GENERATION_TIMEOUT_MS")
            .ok()
            .map(|value| json!(value)),
        "stack_health_timeout_ms" => env::var("ALFRED_STACK_HEALTH_TIMEOUT_MS")
            .ok()
            .map(|value| json!(value)),
        "finary_connector_timeout_ms" => env::var("ALFRED_FINARY_CONNECTOR_TIMEOUT_MS")
            .ok()
            .map(|value| json!(value)),
        "finary_connector_snapshot_timeout_ms" => {
            env::var("ALFRED_FINARY_CONNECTOR_SNAPSHOT_TIMEOUT_MS")
                .ok()
                .map(|value| json!(value))
        }
        "finary_connector_snapshot_retries" => env::var("ALFRED_FINARY_CONNECTOR_SNAPSHOT_RETRIES")
            .ok()
            .map(|value| json!(value)),
        "default_run_mode" => match env::var("ALFRED_PORTFOLIO_SOURCE").ok() {
            Some(raw) if raw.trim() == "csv" => Some(json!("csv")),
            _ => None,
        },
        _ => None,
    }
}

pub fn integer_direct(key: &str, default_value: i64) -> i64 {
    match get_payload() {
        Ok(payload) => payload
            .get("values")
            .and_then(|value| value.get(key))
            .and_then(|value| value.as_i64())
            .unwrap_or(default_value),
        Err(_) => default_value,
    }
}

pub fn string_direct(key: &str) -> Result<String, ()> {
    match get_payload() {
        Ok(payload) => payload
            .get("values")
            .and_then(|value| value.get(key))
            .and_then(|value| value.as_str())
            .map(|s| s.to_string())
            .ok_or(()),
        Err(_) => Err(()),
    }
}

fn build_advanced_payload() -> serde_json::Value {
    let endpoints = vec![
        ("Control plane", "native (built-in)".to_string()),
        (
            "LLM generation",
            env::var("ALFRED_LITELLM_BASE_URL").unwrap_or_else(|_| "native (built-in)".to_string()),
        ),
        (
            "Codex CLI",
            env::var("CODEX_PROXY_CLI_CMD").unwrap_or_else(|_| "auto-detected".to_string()),
        ),
        ("Enrichment", "native (built-in)".to_string()),
        ("Portfolio MCP", "native (built-in)".to_string()),
        ("Finary", "native (built-in, browser CDP)".to_string()),
    ]
    .into_iter()
    .map(|(label, value)| {
        json!({
            "label": label,
            "value": value.trim(),
            "managed_externally": true,
            "status": if value.trim().is_empty() { "missing" } else { "configured" }
        })
    })
    .collect::<Vec<_>>();

    let credentials = vec![
        (
            "llm_token",
            "LLM API token",
            vec!["ALFRED_LLM_TOKEN"],
            "Managed externally",
        ),
        (
            "alphavantage_api_key",
            "AlphaVantage API key",
            vec!["ALPHAVANTAGE_API_KEY"],
            "Managed externally",
        ),
        (
            "finary_login",
            "Finary login",
            vec!["FINARY_EMAIL", "FINARY_PASSWORD"],
            "Managed externally",
        ),
        (
            "finary_mfa_code",
            "Finary MFA code",
            vec!["FINARY_MFA_CODE"],
            "Provided when needed",
        ),
    ]
    .into_iter()
    .map(|(id, label, env_names, managed_label)| {
        let configured = env_names.iter().all(|name| {
            env::var(name)
                .ok()
                .map(|value| !value.trim().is_empty())
                .unwrap_or(false)
        });
        json!({
            "id": id,
            "label": label,
            "value": if configured { "configured" } else { "missing" },
            "managed_externally": true,
            "detail": if configured { managed_label } else { "Missing external configuration" }
        })
    })
    .collect::<Vec<_>>();

    json!({
        "endpoints": endpoints,
        "credentials": credentials
    })
}

// ── User preferences (first-run + persisted) ─────────────────────

fn resolve_preferences_path() -> std::path::PathBuf {
    resolve_runtime_settings_path()
        .parent()
        .unwrap_or(std::path::Path::new("."))
        .join("user-preferences.json")
}

pub fn get_user_preferences() -> serde_json::Value {
    let path = resolve_preferences_path();
    if path.exists() {
        read_json_file(&path).unwrap_or_else(|_| json!({}))
    } else {
        json!({})
    }
}

/// Preference keys whose value is a keyed map (`{ key -> value }`) and must
/// deep-merge by key on save, so persisting one entry never clobbers the
/// others. Setting an inner value to `null` deletes only that entry; setting
/// the whole key to `null` deletes the map. Writers send only the entries they
/// change — never a copy of the whole map, which would resurrect entries
/// removed in the meantime.
const KEYED_MERGE_KEYS: &[&str] = &[
    "guidelines_by_account",
    // Watchlist Curation v2 (D3 / D4):
    "watchlist_by_account",
    "watchlist_feedback_by_account",
    // Finary account hide/show choices, keyed by Finary account slug.
    "account_visibility",
    // Investment account name -> linked cash account slug, or "__none__".
    "cash_account_links",
    // CSV header fingerprint -> cached parsing spec.
    "csv_parsing_specs",
];

/// Serialises every read-merge-write of `user-preferences.json`. Tauri runs
/// each `save_user_preferences_local` on its own blocking thread: without the
/// lock two concurrent saves read the same file and the later write drops the
/// earlier one's keys (lost update).
static PREFERENCES_WRITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Merge a partial preferences patch into `existing` (pure). Top-level keys
/// replace, `null` deletes, `KEYED_MERGE_KEYS` merge entry by entry.
fn merge_user_preferences(existing: &mut serde_json::Value, patch: &serde_json::Value) {
    if !existing.is_object() {
        *existing = json!({});
    }
    let (Some(existing_obj), Some(patch_obj)) = (existing.as_object_mut(), patch.as_object()) else {
        return;
    };
    for (key, new_val) in patch_obj {
        if new_val.is_null() {
            existing_obj.remove(key);
            continue;
        }
        if let (true, Some(new_map)) = (KEYED_MERGE_KEYS.contains(&key.as_str()), new_val.as_object()) {
            let slot = existing_obj.entry(key.clone()).or_insert_with(|| json!({}));
            if !slot.is_object() {
                *slot = json!({});
            }
            if let Some(map) = slot.as_object_mut() {
                for (entry, val) in new_map {
                    if val.is_null() {
                        map.remove(entry);
                    } else {
                        map.insert(entry.clone(), val.clone());
                    }
                }
            }
            continue;
        }
        existing_obj.insert(key.clone(), new_val.clone());
    }
}

/// Apply a partial patch to `user-preferences.json` (see
/// `merge_user_preferences`). Callers send only what they change.
pub fn save_user_preferences(prefs: &serde_json::Value) -> Result<()> {
    let _guard = PREFERENCES_WRITE_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let path = resolve_preferences_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut existing = if path.exists() {
        read_json_file(&path).unwrap_or_else(|_| json!({}))
    } else {
        json!({})
    };
    merge_user_preferences(&mut existing, prefs);
    if let Some(links) = prefs.get("cash_account_links") {
        let saved = existing
            .get("cash_account_links")
            .and_then(|v| v.as_object())
            .map(|m| m.len())
            .unwrap_or(0);
        crate::debug_log(&format!(
            "user_preferences: cash_account_links patch {links} -> {saved} saved links"
        ));
    }
    crate::storage::write_json_file(&path, &existing)
}

pub fn get_payload() -> Result<serde_json::Value> {
    let definitions = definitions_json();
    let overrides = read_overrides();
    let definitions_map = definitions
        .as_object()
        .ok_or_else(|| anyhow!("runtime_settings_definitions_invalid"))?;
    let mut values = serde_json::Map::new();
    for (key, definition) in definitions_map {
        let value = if let Some(override_value) = overrides.get(key) {
            normalize_value(key, override_value)?
        } else if let Some(env_value) = value_from_env(key) {
            normalize_value(key, &env_value)?
        } else {
            definition
                .get("defaultValue")
                .cloned()
                .ok_or_else(|| anyhow!("runtime_settings_definition_missing_default:{key}"))?
        };
        values.insert(key.clone(), value);
    }
    Ok(json!({
        "values": values,
        "overrides": overrides,
        "definitions": definitions,
        "advanced": build_advanced_payload()
    }))
}

pub fn patch(patch: &serde_json::Value) -> Result<serde_json::Value> {
    let patch_map = patch
        .as_object()
        .ok_or_else(|| anyhow!("runtime_settings_payload_invalid"))?;
    let mut next_overrides = read_overrides();
    for (key, value) in patch_map {
        let should_remove = match value {
            serde_json::Value::Null => true,
            serde_json::Value::String(text) => text.trim().is_empty(),
            _ => false,
        };
        if should_remove {
            next_overrides.remove(key);
            continue;
        }
        next_overrides.insert(key.clone(), normalize_value(key, value)?);
    }
    let path = resolve_runtime_settings_path();
    write_json_file(&path, &serde_json::Value::Object(next_overrides))?;
    get_payload()
}

pub fn reset() -> Result<serde_json::Value> {
    let path = resolve_runtime_settings_path();
    write_json_file(&path, &json!({}))?;
    get_payload()
}

#[cfg(test)]
mod migration_tests {
    use super::*;

    fn map(v: serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
        v.as_object().cloned().unwrap()
    }

    #[test]
    fn native_oauth_backend_is_migrated_to_codex_and_fallback_flag_dropped() {
        let mut overrides = map(json!({
            "llm_backend": "native-oauth",
            "llm_backend_auto_fallback": 1,
            "openai_api_key": "sk-kept",
        }));
        assert_eq!(migrate_removed_settings(&mut overrides), Migration { changed: true, undo_codex_auto_swap: false });
        assert_eq!(serde_json::Value::Object(overrides.clone()), json!({
            "llm_backend": "codex",
            "openai_api_key": "sk-kept",
        }));
        // Idempotent: a migrated file is left alone.
        assert_eq!(migrate_removed_settings(&mut overrides), Migration::default());
    }

    #[test]
    fn automatic_codex_key_swap_markers_are_dropped_and_the_swap_undone() {
        let mut overrides = map(json!({
            "llm_backend": "codex",
            "codex_auth_auto_fallback": 1,
            "codex_auth_oauth_retry_after_ms": 1_700_000_000_000_i64,
            "openai_api_key": "sk-kept",
        }));
        assert_eq!(migrate_removed_settings(&mut overrides), Migration { changed: true, undo_codex_auto_swap: true });
        assert_eq!(serde_json::Value::Object(overrides.clone()), json!({
            "llm_backend": "codex",
            "openai_api_key": "sk-kept",
        }));
        assert_eq!(migrate_removed_settings(&mut overrides), Migration::default());
    }

    #[test]
    fn a_chosen_codex_key_is_not_undone() {
        // Flag 0: the API key was the user's own choice (Settings).
        let mut overrides = map(json!({ "codex_auth_auto_fallback": 0 }));
        assert_eq!(migrate_removed_settings(&mut overrides), Migration { changed: true, undo_codex_auto_swap: false });
        assert!(overrides.is_empty());
        assert!(normalize_value("codex_auth_auto_fallback", &json!(1)).is_err());
        assert!(normalize_value("codex_auth_oauth_retry_after_ms", &json!(0)).is_err());
    }

    #[test]
    fn current_backends_are_not_migrated() {
        for backend in ["codex", "native"] {
            let mut overrides = map(json!({ "llm_backend": backend }));
            assert_eq!(migrate_removed_settings(&mut overrides), Migration::default());
            assert_eq!(overrides["llm_backend"], json!(backend));
        }
    }

    #[test]
    fn llm_backend_accepts_only_codex_and_native() {
        assert_eq!(normalize_value("llm_backend", &json!("native")).unwrap(), json!("native"));
        assert_eq!(normalize_value("llm_backend", &json!("codex")).unwrap(), json!("codex"));
        assert!(normalize_value("llm_backend", &json!("native-oauth")).is_err());
        assert!(normalize_value("llm_backend_auto_fallback", &json!(1)).is_err());
    }

    #[test]
    fn merge_replaces_top_level_and_merges_keyed_maps() {
        let mut existing = json!({
            "tier": "free",
            "cash_account_links": { "A": "cash-a", "B": "__none__" },
        });
        merge_user_preferences(&mut existing, &json!({
            "tier": "paid",
            "cash_account_links": { "B": null, "C": "cash-c" },
        }));
        assert_eq!(existing, json!({
            "tier": "paid",
            "cash_account_links": { "A": "cash-a", "C": "cash-c" },
        }));
        merge_user_preferences(&mut existing, &json!({ "cash_account_links": null }));
        assert_eq!(existing, json!({ "tier": "paid" }));
    }
}
