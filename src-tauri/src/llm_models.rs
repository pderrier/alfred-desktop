//! Shared LLM model ranking, selection and error classification.
//!
//! Single home for everything that decides *which* model a call uses and
//! *how* an LLM failure is classified, shared by the codex app-server path
//! (`codex.rs` — codex mode) and the direct API path
//! (`openai_client.rs` — native mode):
//!
//! - [`model_score`] / [`rank_models`]: generic `gpt-<major>.<minor>[-suffix]`
//!   ranking (any future major — gpt-6.x, gpt-7.x — outranks older ones).
//! - [`order_candidates`]: preference order explicit override > user's codex
//!   config model (migrated if a migration is known) > catalog default >
//!   ranking heuristic.
//! - [`UnusableModels`]: models the provider rejected with `model_not_found`
//!   are never picked again this session (process-wide [`unusable_models`]).
//! - [`run_with_model_fallback`]: run one call, and on a model-unavailable
//!   rejection mark the model unusable and retry once with the next candidate.
//! - [`classify_llm_error`]: run-fatal vs request-fatal vs transient, so retry
//!   loops never retry a rejection that can only fail again.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};

use anyhow::{anyhow, Result};
use serde_json::Value;

/// Error-code prefix for "the provider refused the model". Recognised by
/// [`is_model_unavailable_error`] and surfaced verbatim as the run's
/// `error_code` (see `helpers::infer_error_code`).
pub const MODEL_UNAVAILABLE_CODE: &str = "llm_model_unavailable";

/// Native (API-key) mode only: model used when `/v1/models` cannot be listed
/// and no override is configured. The codex path never needs it — when the
/// app-server catalog is unknown it omits `model` and lets codex apply the
/// user's own configured default.
pub const LAST_RESORT_API_MODEL: &str = "gpt-5";

// ── Ranking ───────────────────────────────────────────────────────

/// Model ids that are not chat/agentic text models (never pick them).
const NON_TEXT_MARKERS: &[&str] = &[
    "audio", "realtime", "transcribe", "tts", "image", "embedding", "moderation", "search",
];

/// Parse `gpt-<major>[.<minor>]` from a model id. Returns `(major, minor)`
/// where `minor` is `None` when absent or non-numeric (`gpt-4o`, `gpt-5`).
fn gpt_version(name: &str) -> Option<(u32, Option<u32>)> {
    let token = name.strip_prefix("gpt-")?.split('-').next()?;
    let (major_part, minor_part) = match token.split_once('.') {
        Some((maj, min)) => (maj, Some(min)),
        None => (token, None),
    };
    let major_digits: String = major_part.chars().take_while(|c| c.is_ascii_digit()).collect();
    let major: u32 = major_digits.parse().ok()?;
    // "4o" → major 4 with a non-numeric tail: no minor.
    let minor = if major_digits.len() == major_part.len() {
        minor_part.and_then(|m| m.parse::<u32>().ok())
    } else {
        None
    };
    Some((major, minor))
}

/// Score a model id for ranking. Higher is better; 0 = unrecognised.
///
/// `gpt-<major>.<minor>` scores `major*100 + minor` for every major ≥ 5 (and
/// for 4.x with an explicit minor), so gpt-6.2 > gpt-5.5 > gpt-5.4 > gpt-5 >
/// gpt-4.1 without listing any concrete model. Suffixes (`-codex`, `-mini`)
/// do not change the score — [`variant_rank`] breaks the tie.
pub fn model_score(name: &str) -> i64 {
    let lower = name.to_ascii_lowercase();
    if NON_TEXT_MARKERS.iter().any(|m| lower.contains(m)) {
        return 0;
    }
    match gpt_version(&lower) {
        // gpt-4 / gpt-4o rank below the o-series reasoning models.
        Some((4, None)) => 380,
        Some((major, minor)) => i64::from(major) * 100 + i64::from(minor.unwrap_or(0)),
        None if lower.starts_with("o4") => 395,
        None if lower.starts_with("o3") => 390,
        None if lower.starts_with("o1") => 385,
        None => 0,
    }
}

