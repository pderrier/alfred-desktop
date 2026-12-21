//! ChatGPT plan usage limit — one state for every engine, read without a
//! model call — and the opt-in "API key for this analysis" scope.
//!
//! * Codex engine: `account/rateLimits/read` on a short-lived app-server
//!   (`codex::read_usage`), parsed by [`usage_from_rate_limits`].
//! * Native engine signed in with ChatGPT (SIWC): there is no read endpoint;
//!   the state is the last `chatgpt_usage_limit` refusal observed by
//!   `openai_client` ([`record_limit_reached`]), with the reset time taken
//!   from the response ([`reset_from_limit_response`]) when it carries one.
//! * API-key credentials have no plan limit: always `ok`.
//!
//! A limited plan is never "not connected": the connection stays valid and
//! the UI shows « Limite d'usage atteinte ». Nothing here switches billing on
//! its own — an analysis bills the API key only inside an [`ApiKeyRunScope`]
//! the user asked for when launching it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use anyhow::Result;
use serde_json::{json, Value};

/// Usage of the plan behind the active credential.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Usage {
    /// Analyses can start.
    Available,
    /// The plan's included usage is exhausted until `resets_at_ms` (epoch
    /// ms, local display is the UI's job) when known.
    Limited { resets_at_ms: Option<u64> },
}

/// `llm_usage_status_local` payload.
///
/// `state`: `ok` | `limited` | `signed_out` | `unavailable`;
/// `credential`: `chatgpt` | `apikey` | `none`;
/// `reason` (unavailable only): `network` | `no_binary` | `error`.
pub fn status_payload(engine: &str, credential: &str, usage: &Usage) -> Value {
    let (state, resets_at_ms) = match usage {
        Usage::Available => ("ok", None),
        Usage::Limited { resets_at_ms } => ("limited", *resets_at_ms),
    };
    json!({
        "state": state,
        "engine": engine,
        "credential": credential,
        "resets_at_ms": resets_at_ms,
        "reason": Value::Null,
    })
}

/// The usage could not be read: signed out (`reason = None`) or unavailable.
pub fn failure_payload(engine: &str, credential: &str, reason: Option<&str>) -> Value {
    json!({
        "state": if reason.is_some() { "unavailable" } else { "signed_out" },
        "engine": engine,
        "credential": credential,
        "resets_at_ms": Value::Null,
        "reason": reason,
    })
}

// ── Codex `account/rateLimits/read` ──────────────────────────────────

fn window_of(snapshot: &Value, name: &str) -> Option<(f64, Option<u64>)> {
    let window = snapshot.get(name).filter(|w| w.is_object())?;
    let used = window.get("usedPercent").and_then(Value::as_f64)?;
    let resets = window
        .get("resetsAt")
        .and_then(Value::as_i64)
        .filter(|s| *s > 0)
        .map(|s| s as u64 * 1000);
    Some((used, resets))
}

/// Usage from a codex `account/rateLimits/read` response (codex ≥ 0.179):
///
/// * `ordinaryUsageAllowed` is the backend's verdict; when it is `null`
///   ("unavailable") the snapshot's `rateLimitReachedType` / an exhausted
///   window / a reached spend control decide;
/// * purchased Codex credits (`credits.hasCredits` / `unlimited`) keep
///   analyses running past the included usage, as in Codex itself;
/// * the reset time is the latest reset among the exhausted windows (both
///   must reset before usage is back), else the backend banner's `reset_at`.
pub fn usage_from_rate_limits(response: &Value) -> Usage {
    let snapshot = response.get("rateLimits").cloned().unwrap_or(Value::Null);
    let windows: Vec<(f64, Option<u64>)> =
        ["primary", "secondary"].iter().filter_map(|w| window_of(&snapshot, w)).collect();
    let exhausted_resets: Vec<Option<u64>> =
        windows.iter().filter(|(used, _)| *used >= 100.0).map(|(_, r)| *r).collect();
    let blocked = match response.get("ordinaryUsageAllowed").and_then(Value::as_bool) {
        Some(allowed) => !allowed,
        None => {
            snapshot.get("rateLimitReachedType").is_some_and(|t| !t.is_null())
                || snapshot.get("spendControlReached").and_then(Value::as_bool) == Some(true)
                || !exhausted_resets.is_empty()
        }
    };
    let credits = snapshot.get("credits");
    let flag = |name: &str| credits.and_then(|c| c.get(name)).and_then(Value::as_bool) == Some(true);
    if !blocked || flag("hasCredits") || flag("unlimited") {
        return Usage::Available;
    }
    let banner_reset = response
        .pointer("/rateLimitUpsell/reset_at")
        .and_then(Value::as_i64)
        .filter(|s| *s > 0)
        .map(|s| s as u64 * 1000);
    let resets_at_ms = exhausted_resets.into_iter().flatten().max().or(banner_reset);
    Usage::Limited { resets_at_ms }
}

// ── Native (SIWC) 429 usage limit ────────────────────────────────────

/// Reset time (epoch ms) carried by a usage-limit refusal, if any:
/// the `x-codex-{primary,secondary}-reset-at` headers of the exhausted
/// windows (`…-used-percent` ≥ 100; latest wins), else the body's
/// `error.resets_at` (epoch s) / `error.resets_in_seconds`, else
/// `retry-after` (seconds). `header` looks a header up by lowercase name.
pub fn reset_from_limit_response(header: &dyn Fn(&str) -> Option<String>, body: &str, now_ms: u64) -> Option<u64> {
    let num = |name: &str| header(name).and_then(|v| v.trim().parse::<f64>().ok());
    let from_headers = ["primary", "secondary"]
        .iter()
        .filter(|w| num(&format!("x-codex-{w}-used-percent")).is_some_and(|u| u >= 100.0))
        .filter_map(|w| num(&format!("x-codex-{w}-reset-at")))
        .filter(|s| *s > 0.0)
        .map(|s| s as u64 * 1000)
        .max();
    if from_headers.is_some() {
        return from_headers;
    }
    let parsed: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let error = parsed.get("error").unwrap_or(&parsed);
    if let Some(at) = error.get("resets_at").and_then(Value::as_f64).filter(|s| *s > 0.0) {
        return Some(at as u64 * 1000);
    }
    let in_seconds = error
        .get("resets_in_seconds")
        .and_then(Value::as_f64)
        .or_else(|| num("retry-after"))
        .filter(|s| *s > 0.0)?;
    Some(now_ms + (in_seconds * 1000.0) as u64)
}

/// Response headers [`reset_from_limit_response`] reads (lowercase).
pub const LIMIT_HEADERS: [&str; 5] = [
    "x-codex-primary-used-percent",
    "x-codex-primary-reset-at",
    "x-codex-secondary-used-percent",
    "x-codex-secondary-reset-at",
    "retry-after",
];

/// Usage-limit refusals seen on the native ChatGPT credential:
/// `Some(resets_at_ms)` while a limit holds.
#[derive(Default)]
pub struct ObservedLimit(Mutex<Option<Option<u64>>>);

impl ObservedLimit {
    pub const fn new() -> Self {
        Self(Mutex::new(None))
    }

    fn slot(&self) -> std::sync::MutexGuard<'_, Option<Option<u64>>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A ChatGPT plan call was refused for its usage limit.
    pub fn reached(&self, resets_at_ms: Option<u64>) {
        *self.slot() = Some(resets_at_ms);
    }

    /// A ChatGPT plan call succeeded: whatever limit was seen is over.
    pub fn available(&self) {
        *self.slot() = None;
    }

    /// Current usage; a known reset time that has passed ends the limit.
    pub fn usage(&self, now_ms: u64) -> Usage {
        let mut observed = self.slot();
        match *observed {
            Some(Some(resets)) if resets <= now_ms => {
                *observed = None;
                Usage::Available
            }
            Some(resets_at_ms) => Usage::Limited { resets_at_ms },
            None => Usage::Available,
        }
    }
}

static OBSERVED_LIMIT: ObservedLimit = ObservedLimit::new();

/// A native ChatGPT plan call was refused for its usage limit.
pub fn record_limit_reached(resets_at_ms: Option<u64>) {
    crate::debug_log(&format!("llm_usage: ChatGPT usage limit reached (resets_at_ms={resets_at_ms:?})"));
    OBSERVED_LIMIT.reached(resets_at_ms);
}

/// A native ChatGPT plan call succeeded.
pub fn record_usage_available() {
    OBSERVED_LIMIT.available();
}