/// Tie-break between same-version variants: the base model first, then
/// specialised variants (`-codex`, `-turbo`), then down-sized ones (`-mini`,
/// `-nano`).
fn variant_rank(name: &str) -> u8 {
    let lower = name.to_ascii_lowercase();
    let suffix = lower
        .strip_prefix("gpt-")
        .and_then(|rest| rest.split_once('-').map(|(_, s)| s.to_string()));
    match suffix {
        None => 2,
        Some(s) if s.contains("mini") || s.contains("nano") => 0,
        Some(_) => 1,
    }
}

/// Rank model ids best-first (stable for equal keys, duplicates removed).
pub fn rank_models(models: &[String]) -> Vec<String> {
    let mut ranked: Vec<String> = Vec::with_capacity(models.len());
    for m in models {
        if !ranked.contains(m) {
            ranked.push(m.clone());
        }
    }
    ranked.sort_by(|a, b| {
        (model_score(b), variant_rank(b)).cmp(&(model_score(a), variant_rank(a)))
    });
    ranked
}

// ── Codex app-server catalog (`model/list`) ───────────────────────

/// One entry of the codex app-server `model/list` response. Observed schema
/// (codex-cli 0.141–0.145): `{id, model, displayName, hidden, isDefault,
/// upgrade, upgradeInfo{model,…}, availabilityNux, …}`. Parsed tolerantly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogEntry {
    pub id: String,
    pub is_default: bool,
    pub hidden: bool,
    /// Model the catalog recommends migrating to (`upgrade` / `upgradeInfo.model`).
    pub upgrade: Option<String>,
}

fn str_field<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|k| v.get(*k).and_then(|x| x.as_str()))
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn bool_field(v: &Value, keys: &[&str]) -> bool {
    keys.iter().any(|k| v.get(*k).and_then(|x| x.as_bool()) == Some(true))
}