/// Current usage status of `engine` (`None`: the configured backend).
/// No model call: codex reads its rate limits, the native engine reports
/// its credential and the observed refusals.
pub fn status(engine: Option<&str>) -> Result<Value> {
    let engine = match engine {
        Some("native") => "native",
        Some(_) => "codex",
        None if crate::llm_backend::current_backend_name() == "native" => "native",
        None => "codex",
    };
    if engine == "codex" {
        return Ok(crate::codex::read_usage());
    }
    if crate::siwc::session().is_selected()? {
        let usage = OBSERVED_LIMIT.usage(crate::helpers::now_epoch_ms());
        return Ok(status_payload("native", "chatgpt", &usage));
    }
    Ok(status_payload("native", "apikey", &Usage::Available))
}

// ── "Utiliser ma clé API pour cette analyse" ─────────────────────────

static API_KEY_RUN: AtomicBool = AtomicBool::new(false);

/// An analysis the user chose to bill to the saved API key is running.
/// Read by the codex app-server spawn (isolated API-key `CODEX_HOME`) and the
/// native credential resolution.
pub fn api_key_run_active() -> bool {
    API_KEY_RUN.load(Ordering::SeqCst)
}

/// Run option asking to bill this analysis to the saved API key.
pub const RUN_CREDENTIAL_OPTION: &str = "llm_credential";

/// Whether the run options ask for the API key (`llm_credential: "api_key"`).
pub fn run_requests_api_key(options: &Value) -> bool {
    options.get(RUN_CREDENTIAL_OPTION).and_then(Value::as_str) == Some("api_key")
}

/// For the lifetime of one analysis, every LLM call of that analysis uses
/// the saved API key; dropping the scope (run end, failure, Stop, panic
/// unwind) returns to the user's own credential. The user's ChatGPT login
/// is never modified, and nothing persists: an app restart mid-run simply
/// ends the scope.
pub struct ApiKeyRunScope {
    codex: bool,
}

impl ApiKeyRunScope {
    pub fn begin() -> Result<Self> {
        let key = crate::runtime_settings::string_direct("openai_api_key").unwrap_or_default();
        let key = key.trim();
        if key.is_empty() {
            return Err(anyhow::anyhow!("api_key_run_missing_key:no OpenAI API key is saved"));
        }
        if API_KEY_RUN.swap(true, Ordering::SeqCst) {
            return Err(anyhow::anyhow!("api_key_run_already_active"));
        }
        let codex = crate::llm_backend::current_backend_name() != "native";
        if codex {
            if let Err(error) = crate::codex::prepare_api_key_home(key) {
                API_KEY_RUN.store(false, Ordering::SeqCst);
                return Err(error);
            }
        }
        crate::debug_log("llm_usage: analysis billed to the API key (user choice for this run)");
        Ok(Self { codex })
    }
}

impl Drop for ApiKeyRunScope {
    fn drop(&mut self) {
        API_KEY_RUN.store(false, Ordering::SeqCst);
        if self.codex {
            crate::codex::release_api_key_home();
        }
        crate::debug_log("llm_usage: API-key analysis scope ended");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `account/rateLimits/read` as codex 0.179 returns it for a ChatGPT Plus
    /// account whose 5-hour window is exhausted (fictional values).
    fn limited_response() -> Value {
        json!({
            "ordinaryUsageAllowed": false,
            "rateLimits": {
                "limitId": "codex", "limitName": null, "normalModelSlug": null,
                "primary": { "usedPercent": 100, "windowDurationMins": 300, "resetsAt": 1_900_000_000 },
                "secondary": { "usedPercent": 41, "windowDurationMins": 10080, "resetsAt": 1_900_400_000 },
                "credits": { "hasCredits": false, "unlimited": false, "balance": "0" },
                "individualLimit": null, "spendControlReached": false, "planType": "plus",
                "rateLimitReachedType": "rate_limit_reached"
            },
            "rateLimitsByLimitId": null,
            "rateLimitResetCredits": { "availableCount": 0, "credits": null },
            "accountId": "acct-fictional",
            "rateLimitUpsell": { "banner_type": "plus_rate_limit_reached", "reset_at": 1_900_000_000 }
        })
    }

    #[test]
    fn exhausted_window_is_limited_until_its_reset() {
        assert_eq!(
            usage_from_rate_limits(&limited_response()),
            Usage::Limited { resets_at_ms: Some(1_900_000_000_000) }
        );
    }

    #[test]
    fn both_windows_exhausted_reset_at_the_later_one() {
        let mut r = limited_response();
        r["rateLimits"]["secondary"]["usedPercent"] = json!(100);
        assert_eq!(usage_from_rate_limits(&r), Usage::Limited { resets_at_ms: Some(1_900_400_000_000) });
    }

    #[test]
    fn allowed_usage_is_available_even_with_high_percentages() {
        let mut r = limited_response();
        r["ordinaryUsageAllowed"] = json!(true);
        r["rateLimits"]["rateLimitReachedType"] = Value::Null;
        assert_eq!(usage_from_rate_limits(&r), Usage::Available);
    }

    #[test]
    fn purchased_credits_keep_analyses_running() {
        let mut r = limited_response();
        r["rateLimits"]["credits"]["hasCredits"] = json!(true);
        assert_eq!(usage_from_rate_limits(&r), Usage::Available);
    }

    #[test]
    fn unknown_verdict_falls_back_on_the_snapshot() {
        let mut r = limited_response();
        r["ordinaryUsageAllowed"] = Value::Null;
        assert!(matches!(usage_from_rate_limits(&r), Usage::Limited { .. }));
        r["rateLimits"]["rateLimitReachedType"] = Value::Null;
        r["rateLimits"]["primary"]["usedPercent"] = json!(62);
        assert_eq!(usage_from_rate_limits(&r), Usage::Available);
    }

    #[test]
    fn limited_without_window_reset_uses_the_banner_reset() {
        let mut r = limited_response();
        r["rateLimits"]["primary"] = Value::Null;
        assert_eq!(usage_from_rate_limits(&r), Usage::Limited { resets_at_ms: Some(1_900_000_000_000) });
        r["rateLimitUpsell"] = Value::Null;
        assert_eq!(usage_from_rate_limits(&r), Usage::Limited { resets_at_ms: None });
    }

    #[test]
    fn payloads_keep_the_connection_and_the_limit_apart() {
        let limited = status_payload("codex", "chatgpt", &Usage::Limited { resets_at_ms: Some(5) });
        assert_eq!(limited["state"], "limited");
        assert_eq!(limited["resets_at_ms"], 5);
        assert_eq!(limited["credential"], "chatgpt");
        assert_eq!(failure_payload("codex", "none", None)["state"], "signed_out");
        let offline = failure_payload("codex", "chatgpt", Some("network"));
        assert_eq!(offline["state"], "unavailable");
        assert_eq!(offline["reason"], "network");
    }

    fn headers(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |name| pairs.iter().find(|(k, _)| *k == name).map(|(_, v)| v.to_string())
    }

    #[test]
    fn limit_reset_from_codex_headers_of_the_exhausted_window() {
        let h = headers(&[
            ("x-codex-primary-used-percent", "100.0"),
            ("x-codex-primary-reset-at", "1900000000"),
            ("x-codex-secondary-used-percent", "40"),
            ("x-codex-secondary-reset-at", "1900400000"),
        ]);
        assert_eq!(reset_from_limit_response(&h, "{}", 0), Some(1_900_000_000_000));
    }

    #[test]
    fn limit_reset_from_body_then_retry_after() {
        let none = headers(&[]);
        let body = r#"{"error":{"code":"subscription_sharing_usage_limit_exceeded","resets_at":1900000000}}"#;
        assert_eq!(reset_from_limit_response(&none, body, 0), Some(1_900_000_000_000));
        let body = r#"{"error":{"type":"usage_limit_reached","resets_in_seconds":120}}"#;
        assert_eq!(reset_from_limit_response(&none, body, 1_000), Some(121_000));
        let retry = headers(&[("retry-after", "60")]);
        assert_eq!(reset_from_limit_response(&retry, "{}", 1_000), Some(61_000));
        assert_eq!(reset_from_limit_response(&none, r#"{"error":{"message":"limit"}}"#, 1_000), None);
    }

    #[test]
    fn observed_limit_holds_until_reset_or_success() {
        let observed = ObservedLimit::new();
        observed.reached(Some(10_000));
        assert_eq!(observed.usage(5_000), Usage::Limited { resets_at_ms: Some(10_000) });
        assert_eq!(observed.usage(10_000), Usage::Available);
        observed.reached(None);
        assert_eq!(observed.usage(99_999_999), Usage::Limited { resets_at_ms: None });
        observed.available();
        assert_eq!(observed.usage(0), Usage::Available);
    }

    #[test]
    fn run_credential_option_is_explicit() {
        assert!(run_requests_api_key(&json!({ "llm_credential": "api_key" })));
        assert!(!run_requests_api_key(&json!({ "llm_credential": "account" })));
        assert!(!run_requests_api_key(&json!({})));
    }
}