/// Parse one `model/list` result page. Returns the entries and the
/// `nextCursor` (if the catalog is paginated).
pub fn parse_catalog_page(result: &Value) -> (Vec<CatalogEntry>, Option<String>) {
    let entries = ["data", "models", "items"]
        .iter()
        .find_map(|k| result.get(*k).and_then(|v| v.as_array()))
        .map(|arr| {
            arr.iter()
                .filter_map(|m| {
                    let id = str_field(m, &["id", "model", "slug"])?.to_string();
                    let upgrade = m
                        .get("upgrade")
                        .and_then(|u| u.as_str().or_else(|| u.get("model").and_then(|x| x.as_str())))
                        .or_else(|| m.pointer("/upgradeInfo/model").and_then(|x| x.as_str()))
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && *s != id)
                        .map(String::from);
                    Some(CatalogEntry {
                        id,
                        is_default: bool_field(m, &["isDefault", "is_default"]),
                        hidden: bool_field(m, &["hidden"]),
                        upgrade,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let next = str_field(result, &["nextCursor", "next_cursor"]).map(String::from);
    (entries, next)
}

/// Where the user's own model preference comes from.
#[derive(Debug, Default, Clone)]
pub struct ModelPreferences {
    /// Explicit overrides, tried first and unconditionally (env
    /// `ALFRED_MODEL`, the native-mode `openai_model` setting).
    pub explicit: Vec<String>,
    /// The model configured in the user's codex `config.toml` (`model`).
    pub configured: Option<String>,
    /// codex `notice.model_migrations` (old → new).
    pub migrations: HashMap<String, String>,
}

/// Order the candidate models for a session, best first:
/// 1. explicit overrides;
/// 2. the user's codex config model — its migration target first (from the
///    config's `model_migrations` or the catalog's `upgrade`), then the
///    configured model itself — when the catalog lists it (or the catalog is
///    unknown);
/// 3. the catalog's `isDefault` entry;
/// 4. every other visible catalog entry by [`rank_models`].
///
/// Hidden catalog entries are never proposed.
pub fn order_candidates(prefs: &ModelPreferences, catalog: &[CatalogEntry]) -> Vec<String> {
    let visible: Vec<&CatalogEntry> = catalog.iter().filter(|e| !e.hidden).collect();
    let in_catalog = |id: &str| catalog.is_empty() || visible.iter().any(|e| e.id == id);

    let mut ordered: Vec<String> = Vec::new();
    let mut push = |id: &str| {
        let id = id.trim();
        if !id.is_empty() && !ordered.iter().any(|o| o == id) {
            ordered.push(id.to_string());
        }
    };

    for m in &prefs.explicit {
        push(m);
    }
    if let Some(configured) = prefs.configured.as_deref() {
        let migrated = prefs.migrations.get(configured).cloned().or_else(|| {
            visible.iter().find(|e| e.id == configured).and_then(|e| e.upgrade.clone())
        });
        if let Some(target) = migrated.as_deref() {
            if in_catalog(target) {
                push(target);
            }
        }
        if in_catalog(configured) {
            push(configured);
        }
    }
    for e in visible.iter().filter(|e| e.is_default) {
        push(&e.id);
    }
    let rest: Vec<String> = visible.iter().map(|e| e.id.clone()).collect();
    for m in rank_models(&rest) {
        push(&m);
    }
    ordered
}

// ── Light model (run narration) ───────────────────────────────────

/// Model-family marker of the light models used for run narration (short
/// cosmetic toasts): any catalog id containing it qualifies (`gpt-6-luna`,
/// `gpt-5.6-luna`, …) — never a hardcoded full id.
pub const LIGHT_MODEL_MARKER: &str = "luna";

/// Candidates for a light call: every `luna` id, best-ranked first, then the
/// normal candidate order (used as-is when the catalog has no light model,
/// and as the fallback when the provider refuses the light ones).
pub fn light_first(candidates: &[String]) -> Vec<String> {
    let light: Vec<String> = candidates
        .iter()
        .filter(|m| m.to_ascii_lowercase().contains(LIGHT_MODEL_MARKER))
        .cloned()
        .collect();
    let mut ordered = rank_models(&light);
    for m in candidates {
        if !ordered.contains(m) {
            ordered.push(m.clone());
        }
    }
    ordered
}

// ── Unusable-model set ────────────────────────────────────────────

/// Models the provider refused (`model_not_found`) — never selected again.
#[derive(Default)]
pub struct UnusableModels {
    set: Mutex<HashSet<String>>,
}

impl UnusableModels {
    fn guard(&self) -> std::sync::MutexGuard<'_, HashSet<String>> {
        self.set.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Remember that the provider refused `model`.
    pub fn mark(&self, model: &str) {
        self.guard().insert(model.trim().to_string());
    }

    /// Forget every rejection — called when the account/auth changes, since a
    /// different account may have access to a different catalog.
    pub fn clear(&self) {
        self.guard().clear();
    }

    /// Pick the first candidate the provider has not refused.
    /// - `Ok(None)`: no candidate is known (caller lets the provider default apply);
    /// - `Ok(Some(m))`: use `m`;
    /// - `Err(llm_model_unavailable:…)`: every known candidate was refused — fatal.
    pub fn select(&self, candidates: &[String]) -> Result<Option<String>> {
        if candidates.is_empty() {
            return Ok(None);
        }
        let unusable = self.guard();
        match candidates.iter().find(|c| !unusable.contains(c.as_str())) {
            Some(m) => Ok(Some(m.clone())),
            None => Err(anyhow!(
                "{MODEL_UNAVAILABLE_CODE}:no usable AI model for this account — the provider rejected: {}",
                candidates.join(", ")
            )),
        }
    }
}

/// The process-wide set shared by the codex and native paths.
pub fn unusable_models() -> &'static UnusableModels {
    static UNUSABLE: OnceLock<UnusableModels> = OnceLock::new();
    UNUSABLE.get_or_init(UnusableModels::default)
}

/// Run `call` with the selected model; if the provider refuses that model,
/// mark it in `unusable` and retry ONCE with the next candidate.
///
/// `select` returns the model to use (see [`UnusableModels::select`]); `call` performs
/// one complete request with it (`None` = provider default). A refusal that
/// cannot fall back (provider default refused, or the retry refused too) is
/// re-tagged `llm_model_unavailable:` so callers classify it as run-fatal.
pub fn run_with_model_fallback<C, T>(
    ctx: &mut C,
    unusable: &UnusableModels,
    mut select: impl FnMut(&mut C) -> Result<Option<String>>,
    mut call: impl FnMut(&mut C, Option<&str>) -> Result<T>,
) -> Result<T> {
    let mut model = select(ctx)?;
    let mut retried = false;
    loop {
        let err = match call(ctx, model.as_deref()) {
            Ok(v) => return Ok(v),
            Err(e) => e,
        };
        let msg = err.to_string();
        if !is_model_unavailable_error(&msg) {
            return Err(err);
        }
        let label = model.as_deref().unwrap_or("provider default");
        if let Some(rejected) = model.as_deref() {
            unusable.mark(rejected);
        }
        crate::debug_log(&format!("llm_models: model '{label}' rejected by the provider: {}", truncate(&msg, 300)));
        if model.is_none() || retried {
            return Err(anyhow!(
                "{MODEL_UNAVAILABLE_CODE}:the AI model '{label}' is not available for this account ({})",
                truncate(&msg, 300)
            ));
        }
        retried = true;
        model = select(ctx)?;
        crate::debug_log(&format!(
            "llm_models: retrying with model '{}'",
            model.as_deref().unwrap_or("provider default")
        ));
    }
}

fn truncate(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

// ── Error classification ──────────────────────────────────────────

/// How an LLM call failure should be handled by retry loops.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LlmErrorClass {
    /// Nothing in this run can succeed (model refused with no fallback, auth
    /// invalid). Never retry; fail the run with the message.
    RunFatal,
    /// This request can never succeed as sent (HTTP 400 invalid request,
    /// context overflow). Never retry it verbatim.
    RequestFatal,
    /// Capacity / transport hiccup — retrying after a backoff can succeed.
    Transient,
    /// Anything else (no retry, like before).
    Other,
}

/// Provider refused the model itself (not the request content).
pub fn is_model_unavailable_error(msg: &str) -> bool {
    msg.contains(MODEL_UNAVAILABLE_CODE)
        || msg.contains("model_not_found")
        || msg.contains("model_not_in_accessible_catalog")
}

pub fn classify_llm_error(msg: &str) -> LlmErrorClass {
    const RUN_FATAL: &[&str] = &[
        "codex_unauthorized",
        "openai_api_key_missing",
        "openai_api_error:401",
        "invalid_api_key",
        // Sign in with ChatGPT (native backend) — see `openai_client` / `siwc`.
        "chatgpt_not_signed_in",
        "chatgpt_reauth_required",
        "chatgpt_plan_usage_disabled",
        "chatgpt_access_denied",
        "chatgpt_usage_limit",
        // Codex: the ChatGPT plan's usage limit (`UsageLimitExceeded`).
        "codex_usage_limit",
        // API-key account out of credits (429 `insufficient_quota`).
        "openai_insufficient_quota",
        "chatgpt_refresh_failed",
        "chatgpt_registration_unreadable",
    ];
    const REQUEST_FATAL: &[&str] = &[
        "invalid_request_error",
        "codex_context_exceeded",
        "openai_api_error:400",
        "chatgpt_unsupported_capability",
    ];
    const TRANSIENT: &[&str] = &[
        "chatgpt_refresh_unavailable",
        "chatgpt_unavailable",
        "openai_stream_incomplete",
        "at capacity",
        "stream disconnected",
        "systemError",
        "os error",
        "connection",
        "Network Error",
    ];
    if is_model_unavailable_error(msg) || RUN_FATAL.iter().any(|m| msg.contains(m)) {
        LlmErrorClass::RunFatal
    } else if REQUEST_FATAL.iter().any(|m| msg.contains(m)) {
        LlmErrorClass::RequestFatal
    } else if TRANSIENT.iter().any(|m| msg.contains(m)) {
        LlmErrorClass::Transient
    } else {
        LlmErrorClass::Other
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn light_first_prefers_the_best_ranked_luna_then_keeps_normal_order() {
        // codex 0.179 catalog shape (2026-12-21).
        let candidates = ids(&["gpt-6.3-astra", "gpt-6.2-astra", "gpt-5.6-luna", "gpt-6-luna", "gpt-5.5"]);
        assert_eq!(
            light_first(&candidates),
            ids(&["gpt-6-luna", "gpt-5.6-luna", "gpt-6.3-astra", "gpt-6.2-astra", "gpt-5.5"])
        );
    }

    #[test]
    fn light_first_without_a_light_model_is_the_normal_order() {
        let candidates = ids(&["gpt-6.3-astra", "gpt-5.5"]);
        assert_eq!(light_first(&candidates), candidates);
        assert!(light_first(&[]).is_empty());
    }

    #[test]
    fn refused_light_model_falls_back_to_the_next_candidate() {
        let unusable = UnusableModels::default();
        let order = light_first(&ids(&["gpt-6.3-astra", "gpt-6-luna"]));
        assert_eq!(unusable.select(&order).unwrap().as_deref(), Some("gpt-6-luna"));
        unusable.mark("gpt-6-luna");
        assert_eq!(unusable.select(&order).unwrap().as_deref(), Some("gpt-6.3-astra"));
    }
    use serde_json::json;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn score_is_generic_over_major_versions() {
        assert!(model_score("gpt-6.2") > model_score("gpt-5.5"));
        assert!(model_score("gpt-5.5") > model_score("gpt-5.4"));
        assert!(model_score("gpt-7") > model_score("gpt-6.9"));
        assert!(model_score("gpt-5.10") > model_score("gpt-5.9"));
        assert!(model_score("gpt-5.2") > model_score("gpt-5.1"));
        assert!(model_score("gpt-5.1") > model_score("gpt-5"));
        assert!(model_score("gpt-5") > model_score("gpt-4.1"));
        assert!(model_score("gpt-4.1") > model_score("o4-mini"));
        assert!(model_score("o4-mini") > model_score("o3-mini"));
        assert!(model_score("o3-mini") > model_score("gpt-4o"));
        assert!(model_score("gpt-4o") > model_score("text-embedding-ada-002"));
        assert_eq!(model_score("text-embedding-3-small"), 0);
        assert_eq!(model_score("gpt-6.2-audio-preview"), 0, "non-text variants never picked");
    }

    #[test]
    fn suffix_variants_share_score_and_rank_base_first() {
        assert_eq!(model_score("gpt-5.4-mini"), model_score("gpt-5.4"));
        assert_eq!(model_score("gpt-5.3-codex"), model_score("gpt-5.3"));
        assert_eq!(model_score("gpt-6.2-codex"), model_score("gpt-6.2"));
        assert_eq!(
            rank_models(&s(&["gpt-5.4-mini", "gpt-5.4-codex", "gpt-5.4", "gpt-5.2"])),
            s(&["gpt-5.4", "gpt-5.4-codex", "gpt-5.4-mini", "gpt-5.2"])
        );
        assert_eq!(
            rank_models(&s(&["gpt-5.4", "gpt-6.2-mini", "gpt-5.5", "gpt-6.2"])),
            s(&["gpt-6.2", "gpt-6.2-mini", "gpt-5.5", "gpt-5.4"])
        );
    }

    #[test]
    fn rank_keeps_unrecognised_models_last_in_input_order() {
        assert_eq!(rank_models(&s(&["unknown-1", "unknown-2"])), s(&["unknown-1", "unknown-2"]));
        assert_eq!(rank_models(&s(&["gpt-4o", "gpt-4.1"]))[0], "gpt-4.1");
    }

    /// Real codex-cli 0.141 `model/list` result (Windows prod, 2026-12-21),
    /// trimmed to the fields that matter.
    fn prod_catalog_result() -> Value {
        json!({
            "data": [
                {"id": "gpt-5.5", "model": "gpt-5.5", "upgrade": null, "upgradeInfo": null,
                 "availabilityNux": {"message": "GPT-5.5 is now available in Codex."},
                 "hidden": false, "isDefault": true},
                {"id": "gpt-5.4", "model": "gpt-5.4", "upgrade": null, "upgradeInfo": null,
                 "availabilityNux": null, "hidden": false, "isDefault": false},
                {"id": "gpt-5.4-mini", "model": "gpt-5.4-mini", "upgrade": null,
                 "hidden": false, "isDefault": false},
                {"id": "gpt-5.3-codex", "model": "gpt-5.3-codex", "upgrade": "gpt-5.4",
                 "upgradeInfo": {"model": "gpt-5.4"}, "hidden": false, "isDefault": false},
                {"id": "gpt-5.2", "model": "gpt-5.2", "upgrade": "gpt-5.4",
                 "upgradeInfo": {"model": "gpt-5.4"}, "hidden": false, "isDefault": false}
            ],
            "nextCursor": null
        })
    }

    #[test]
    fn parse_catalog_page_reads_codex_model_list_schema() {
        let (entries, next) = parse_catalog_page(&prod_catalog_result());
        assert_eq!(next, None);
        assert_eq!(entries.len(), 5);
        assert_eq!(entries[0], CatalogEntry {
            id: "gpt-5.5".into(), is_default: true, hidden: false, upgrade: None,
        });
        assert_eq!(entries[3].upgrade.as_deref(), Some("gpt-5.4"));
    }

    #[test]
    fn parse_catalog_page_is_tolerant() {
        let (entries, next) = parse_catalog_page(&json!({
            "models": [{"model": "gpt-6.2"}, {"slug": "x", "hidden": true}, {"nope": 1}],
            "nextCursor": "abc"
        }));
        assert_eq!(next.as_deref(), Some("abc"));
        assert_eq!(entries.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(), vec!["gpt-6.2", "x"]);
        assert!(entries[1].hidden);
        assert!(parse_catalog_page(&json!({})).0.is_empty());
    }

    #[test]
    fn order_prefers_configured_migration_over_catalog_default() {
        // The prod case: config model gpt-5.3-codex (migration → gpt-5.4),
        // catalog default gpt-5.5 (refused by the backend).
        let (catalog, _) = parse_catalog_page(&prod_catalog_result());
        let prefs = ModelPreferences {
            explicit: vec![],
            configured: Some("gpt-5.3-codex".into()),
            migrations: HashMap::from([("gpt-5.3-codex".into(), "gpt-5.4".into())]),
        };
        assert_eq!(
            order_candidates(&prefs, &catalog),
            s(&["gpt-5.4", "gpt-5.3-codex", "gpt-5.5", "gpt-5.4-mini", "gpt-5.2"])
        );
    }

    #[test]
    fn order_puts_explicit_override_first_then_default_then_ranked() {
        let (catalog, _) = parse_catalog_page(&prod_catalog_result());
        let prefs = ModelPreferences { explicit: vec!["my-model".into()], ..Default::default() };
        assert_eq!(
            order_candidates(&prefs, &catalog),
            s(&["my-model", "gpt-5.5", "gpt-5.4", "gpt-5.4-mini", "gpt-5.3-codex", "gpt-5.2"])
        );
    }

    #[test]
    fn order_uses_catalog_upgrade_and_skips_configured_absent_or_hidden() {
        let catalog = vec![
            CatalogEntry { id: "gpt-6.2".into(), is_default: false, hidden: false, upgrade: None },
            CatalogEntry { id: "gpt-5.5".into(), is_default: false, hidden: false, upgrade: Some("gpt-6.2".into()) },
            CatalogEntry { id: "secret".into(), is_default: true, hidden: true, upgrade: None },
        ];
        let migrate = ModelPreferences { configured: Some("gpt-5.5".into()), ..Default::default() };
        assert_eq!(order_candidates(&migrate, &catalog), s(&["gpt-6.2", "gpt-5.5"]));
        let absent = ModelPreferences { configured: Some("gpt-4.9".into()), ..Default::default() };
        assert_eq!(order_candidates(&absent, &catalog), s(&["gpt-6.2", "gpt-5.5"]));
        // Unknown catalog: the configured model is still the best guess.
        assert_eq!(order_candidates(&absent, &[]), s(&["gpt-4.9"]));
    }

    #[test]
    fn select_skips_unusable_and_fails_when_exhausted() {
        let unusable = UnusableModels::default();
        let cands = s(&["gpt-6.2", "gpt-5.5"]);
        assert_eq!(unusable.select(&cands).unwrap().as_deref(), Some("gpt-6.2"));
        unusable.mark("gpt-6.2");
        assert_eq!(unusable.select(&cands).unwrap().as_deref(), Some("gpt-5.5"));
        unusable.mark("gpt-5.5");
        let err = unusable.select(&cands).unwrap_err().to_string();
        assert!(err.starts_with("llm_model_unavailable:"), "{err}");
        assert_eq!(classify_llm_error(&err), LlmErrorClass::RunFatal);
        assert_eq!(unusable.select(&[]).unwrap(), None);
        unusable.clear();
        assert_eq!(unusable.select(&cands).unwrap().as_deref(), Some("gpt-6.2"));
    }

    fn refusal(model: &str) -> anyhow::Error {
        anyhow!(
            "codex_rpc_error:code=-1:{{\"type\":\"error\",\"status\":400,\"error\":{{\"type\":\"invalid_request_error\",\
             \"message\":\"The '{model}' model is not supported when using Codex with a ChatGPT account.\",\
             \"code\":\"model_not_found\",\"subreason\":\"model_not_in_accessible_catalog\"}}}}"
        )
    }

    #[test]
    fn fallback_retries_once_with_next_candidate_on_model_not_found() {
        // An inaccessible gpt-6.x falls back to the next candidate.
        let unusable = UnusableModels::default();
        let cands = rank_models(&s(&["gpt-5.4", "gpt-6.2", "gpt-5.5"]));
        let mut used: Vec<String> = Vec::new();
        let out = run_with_model_fallback(
            &mut used,
            &unusable,
            |_| unusable.select(&cands),
            |used, m| {
                let m = m.unwrap().to_string();
                used.push(m.clone());
                if m == "gpt-6.2" { Err(refusal(&m)) } else { Ok(m) }
            },
        )
        .unwrap();
        assert_eq!(out, "gpt-5.5");
        assert_eq!(used, s(&["gpt-6.2", "gpt-5.5"]));
        // Remembered: the next call goes straight to the usable model.
        assert_eq!(unusable.select(&cands).unwrap().as_deref(), Some("gpt-5.5"));
    }

    #[test]
    fn fallback_gives_up_after_one_retry_with_run_fatal_error() {
        let unusable = UnusableModels::default();
        let cands = s(&["gpt-5.5", "gpt-5.4", "gpt-5.2"]);
        let mut calls = 0u32;
        let err = run_with_model_fallback(
            &mut calls,
            &unusable,
            |_| unusable.select(&cands),
            |calls, m| -> Result<()> {
                *calls += 1;
                Err(refusal(m.unwrap()))
            },
        )
        .unwrap_err()
        .to_string();
        assert_eq!(calls, 2, "exactly one retry");
        assert!(err.starts_with("llm_model_unavailable:"), "{err}");
        assert_eq!(classify_llm_error(&err), LlmErrorClass::RunFatal);
        // The third candidate is still available to the next call.
        assert_eq!(unusable.select(&cands).unwrap().as_deref(), Some("gpt-5.2"));
    }

    #[test]
    fn fallback_passes_other_errors_through_untouched() {
        let mut calls = 0u32;
        let err = run_with_model_fallback(
            &mut calls,
            &UnusableModels::default(),
            |_| Ok(Some("gpt-5.4".to_string())),
            |calls, _| -> Result<()> {
                *calls += 1;
                Err(anyhow!("codex_rate_limited:slow down"))
            },
        )
        .unwrap_err();
        assert_eq!(calls, 1);
        assert_eq!(err.to_string(), "codex_rate_limited:slow down");
    }

    #[test]
    fn fallback_with_provider_default_refused_is_fatal_without_retry() {
        let mut calls = 0u32;
        let err = run_with_model_fallback(
            &mut calls,
            &UnusableModels::default(),
            |_| Ok(None),
            |calls, m| -> Result<()> {
                assert!(m.is_none());
                *calls += 1;
                Err(refusal("gpt-x"))
            },
        )
        .unwrap_err()
        .to_string();
        assert_eq!(calls, 1);
        assert!(err.starts_with("llm_model_unavailable:"));
    }

    #[test]
    fn classification_separates_fatal_from_transient() {
        // The exact prod error string must be run-fatal (not "systemError" transient).
        assert_eq!(classify_llm_error(&refusal("gpt-5.5").to_string()), LlmErrorClass::RunFatal);
        assert_eq!(
            classify_llm_error("openai_api_error:404:{\"error\":{\"code\":\"model_not_found\"}}"),
            LlmErrorClass::RunFatal
        );
        assert_eq!(classify_llm_error("codex_unauthorized:login"), LlmErrorClass::RunFatal);
        assert_eq!(
            classify_llm_error("codex_rpc_error:code=-1:{\"status\":400,\"error\":{\"type\":\"invalid_request_error\"}}"),
            LlmErrorClass::RequestFatal
        );
        assert_eq!(classify_llm_error("codex_context_exceeded:too long"), LlmErrorClass::RequestFatal);
        assert_eq!(classify_llm_error("codex_rpc_error:Selected model is at capacity"), LlmErrorClass::Transient);
        assert_eq!(classify_llm_error("stream disconnected before completion"), LlmErrorClass::Transient);
        assert_eq!(classify_llm_error("thread status systemError"), LlmErrorClass::Transient);
        assert_eq!(classify_llm_error("os error 10060"), LlmErrorClass::Transient);
        assert_eq!(classify_llm_error("something odd"), LlmErrorClass::Other);
    }
}
