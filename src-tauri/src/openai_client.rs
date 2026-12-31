//! Native OpenAI Responses API client with agentic tool-use loop.
//!
//! Uses the Responses API (`/v1/responses`) which supports both function
//! tools and native web search. The model decides when to search.
//! Tool calls are executed locally via `mcp_server::dispatch_tool_direct()`.
//!
//! Two credentials authenticate the `native` backend (see
//! `docs/llm-dispatcher-map.md`):
//! - the user's OpenAI API key (`AuthKind::ApiKey`);
//! - "Sign in with ChatGPT" (`AuthKind::ChatGpt`, `crate::siwc`): the user's
//!   ChatGPT plan through Alfred's own OAuth client. Selected while the user
//!   is signed in (never silently swapped for the API key). Its route imposes
//!   `store:false` + `stream:true`, rejects `temperature` / `max_output_tokens`
//!   / `metadata` / `previous_response_id` (and the other fields listed in the
//!   SIWC "Preview limitations"), so the tool loop resends the accumulated
//!   conversation every round instead of chaining `previous_response_id`.
//!
//! Prompts, tools, parsing and validation are identical for both credentials
//! (`docs/llm-mode-parity-contract.md`).

use crate::llm_parsing::TurnMessages;
use std::collections::hash_map::DefaultHasher;
use std::env;
use std::hash::{Hash, Hasher};
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use serde_json::{json, Value};

use crate::llm_backend::{InterruptToken, InterruptibleRead, ProgressFn, ToolScope};
use crate::llm_models::CatalogEntry;

const DEFAULT_API_BASE: &str = "https://api.openai.com/v1";
const MAX_RETRIES: usize = 4;
const RETRY_BASE_MS: u64 = 500;
/// Longest `Retry-After` honoured: a longer (or unparseable-but-huge) hint
/// falls back to this, so one throttled call can never stall a line for
/// minutes. The call's deadline still bounds every wait.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);
const MODEL_DISCOVERY_TIMEOUT_SECS: u64 = 30;
const ERROR_BODY_MAX_CHARS: usize = 600;

/// Process-lifetime cache of the `/v1/models` catalog, tagged with the
/// credential it was listed with (each credential sees its own catalog).
/// A failed listing is not cached so the next call retries it.
static CATALOG: Mutex<Option<(AuthKind, Vec<CatalogEntry>)>> = Mutex::new(None);

/// Set once the ChatGPT-plan route rejected the web search tool: later rounds
/// of this session run without it (graceful degradation, logged).
static CHATGPT_WEB_SEARCH_REJECTED: AtomicBool = AtomicBool::new(false);

/// Forget per-account caches (catalog, web-search rejection). Called when the
/// signed-in ChatGPT account or the auth source changes.
pub fn reset_account_caches() {
    *CATALOG.lock().unwrap_or_else(|e| e.into_inner()) = None;
    CHATGPT_WEB_SEARCH_REJECTED.store(false, Ordering::SeqCst);
}

// ── Credentials ───────────────────────────────────────────────────

/// Which credential authenticates a native-mode request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AuthKind {
    ApiKey,
    ChatGpt,
}

impl AuthKind {
    fn label(self) -> &'static str {
        match self {
            Self::ApiKey => "api_key",
            Self::ChatGpt => "chatgpt",
        }
    }

    /// Run-statistics auth kind: `apikey` or `siwc` (Sign in with ChatGPT).
    fn telemetry_kind(self) -> &'static str {
        match self {
            Self::ApiKey => "apikey",
            Self::ChatGpt => "siwc",
        }
    }
}

/// A bearer credential for `/v1` requests.
pub(crate) trait BearerSource: Send + Sync {
    fn kind(&self) -> AuthKind;
    fn bearer(&self) -> Result<String>;
    /// A replacement bearer after a 401 on `stale` (ChatGPT refresh).
    fn after_unauthorized(&self, stale: &str) -> Result<String>;
}

struct ApiKeyAuth {
    key: String,
}

impl BearerSource for ApiKeyAuth {
    fn kind(&self) -> AuthKind {
        AuthKind::ApiKey
    }
    fn bearer(&self) -> Result<String> {
        Ok(self.key.clone())
    }
    fn after_unauthorized(&self, _stale: &str) -> Result<String> {
        Err(anyhow!("openai_api_error:401:the API key was rejected"))
    }
}

struct ChatGptAuth;

impl BearerSource for ChatGptAuth {
    fn kind(&self) -> AuthKind {
        AuthKind::ChatGpt
    }
    fn bearer(&self) -> Result<String> {
        crate::siwc::session().bearer()
    }
    fn after_unauthorized(&self, stale: &str) -> Result<String> {
        crate::siwc::session().bearer_after_unauthorized(stale)
    }
}

/// The resolved credential + the base URL it may be sent to.
pub(crate) struct NativeAuth {
    source: Box<dyn BearerSource>,
    base: String,
}

impl NativeAuth {
    fn kind(&self) -> AuthKind {
        self.source.kind()
    }
}

fn api_key() -> Result<String> {
    if let Ok(key) = env::var("OPENAI_API_KEY") {
        let k = key.trim().to_string();
        if !k.is_empty() {
            return Ok(k);
        }
    }
    if let Ok(prefs) = crate::runtime_settings::string_direct("openai_api_key") {
        let k = prefs.trim().to_string();
        if !k.is_empty() {
            return Ok(k);
        }
    }
    Err(anyhow!(
        "openai_api_key_missing:set OPENAI_API_KEY or configure in settings"
    ))
}

fn api_base() -> String {
    if let Ok(v) = env::var("OPENAI_API_BASE") {
        let t = v.trim().to_string();
        if !t.is_empty() {
            return t.trim_end_matches('/').to_string();
        }
    }
    if let Ok(v) = crate::runtime_settings::string_direct("openai_api_base") {
        let t = v.trim().to_string();
        if !t.is_empty() {
            return t.trim_end_matches('/').to_string();
        }
    }
    DEFAULT_API_BASE.to_string()
}

fn api_key_auth() -> Result<NativeAuth> {
    Ok(NativeAuth { source: Box::new(ApiKeyAuth { key: api_key()? }), base: api_base() })
}

/// ChatGPT sign-in when it is the selected source, else the API key. The
/// ChatGPT bearer only ever goes to `api.openai.com` — a custom
/// `openai_api_base` (proxy) must never receive the user's OAuth token.
///
/// Inside an API-key analysis scope (the user chose « Utiliser ma clé API
/// pour cette analyse ») the API key serves that analysis.
fn resolve_native_auth() -> Result<NativeAuth> {
    if crate::llm_usage::api_key_run_active() {
        return api_key_auth();
    }
    if crate::siwc::session().is_selected()? {
        if api_base() != DEFAULT_API_BASE {
            crate::debug_log("openai_client: custom openai_api_base ignored under Sign in with ChatGPT");
        }
        return Ok(NativeAuth { source: Box::new(ChatGptAuth), base: DEFAULT_API_BASE.to_string() });
    }
    api_key_auth()
}

fn trimmed_nonempty(value: String) -> Option<String> {
    let t = value.trim().to_string();
    (!t.is_empty()).then_some(t)
}

// ── Model catalog / selection ─────────────────────────────────────

/// `/v1/models` body → catalog entries. API-key listing: `{data:[{id}]}`.
/// ChatGPT-plan listing: `{models:[{slug, display_name, visibility}]}`, where
/// only `visibility == "list"` entries are meant for selection.
fn catalog_from_models_body(body: &Value) -> Vec<CatalogEntry> {
    let (mut entries, _) = crate::llm_models::parse_catalog_page(body);
    if let Some(models) = body.get("models").and_then(|v| v.as_array()) {
        for entry in &mut entries {
            let visibility = models
                .iter()
                .find(|m| m.get("slug").or_else(|| m.get("id")).and_then(|v| v.as_str()) == Some(entry.id.as_str()))
                .and_then(|m| m.get("visibility"))
                .and_then(|v| v.as_str());
            if visibility.is_some_and(|v| v != "list") {
                entry.hidden = true;
            }
        }
    }
    entries
}

/// GET `{base}/models`, refreshing the ChatGPT token once on a 401.
fn list_catalog(auth: &NativeAuth) -> Result<Vec<CatalogEntry>> {
    let agent = crate::net::agent_builder()
        .timeout(Duration::from_secs(MODEL_DISCOVERY_TIMEOUT_SECS))
        .build();
    let url = format!("{}/models", auth.base);
    let mut bearer = auth.source.bearer()?;
    let mut refreshed = false;
    let resp = loop {
        match agent.get(&url).set("Authorization", &format!("Bearer {bearer}")).call() {
            Ok(resp) => break resp,
            Err(ureq::Error::Status(401, resp)) if auth.kind() == AuthKind::ChatGpt => {
                let body = resp.into_string().unwrap_or_default();
                if refreshed {
                    return Err(anyhow!("chatgpt_reauth_required:model listing refused ({})", truncate(&body)));
                }
                bearer = auth.source.after_unauthorized(&bearer)?;
                refreshed = true;
            }
            Err(ureq::Error::Status(status, resp)) => {
                let body = resp.into_string().unwrap_or_default();
                return Err(match classify_responses_error(auth.kind(), status, &body) {
                    HttpErrorAction::Fail(msg) | HttpErrorAction::Retry(msg) | HttpErrorAction::Unauthorized(msg) | HttpErrorAction::WebSearchRejected(msg) => {
                        anyhow!("model_list_failed:{msg}")
                    }
                });
            }
            Err(e) => return Err(anyhow!("model_list_failed:{e}")),
        }
    };
    let body: Value = resp.into_json().unwrap_or(json!({}));
    let entries = catalog_from_models_body(&body);
    if entries.iter().all(|e| e.hidden) {
        return Err(anyhow!("no_models_available"));
    }
    Ok(entries)
}

/// Ordered model candidates: env `ALFRED_MODEL` > setting `openai_model` >
/// the catalog ranked by `llm_models::order_candidates`.
///
/// API key: when the catalog cannot be listed, `LAST_RESORT_API_MODEL` stands
/// in for it. ChatGPT plan: the catalog is the account's entitlement, so a
/// listing failure is returned as-is and overrides outside the catalog are
/// dropped (the `openai_model` setting defaults to an API-only model).
fn model_candidates(auth: &NativeAuth) -> Result<Vec<String>> {
    let kind = auth.kind();
    let mut explicit: Vec<String> = [
        env::var("ALFRED_MODEL").ok(),
        crate::runtime_settings::string_direct("openai_model").ok(),
    ]
    .into_iter()
    .flatten()
    .filter_map(trimmed_nonempty)
    .collect();

    let mut cached = CATALOG.lock().unwrap_or_else(|e| e.into_inner());
    if cached.as_ref().is_none_or(|(k, _)| *k != kind) {
        *cached = None;
        match list_catalog(auth) {
            Ok(entries) => {
                crate::debug_log(&format!("openai_client: {} models listed ({})", entries.len(), kind.label()));
                *cached = Some((kind, entries));
            }
            Err(err) if kind == AuthKind::ChatGpt => return Err(err),
            Err(err) => crate::debug_log(&format!(
                "openai_client: model listing failed ({err}), falling back to {}",
                crate::llm_models::LAST_RESORT_API_MODEL
            )),
        }
    }
    let entries = match cached.as_ref() {
        Some((_, entries)) => entries.clone(),
        None => vec![CatalogEntry {
            id: crate::llm_models::LAST_RESORT_API_MODEL.to_string(),
            is_default: false,
            hidden: false,
            upgrade: None,
        }],
    };
    if kind == AuthKind::ChatGpt {
        explicit.retain(|m| {
            let listed = entries.iter().any(|e| !e.hidden && &e.id == m);
            if !listed {
                crate::debug_log(&format!("openai_client: model override '{m}' is not in the ChatGPT plan catalog, ignored"));
            }
            listed
        });
    }
    let prefs = crate::llm_models::ModelPreferences { explicit, ..Default::default() };
    Ok(crate::llm_models::order_candidates(&prefs, &entries))
}

/// The model the next request uses: the first candidate the provider has not
/// refused. `Err(llm_model_unavailable:…)` once every candidate was refused.
fn select_model(auth: &NativeAuth) -> Result<Option<String>> {
    crate::llm_models::unusable_models().select(&model_candidates(auth)?)
}

/// Whether a model is a reasoning model (o-series) that doesn't support temperature.
fn is_reasoning_model(name: &str) -> bool {
    name.starts_with("o1") || name.starts_with("o3") || name.starts_with("o4")
}

/// Models that return reasoning items (o-series, gpt-5 and later). With
/// `store:false` those items only survive a resend when their encrypted
/// content is requested.
fn emits_reasoning_items(name: &str) -> bool {
    is_reasoning_model(name) || crate::llm_models::model_score(name) >= 500
}

fn data_dir() -> PathBuf {
    crate::paths::resolve_runtime_state_dir()
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(crate::paths::default_data_dir)
}

// ── Tool definitions (Responses API format) ───────────────────────

/// Tools offered to the model: the alfred-mcp functions and the hosted web
/// search `scope` allows (`web_search`: the account supports it).
pub(crate) fn build_tools(scope: ToolScope, web_search: bool) -> Vec<Value> {
    let mut offered = crate::mcp_server::tool_definitions_openai();
    offered.push(crate::mcp_server::openai_definition(&crate::chat_context::dossier_tool_definition()));
    let mut tools: Vec<Value> = offered
        .into_iter()
        .filter(|t| scope.allows_function(t.get("name").and_then(|v| v.as_str()).unwrap_or_default()))
        .map(|mut t| {
            t["type"] = json!("function");
            t
        })
        .collect();
    if web_search && scope.allows_web_search() {
        // Native web search — model decides when to search
        tools.push(json!({"type": "web_search_preview"}));
    }
    tools
}

// ── Request body + conversation state ─────────────────────────────

/// Body of one `/v1/responses` request.
///
/// API key: unchanged historical body (temperature 0.3 for non-reasoning
/// models, `previous_response_id` chaining).
/// ChatGPT plan: `store:false` + `stream:true`, none of the fields the route
/// rejects, and encrypted reasoning requested so the resent history carries
/// it (there is no server-side state to chain).
pub(crate) fn build_request_body(
    kind: AuthKind,
    model: &str,
    input: &[Value],
    tools: &[Value],
    previous_response_id: Option<&str>,
) -> Value {
    let mut body = json!({
        "model": model,
        "input": input,
        "tools": tools,
        "stream": true,
    });
    if is_reasoning_model(model) {
        // Reasoning models (o-series): no temperature, use reasoning effort instead
        body["reasoning"] = json!({"effort": "medium"});
    }
    match kind {
        AuthKind::ApiKey => {
            if !is_reasoning_model(model) {
                body["temperature"] = json!(0.3);
            }
            if let Some(prev_id) = previous_response_id {
                body["previous_response_id"] = json!(prev_id);
            }
        }
        AuthKind::ChatGpt => {
            body["store"] = json!(false);
            if emits_reasoning_items(model) {
                body["include"] = json!(["reasoning.encrypted_content"]);
            }
        }
    }
    body
}

/// Tool-loop conversation state.
///
/// API key: each round sends only the new items and chains the server-side
/// response with `previous_response_id`. ChatGPT plan (`store:false`, no
/// `previous_response_id`): each round resends the whole accumulated input —
/// the prompt, every output item the model produced, every tool result.
pub(crate) struct Conversation {
    kind: AuthKind,
    input: Vec<Value>,
    previous_response_id: Option<String>,
}

impl Conversation {
    pub(crate) fn new(kind: AuthKind, prompt: &str) -> Self {
        Self {
            kind,
            input: vec![json!({ "role": "user", "content": prompt })],
            previous_response_id: None,
        }
    }

    pub(crate) fn input(&self) -> &[Value] {
        &self.input
    }

    pub(crate) fn previous_response_id(&self) -> Option<&str> {
        self.previous_response_id.as_deref()
    }

    /// Record a completed round: its output items and the tool results that
    /// answer its function calls.
    pub(crate) fn record_round(&mut self, response_id: String, output_items: &[Value], tool_outputs: Vec<Value>) {
        match self.kind {
            AuthKind::ApiKey => {
                self.previous_response_id = Some(response_id);
                self.input = tool_outputs;
            }
            AuthKind::ChatGpt => {
                self.input.extend(output_items.iter().map(replayable_item));
                self.input.extend(tool_outputs);
            }
        }
    }
}

/// An output item resent as input under `store:false`: server-side item IDs
/// refer to nothing stored, so they are dropped (the same rule Codex applies
/// on this route); everything else — `call_id`, arguments, encrypted
/// reasoning — is kept verbatim.
fn replayable_item(item: &Value) -> Value {
    let mut item = item.clone();
    if let Some(obj) = item.as_object_mut() {
        obj.remove("id");
    }
    item
}

// ── Error classification ──────────────────────────────────────────

/// What to do with a non-2xx `/v1/responses` (or `/v1/models`) answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HttpErrorAction {
    /// Transient: back off and retry the same request.
    Retry(String),
    /// ChatGPT 401: refresh the token once, then retry.
    Unauthorized(String),
    /// ChatGPT route refused the web search tool: drop it and retry.
    WebSearchRejected(String),
    /// Final: surface this error message.
    Fail(String),
}

fn truncate(text: &str) -> String {
    if text.chars().count() <= ERROR_BODY_MAX_CHARS {
        return text.to_string();
    }
    let cut: String = text.chars().take(ERROR_BODY_MAX_CHARS).collect();
    format!("{cut}…")
}

/// `(code, param, message)` of an error body: the Responses `error` object,
/// or the direct-admission `{"detail": "..."}` shape (SIWC "Errors and
/// recovery": "Do not assume every failure has the standard API error object").
fn error_fields(body: &str) -> (String, String, String) {
    let parsed: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let err = parsed.get("error");
    let s = |v: Option<&Value>| v.and_then(|x| x.as_str()).unwrap_or_default().to_string();
    let code = crate::siwc::oauth::error_code_of(&parsed).unwrap_or_default();
    let param = s(err.and_then(|e| e.get("param")));
    let mut message = s(err.and_then(|e| e.get("message")));
    if message.is_empty() {
        message = s(parsed.get("detail"));
    }
    if message.is_empty() {
        message = truncate(body);
    }
    (code, param, message)
}

fn mentions_web_search(param: &str, message: &str) -> bool {
    param.contains("web_search") || message.contains("web_search")
}

/// Map an HTTP error of the Responses API to a recovery action.
pub(crate) fn classify_responses_error(kind: AuthKind, status: u16, body: &str) -> HttpErrorAction {
    let generic = || format!("openai_api_error:{status}:{}", truncate(body));
    if kind == AuthKind::ApiKey {
        // `insufficient_quota` (429) is the account's billing quota, not a
        // throttle: retrying cannot succeed — same stance as the ChatGPT
        // plan usage limit.
        if status == 429 && error_fields(body).0 == "insufficient_quota" {
            return HttpErrorAction::Fail(format!("openai_insufficient_quota:{}", error_fields(body).2));
        }
        return if status == 429 || status >= 500 {
            HttpErrorAction::Retry(generic())
        } else {
            HttpErrorAction::Fail(generic())
        };
    }
    let (code, param, message) = error_fields(body);
    match (status, code.as_str()) {
        (_, "subscription_sharing_usage_limit_exceeded") => {
            HttpErrorAction::Fail(format!("chatgpt_usage_limit:{message}"))
        }
        (_, "subscription_sharing_user_not_eligible") => {
            HttpErrorAction::Fail(format!("chatgpt_access_denied:not_eligible:{message}"))
        }
        (_, "subscription_sharing_route_not_supported") => {
            HttpErrorAction::Fail(format!("chatgpt_access_denied:route_not_supported:{message}"))
        }
        (_, c) if c.starts_with("chatpass_v2_") => {
            HttpErrorAction::Fail(format!("chatgpt_access_denied:{c}:{message}"))
        }
        (_, "subscription_sharing_invalid_user") | (401, _) => {
            HttpErrorAction::Unauthorized(format!("{status}:{code}:{message}"))
        }
        (_, "subscription_sharing_usage_unavailable" | "subscription_sharing_user_unavailable") => {
            HttpErrorAction::Retry(format!("chatgpt_unavailable:{code}:{message}"))
        }
        (400, _) if mentions_web_search(&param, &message) => HttpErrorAction::WebSearchRejected(format!("{code}:{param}:{message}")),
        (400, "subscription_sharing_unsupported_capability") if param == "model" => {
            // Same handling as any refused model: mark it, try the next one.
            HttpErrorAction::Fail(format!("chatgpt_unsupported_capability:model_not_found:{message}"))
        }
        (400, "subscription_sharing_unsupported_capability") => {
            HttpErrorAction::Fail(format!("chatgpt_unsupported_capability:{param}:{message}"))
        }
        (403, _) => HttpErrorAction::Fail(format!("chatgpt_access_denied:policy:{message}")),
        (429, _) | (500.., _) => HttpErrorAction::Retry(generic()),
        _ => HttpErrorAction::Fail(generic()),
    }
}

// ── Public API ────────────────────────────────────────────────────

/// Execute a prompt via the Responses API with tool-use loop.
/// Sends prompt → model returns output items → execute function_call items
/// → send tool results as new input → repeat until model returns message.
pub fn run_prompt(
    prompt: &str,
    timeout_ms: u64,
    on_progress: Option<ProgressFn>,
    artifacts: Option<&crate::agentos_artifacts::ArtifactContext>,
    scope: ToolScope,
) -> Result<Value> {
    run_messages(prompt, timeout_ms, on_progress, artifacts, scope).map(|messages| final_value(&messages, artifacts))
}

/// `run_prompt` for a text answer: the model's final message, as is.
pub fn run_text_prompt(prompt: &str, timeout_ms: u64, scope: ToolScope) -> Result<String> {
    run_messages(prompt, timeout_ms, None, None, scope).map(|messages| messages.final_text())
}

fn run_messages(
    prompt: &str,
    timeout_ms: u64,
    on_progress: Option<ProgressFn>,
    artifacts: Option<&crate::agentos_artifacts::ArtifactContext>,
    scope: ToolScope,
) -> Result<TurnMessages> {
    // Issued now: a Stop from here on interrupts the call (see
    // `llm_backend::interrupt_in_flight`).
    let interrupt = InterruptToken::capture();
    let auth = resolve_native_auth()?;
    // Same model fallback as the codex path: a refused model is marked
    // unusable process-wide and the request is retried once with the next.
    crate::llm_models::run_with_model_fallback(
        &mut (),
        crate::llm_models::unusable_models(),
        |_| select_model(&auth),
        |_, model| {
            let model = model.unwrap_or(crate::llm_models::LAST_RESORT_API_MODEL);
            run_messages_with_model(prompt, timeout_ms, &on_progress, artifacts, model, &auth, scope, interrupt)
        },
    )
}

// ── Run narration over Sign in with ChatGPT ───────────────────────

/// Whether run narration can go direct over the user's ChatGPT sign-in
/// (Alfred's own SIWC registration active and connected — local status, no
/// network). Independent of the analysis backend.
pub fn siwc_narration_available() -> bool {
    let status = crate::siwc::session().status();
    status.get("selected").and_then(|v| v.as_bool()) == Some(true)
        && status.get("connected").and_then(|v| v.as_bool()) == Some(true)
}

/// `/v1/responses` body of one narration call: the usual body for `kind`
/// (under ChatGPT: `store:false`, `stream:true`, none of the rejected
/// fields) with no tool and low reasoning effort on reasoning-capable models.
pub(crate) fn build_narration_body(kind: AuthKind, model: &str, prompt: &str) -> Value {
    let input = vec![json!({ "role": "user", "content": prompt })];
    let mut body = build_request_body(kind, model, &input, &[], None);
    if let Some(obj) = body.as_object_mut() {
        // One-shot call: no reasoning item is ever resent.
        obj.remove("include");
    }
    if emits_reasoning_items(model) {
        body["reasoning"] = json!({ "effort": "low" });
    }
    body
}

/// Run-narration prompt sent DIRECT to the Responses API (never through
/// codex): with the SIWC bearer to `api.openai.com` when the ChatGPT sign-in
/// is available, else with the native backend's API key. Light model family
/// first, same refusal fallback as analysis. Returns `{ "text": … }`.
pub fn run_narration_prompt(prompt: &str, timeout_ms: u64, on_progress: Option<ProgressFn>) -> Result<Value> {
    let auth = if siwc_narration_available() {
        NativeAuth { source: Box::new(ChatGptAuth), base: DEFAULT_API_BASE.to_string() }
    } else {
        api_key_auth()?
    };
    let kind = auth.kind();
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    crate::llm_models::run_with_model_fallback(
        &mut (),
        crate::llm_models::unusable_models(),
        |_| crate::llm_models::unusable_models().select(&crate::llm_models::light_first(&model_candidates(&auth)?)),
        |_, model| {
            let model = model.ok_or_else(|| anyhow!("chatgpt_no_model:the ChatGPT plan catalog is empty"))?;
            let body = build_narration_body(kind, model, prompt);
            crate::debug_log(&format!("openai_client: narration, auth={} model={model} timeout={timeout_ms}ms", kind.label()));
            let streamed = call_responses_streamed(&auth.base, auth.source.as_ref(), &body, &on_progress, deadline, None, None)
                .map_err(|e| match e {
                    RoundError::Failed(err) => err,
                    RoundError::WebSearchRejected(msg) => anyhow!(msg),
                })?;
            let (_, messages) = collect_output(&streamed.output_items, 1, &None);
            Ok(json!({ "text": messages.final_text() }))
        },
    )
}

/// Final answer of a completed tool loop.
fn final_value(messages: &TurnMessages, artifacts: Option<&crate::agentos_artifacts::ArtifactContext>) -> Value {
    // Same behavior as Codex: try JSON extraction, fall back to success marker
    let extracted = messages.json(|text| extract_json_result(text).ok());
    if let Some(ctx) = artifacts {
        crate::agentos_artifacts::record_decision(
            ctx,
            "llm.output.parse",
            "llm.output.parse",
            json!({ "json_extracted": extracted.is_some() }),
            None,
            None,
        );
    }
    extracted.unwrap_or_else(|| json!({"ok": true, "mcp_turn": true, "agent_text_chars": messages.final_text().len()}))
}

/// Execute one round's function calls; returns their `function_call_output`
/// items. A function outside `scope` is refused, never run.
fn execute_tool_calls(
    scope: ToolScope,
    function_calls: &[(String, String, String)],
    round: usize,
    on_progress: &Option<ProgressFn>,
    artifacts: Option<&crate::agentos_artifacts::ArtifactContext>,
) -> Vec<Value> {
    let dd = data_dir();
    let mut outputs = Vec::with_capacity(function_calls.len());
    for (call_id, name, arguments) in function_calls {
        if let Some(ref cb) = on_progress {
            cb(0, round, &format!("tool:{name}"));
        }
        crate::debug_log(&format!("openai_client: calling tool {name}"));
        if let Some(ctx) = artifacts {
            let mut hasher = DefaultHasher::new();
            arguments.hash(&mut hasher);
            let args_fingerprint = format!("{:016x}", hasher.finish());
            crate::agentos_artifacts::record_decision(
                ctx,
                "llm.tool.dispatch",
                "llm.tool.dispatch",
                json!({
                    "tool": name,
                    "args_fingerprint": args_fingerprint,
                }),
                None,
                None,
            );
        }

        let args: Value = serde_json::from_str(arguments).unwrap_or(json!({}));
        let tool_result = if scope.allows_function(name) {
            crate::mcp_server::dispatch_tool_direct(&dd, name, &args)
        } else {
            json!({ "error": format!("tool_not_available:{name}") })
        };
        let result_str = if let Some(s) = tool_result.as_str() {
            s.to_string()
        } else {
            serde_json::to_string(&tool_result).unwrap_or_else(|_| "{}".to_string())
        };

        outputs.push(json!({
            "type": "function_call_output",
            "call_id": call_id,
            "output": result_str,
        }));
    }
    outputs
}

/// Split a round's output items into function calls and messages.
fn collect_output(output_items: &[Value], round: usize, on_progress: &Option<ProgressFn>) -> (Vec<(String, String, String)>, TurnMessages) {
    let mut function_calls: Vec<(String, String, String)> = Vec::new(); // (call_id, name, arguments)
    let mut messages = TurnMessages::default();
    if let Some(ref cb) = on_progress {
        crate::line_provenance::native_web_search_labels(output_items).iter().for_each(|label| cb(0, round, label));
    }
    let str_of = |item: &Value, key: &str, default: &str| -> String {
        item.get(key).and_then(|v| v.as_str()).unwrap_or(default).to_string()
    };
    for (index, item) in output_items.iter().enumerate() {
        let item_type = item.get("type").and_then(|v| v.as_str()).unwrap_or_default();
        match item_type {
            "function_call" => function_calls.push((
                str_of(item, "call_id", ""),
                str_of(item, "name", ""),
                str_of(item, "arguments", "{}"),
            )),
            "message" => {
                let id = index.to_string();
                messages.record(&id, &str_of(item, "phase", ""), "");
                // Extract text from content array
                if let Some(content) = item.get("content").and_then(|v| v.as_array()) {
                    for part in content {
                        if part.get("type").and_then(|v| v.as_str()) == Some("output_text") {
                            if let Some(text) = part.get("text").and_then(|v| v.as_str()) {
                                messages.push_delta(&id, text);
                            }
                        }
                    }
                }
            }
            "web_search_call" => {
                // Web search executed by OpenAI — logged but no action needed
                let status = item.get("status").and_then(|v| v.as_str()).unwrap_or("unknown");
                crate::debug_log(&format!("openai_client: web_search_call status={status}"));
                if let Some(ref cb) = on_progress {
                    cb(0, round, "searching the web\u{2026}");
                }
            }
            "reasoning" => {}
            _ => {
                crate::debug_log(&format!("openai_client: unknown output item type={item_type}"));
            }
        }
    }
    (function_calls, messages)
}

/// One full Responses-API tool loop with an explicit model. `interrupt`
/// stops it between rounds and mid-request (`call_responses_streamed`).
#[allow(clippy::too_many_arguments)]
fn run_messages_with_model(
    prompt: &str,
    timeout_ms: u64,
    on_progress: &Option<ProgressFn>,
    artifacts: Option<&crate::agentos_artifacts::ArtifactContext>,
    model: &str,
    auth: &NativeAuth,
    scope: ToolScope,
    interrupt: InterruptToken,
) -> Result<TurnMessages> {
    let kind = auth.kind();
    if let Some(ctx) = artifacts {
        crate::agentos_artifacts::merge_runtime_data(ctx, json!({ "model": model, "auth_source": kind.label() }));
    }
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut web_search = !(kind == AuthKind::ChatGpt && CHATGPT_WEB_SEARCH_REJECTED.load(Ordering::SeqCst));
    let mut tools = build_tools(scope, web_search);
    let max_rounds = scope.max_rounds();

    crate::debug_log(&format!(
        "openai_client: responses api, auth={} model={model} tools={} timeout={timeout_ms}ms",
        kind.label(),
        tools.len()
    ));

    let mut conversation = Conversation::new(kind, prompt);
    let mut round = 0;
    loop {
        round += 1;
        interrupt.check()?;
        if Instant::now() > deadline {
            return Err(anyhow!("openai_client:timeout_exceeded:{timeout_ms}ms"));
        }

        if let Some(ref cb) = on_progress {
            cb(0, round, &format!("round {round}\u{2026}"));
        }

        let body = build_request_body(kind, model, conversation.input(), &tools, conversation.previous_response_id());
        let streamed = match call_responses_streamed(&auth.base, auth.source.as_ref(), &body, on_progress, deadline, artifacts, Some(interrupt)) {
            Ok(streamed) => streamed,
            Err(RoundError::WebSearchRejected(detail)) if web_search => {
                crate::debug_log(&format!(
                    "openai_client: the ChatGPT plan route rejected the web search tool ({detail}); \
                     continuing WITHOUT web search for this session"
                ));
                CHATGPT_WEB_SEARCH_REJECTED.store(true, Ordering::SeqCst);
                web_search = false;
                tools = build_tools(scope, false);
                round -= 1;
                continue;
            }
            Err(RoundError::WebSearchRejected(detail)) => {
                return Err(anyhow!("chatgpt_unsupported_capability:tools:{detail}"))
            }
            Err(RoundError::Failed(err)) => return Err(err),
        };
        if let Some(ctx) = artifacts {
            if !streamed.usage.is_null() {
                crate::agentos_artifacts::merge_runtime_data(ctx, json!({ "token_usage": streamed.usage }));
            }
        }

        let (function_calls, messages) = collect_output(&streamed.output_items, round, on_progress);

        // If no function calls, we have the final response
        if function_calls.is_empty() {
            crate::debug_log(&format!(
                "openai_client: completed in {round} rounds, {} chars",
                messages.final_text().len()
            ));
            return Ok(messages);
        }

        // Another round would resend the whole conversation (under the
        // ChatGPT plan's store:false) — stop before running the tools when
        // the scope allows no further round.
        if round >= max_rounds {
            let names: Vec<&str> = function_calls.iter().map(|(_, name, _)| name.as_str()).collect();
            return Err(anyhow!(
                "openai_client:max_tool_rounds_exceeded:{max_rounds}:{}",
                names.join(",")
            ));
        }
        let tool_outputs = execute_tool_calls(scope, &function_calls, round, on_progress, artifacts);
        conversation.record_round(streamed.response_id, &streamed.output_items, tool_outputs);
    }
}

/// Validate the API key by calling the models endpoint.
pub fn validate_api_key() -> Result<Value> {
    let auth = api_key_auth()?;
    let key = auth.source.bearer()?;

    let agent = crate::net::agent_builder()
        .timeout(Duration::from_secs(10))
        .build();

    let resp = agent
        .get(&format!("{}/models", auth.base))
        .set("Authorization", &format!("Bearer {key}"))
        .call()
        .map_err(|e| anyhow!("openai_api_key_invalid:{e}"))?;

    let body: Value = resp.into_json().unwrap_or(json!({}));
    let model_count = body
        .get("data")
        .and_then(|v| v.as_array())
        .map(|a| a.len())
        .unwrap_or(0);

    Ok(json!({
        "ok": true,
        "backend": "native",
        "models_available": model_count,
        "model": select_model(&auth).ok().flatten(),
    }))
}

// ── Streaming Responses API call ──────────────────────────────────

/// A completed streamed response.
#[derive(Debug, Default)]
pub(crate) struct StreamedResponse {
    pub response_id: String,
    pub output_items: Vec<Value>,
    pub usage: Value,
}

/// Why a round could not complete.
enum RoundError {
    WebSearchRejected(String),
    Failed(anyhow::Error),
}

/// A failure while reading the event stream.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum StreamFailure {
    Retryable(String),
    Fatal(String),
}

/// Record a retried attempt: in the artifacts trail and as a `retry:<reason>`
/// telemetry label, counted per run (and per line) by `run_stats`.
fn record_retry(
    artifacts: Option<&crate::agentos_artifacts::ArtifactContext>,
    on_progress: &Option<ProgressFn>,
    attempt: usize,
    reason: &str,
) {
    if let Some(ctx) = artifacts {
        crate::agentos_artifacts::record_decision(
            ctx,
            "llm.retry.policy",
            "llm.retry.policy",
            json!({ "attempt": attempt + 1, "reason": reason }),
            None,
            None,
        );
    }
    if let Some(cb) = on_progress {
        cb(0, 0, &crate::llm_backend::retry_label(reason));
    }
}

/// Server-requested wait before retrying a throttled request:
/// `retry-after-ms` (OpenAI, milliseconds) first, else `Retry-After` in
/// seconds (possibly fractional). An HTTP-date form is not used by these
/// routes and yields `None` (local backoff applies).
pub(crate) fn parse_retry_after(retry_after_ms: Option<&str>, retry_after: Option<&str>) -> Option<Duration> {
    let positive = |v: f64| v.is_finite() && v >= 0.0;
    if let Some(ms) = retry_after_ms.and_then(|v| v.trim().parse::<f64>().ok()).filter(|v| positive(*v)) {
        return Some(Duration::from_secs_f64(ms / 1000.0));
    }
    retry_after
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| positive(*v))
        .map(Duration::from_secs_f64)
}

/// Wait before retry number `attempt` (>= 1): the server's hint capped at
/// `MAX_RETRY_AFTER`, else exponential backoff from `RETRY_BASE_MS`.
pub(crate) fn retry_delay(attempt: usize, server_wait: Option<Duration>) -> Duration {
    match server_wait {
        Some(wait) => wait.min(MAX_RETRY_AFTER),
        None => Duration::from_millis(RETRY_BASE_MS * (1u64 << attempt.min(4))),
    }
}

/// POST `{base}/responses` with SSE streaming; retries transient failures and,
/// under the ChatGPT plan, refreshes the token once after a 401. With an
/// `interrupt` token (analysis calls), an interrupt ends the call at once:
/// no further attempt, the retry wait is cut short, and the response stream
/// stops at its next chunk (the HTTP connection is dropped with the reader).
fn call_responses_streamed(
    base: &str,
    auth: &dyn BearerSource,
    body: &Value,
    on_progress: &Option<ProgressFn>,
    deadline: Instant,
    artifacts: Option<&crate::agentos_artifacts::ArtifactContext>,
    interrupt: Option<InterruptToken>,
) -> std::result::Result<StreamedResponse, RoundError> {
    let interrupted = || interrupt.map_or(Ok(()), InterruptToken::check).map_err(RoundError::Failed);
    let url = format!("{base}/responses");
    let body_str = serde_json::to_string(body).map_err(|e| RoundError::Failed(e.into()))?;
    let kind = auth.kind();
    let mut bearer = auth.bearer().map_err(RoundError::Failed)?;
    let mut refreshed = false;

    let mut last_err = None;
    // Wait requested by the server for the next attempt (`Retry-After`).
    let mut retry_after: Option<Duration> = None;
    for attempt in 0..MAX_RETRIES {
        interrupted()?;
        if Instant::now() > deadline {
            break;
        }
        if attempt > 0 {
            let delay = retry_delay(attempt, retry_after.take());
            if Instant::now() + delay >= deadline {
                crate::debug_log(&format!(
                    "openai_client: retry {attempt}/{MAX_RETRIES} would wait {}ms past the call deadline — giving up",
                    delay.as_millis()
                ));
                break;
            }
            match interrupt {
                Some(token) => crate::llm_backend::sleep_unless_interrupted(delay, token).map_err(RoundError::Failed)?,
                None => std::thread::sleep(delay),
            }
            crate::debug_log(&format!("openai_client: retry {attempt}/{MAX_RETRIES} after {}ms", delay.as_millis()));
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        let agent = crate::net::agent_builder()
            .timeout(remaining.min(Duration::from_secs(300)))
            .build();

        let resp = match agent
            .post(&url)
            .set("Authorization", &format!("Bearer {bearer}"))
            .set("Content-Type", "application/json")
            .send_string(&body_str)
        {
            Ok(r) => r,
            Err(ureq::Error::Status(status, resp)) => {
                let server_wait = parse_retry_after(resp.header("retry-after-ms"), resp.header("retry-after"));
                let limit_headers: Vec<(&str, String)> = crate::llm_usage::LIMIT_HEADERS
                    .iter()
                    .filter_map(|name| resp.header(name).map(|v| (*name, v.to_string())))
                    .collect();
                let err_body = resp.into_string().unwrap_or_default();
                let action = classify_responses_error(kind, status, &err_body);
                if let HttpErrorAction::Fail(msg) = &action {
                    note_usage_limit(msg, &limit_headers, &err_body);
                }
                match action {
                    HttpErrorAction::Retry(msg) => {
                        record_retry(artifacts, on_progress, attempt, &format!("status_{status}"));
                        retry_after = server_wait;
                        last_err = Some(anyhow!(msg));
                        continue;
                    }
                    HttpErrorAction::Unauthorized(msg) if !refreshed => {
                        crate::debug_log(&format!("openai_client: 401 under ChatGPT plan ({msg}), refreshing token"));
                        bearer = auth.after_unauthorized(&bearer).map_err(RoundError::Failed)?;
                        refreshed = true;
                        last_err = Some(anyhow!("chatgpt_reauth_required:{msg}"));
                        continue;
                    }
                    HttpErrorAction::Unauthorized(msg) => {
                        return Err(RoundError::Failed(anyhow!("chatgpt_reauth_required:{msg}")))
                    }
                    HttpErrorAction::WebSearchRejected(msg) => return Err(RoundError::WebSearchRejected(msg)),
                    HttpErrorAction::Fail(msg) => return Err(RoundError::Failed(anyhow!(msg))),
                }
            }
            Err(e) => {
                record_retry(artifacts, on_progress, attempt, "transport");
                last_err = Some(anyhow!("openai_api_request_failed:{e}"));
                continue;
            }
        };

        let parsed = match interrupt {
            Some(token) => parse_response_stream(
                BufReader::new(InterruptibleRead::new(resp.into_reader(), token)),
                kind,
                on_progress,
            ),
            None => parse_response_stream(BufReader::new(resp.into_reader()), kind, on_progress),
        };
        // An interrupt surfaces as a read error: report it as such, not as a
        // retryable stream failure.
        if parsed.is_err() {
            interrupted()?;
        }
        match parsed {
            Ok(streamed) => {
                if kind == AuthKind::ChatGpt {
                    crate::llm_usage::record_usage_available();
                }
                return Ok(streamed);
            }
            Err(StreamFailure::Retryable(msg)) => {
                record_retry(artifacts, on_progress, attempt, "stream");
                last_err = Some(anyhow!(msg));
            }
            Err(StreamFailure::Fatal(msg)) => {
                note_usage_limit(&msg, &[], "");
                return Err(RoundError::Failed(anyhow!(msg)));
            }
        }
    }

    Err(RoundError::Failed(last_err.unwrap_or_else(|| anyhow!("openai_api_retries_exhausted"))))
}

/// Record a ChatGPT plan usage-limit refusal (`chatgpt_usage_limit:` failure)
/// so the UI shows « Limite d'usage atteinte » with the reset time the
/// response carried (`llm_usage::reset_from_limit_response`).
fn note_usage_limit(failure: &str, headers: &[(&str, String)], body: &str) {
    if !failure.starts_with("chatgpt_usage_limit:") {
        return;
    }
    let header = |name: &str| headers.iter().find(|(k, _)| *k == name).map(|(_, v)| v.clone());
    let resets_at_ms = crate::llm_usage::reset_from_limit_response(&header, body, crate::helpers::now_epoch_ms());
    crate::llm_usage::record_limit_reached(resets_at_ms);
}

/// A `response.failed` / `error` stream event → failure (SIWC usage limits
/// can arrive this way after the stream opened).
fn stream_error_failure(kind: AuthKind, code: &str, message: &str) -> StreamFailure {
    match code {
        "subscription_sharing_usage_limit_exceeded" => StreamFailure::Fatal(format!("chatgpt_usage_limit:{message}")),
        "subscription_sharing_usage_unavailable" | "subscription_sharing_user_unavailable" => {
            StreamFailure::Retryable(format!("chatgpt_unavailable:{code}:{message}"))
        }
        "server_error" | "rate_limit_exceeded" => StreamFailure::Retryable(format!("openai_response_failed:{code}:{message}")),
        _ if kind == AuthKind::ChatGpt && code.starts_with("subscription_sharing_") => {
            StreamFailure::Fatal(format!("chatgpt_access_denied:{code}:{message}"))
        }
        _ => StreamFailure::Fatal(format!("openai_response_failed:{code}:{message}")),
    }
}

/// Parse the Responses SSE stream. Under the ChatGPT plan a response only
/// counts once `response.completed` arrived (docs: "Treat inference as
/// successful only after receiving response.completed").
pub(crate) fn parse_response_stream(
    reader: impl BufRead,
    kind: AuthKind,
    on_progress: &Option<ProgressFn>,
) -> std::result::Result<StreamedResponse, StreamFailure> {
    let mut out = StreamedResponse { usage: Value::Null, ..Default::default() };
    let mut completed = false;

    // Accumulate streamed text deltas per output item index
    let mut text_bufs: std::collections::HashMap<u64, String> = std::collections::HashMap::new();
    let mut reasoning_buf = String::new();
    // Accumulate function_call argument deltas per output item index
    let mut fn_arg_bufs: std::collections::HashMap<u64, (String, String, String)> =
        std::collections::HashMap::new(); // index → (call_id, name, args_buf)
    let index_of = |event: &Value| event.get("output_index").and_then(|v| v.as_u64()).unwrap_or(0);
    let str_at = |v: &Value, path: &str| v.pointer(path).and_then(|x| x.as_str()).unwrap_or_default().to_string();

    for line in reader.lines() {
        let line = line.map_err(|e| StreamFailure::Retryable(format!("openai_sse_read_error:{e}")))?;

        let Some(data) = line.strip_prefix("data: ") else {
            continue;
        };
        if data == "[DONE]" {
            break;
        }

        let event: Value = match serde_json::from_str(data) {
            Ok(v) => v,
            Err(_) => continue,
        };

        let event_type = event.get("type").and_then(|v| v.as_str()).unwrap_or_default();

        match event_type {
            // Response created — capture ID
            "response.created" | "response.completed" => {
                if let Some(resp_obj) = event.get("response") {
                    if let Some(id) = resp_obj.get("id").and_then(|v| v.as_str()) {
                        out.response_id = id.to_string();
                    }
                    if event_type == "response.completed" {
                        completed = true;
                        if let Some(output) = resp_obj.get("output").and_then(|v| v.as_array()) {
                            out.output_items = output.clone();
                        }
                        // Extract token usage and emit via progress callback
                        if let Some(usage) = resp_obj.get("usage") {
                            let field = |k: &str| usage.get(k).and_then(|v| v.as_u64()).unwrap_or(0);
                            let (total, input, output_t) = (field("total_tokens"), field("input_tokens"), field("output_tokens"));
                            if total > 0 {
                                if let Some(ref cb) = on_progress {
                                    // One call = one response: its `last_*` are its own counts.
                                    let telemetry = crate::llm_backend::TokenTelemetry {
                                        total,
                                        input,
                                        output: output_t,
                                        cached_input: usage
                                            .pointer("/input_tokens_details/cached_tokens")
                                            .and_then(|v| v.as_u64())
                                            .unwrap_or(0),
                                        last_input: input,
                                        last_output: output_t,
                                        stream: String::new(),
                                        auth_kind: kind.telemetry_kind().to_string(),
                                        model: str_at(resp_obj, "/model"),
                                    };
                                    cb(0, 0, &telemetry.label());
                                }
                                out.usage = json!({
                                    "total_tokens": total,
                                    "input_tokens": input,
                                    "output_tokens": output_t,
                                });
                            }
                        }
                    }
                }
            }

            "response.failed" => {
                return Err(stream_error_failure(
                    kind,
                    &str_at(&event, "/response/error/code"),
                    &str_at(&event, "/response/error/message"),
                ));
            }
            "error" => {
                let code = [str_at(&event, "/code"), str_at(&event, "/error/code")].into_iter().find(|c| !c.is_empty()).unwrap_or_default();
                let message = [str_at(&event, "/message"), str_at(&event, "/error/message")].into_iter().find(|m| !m.is_empty()).unwrap_or_default();
                return Err(stream_error_failure(kind, &code, &message));
            }
            "response.incomplete" => {
                return Err(StreamFailure::Fatal(format!(
                    "openai_response_incomplete:{}",
                    str_at(&event, "/response/incomplete_details/reason")
                )));
            }

            // Output item completed — add to our list
            "response.output_item.done" => {
                if let Some(item) = event.get("item") {
                    // For function_call items, merge accumulated arguments
                    let mut item = item.clone();
                    if let Some((call_id, name, args)) = fn_arg_bufs.remove(&index_of(&event)) {
                        for (key, value) in [("call_id", call_id), ("name", name), ("arguments", args)] {
                            if item.get(key).and_then(|v| v.as_str()).unwrap_or_default().is_empty() {
                                item[key] = json!(value);
                            }
                        }
                    }
                    out.output_items.push(item);
                }
            }

            // Text deltas — accumulate silently (final JSON output, not useful for progress)
            "response.output_text.delta" => {
                if let Some(delta) = event.get("delta").and_then(|v| v.as_str()) {
                    let buf = text_bufs.entry(index_of(&event)).or_default();
                    buf.push_str(delta);
                    // Show a periodic "writing..." indicator (every ~500 chars)
                    if buf.len() % 500 < delta.len() {
                        if let Some(ref cb) = on_progress {
                            cb(0, 0, &format!("writing ({:.1}kB)\u{2026}", buf.len() as f64 / 1024.0));
                        }
                    }
                }
            }

            // Reasoning tokens (o-series models) — periodic summary, not every token
            "response.reasoning.delta" => {
                if let Some(delta) = event.get("delta").and_then(|v| v.as_str()) {
                    reasoning_buf.push_str(delta);
                    // Show thinking indicator every ~200 chars
                    if reasoning_buf.len() % 200 < delta.len() {
                        if let Some(ref cb) = on_progress {
                            // Show last ~60 chars of reasoning as preview
                            let preview: String = reasoning_buf
                                .chars()
                                .rev()
                                .take(60)
                                .collect::<String>()
                                .chars()
                                .rev()
                                .collect();
                            cb(0, 0, &format!("thinking: {preview}\u{2026}"));
                        }
                    }
                }
            }

            // Function call argument deltas
            "response.function_call_arguments.delta" => {
                if let Some(delta) = event.get("delta").and_then(|v| v.as_str()) {
                    fn_arg_bufs.entry(index_of(&event)).or_default().2.push_str(delta);
                }
            }
            "response.function_call_arguments.done" => {
                // call_id and name come from output_item.added
                if let Some(args) = event.get("arguments").and_then(|v| v.as_str()) {
                    fn_arg_bufs.entry(index_of(&event)).or_default().2 = args.to_string(); // replace with final complete args
                }
            }

            // Output item added — capture call_id and name for function calls
            "response.output_item.added" => {
                if let Some(item) = event.get("item") {
                    if item.get("type").and_then(|v| v.as_str()) == Some("function_call") {
                        fn_arg_bufs
                            .entry(index_of(&event))
                            .or_insert_with(|| (str_at(item, "/call_id"), str_at(item, "/name"), String::new()));
                    }
                }
            }

            // Web search status
            "response.web_search_call.in_progress" | "response.web_search_call.searching" => {
                if let Some(ref cb) = on_progress {
                    cb(0, 0, "searching the web\u{2026}");
                }
            }

            _ => {} // Ignore other event types
        }
    }

    if kind == AuthKind::ChatGpt && !completed {
        return Err(StreamFailure::Retryable(
            "openai_stream_incomplete:the stream ended before response.completed".to_string(),
        ));
    }
    Ok(out)
}

// ── JSON extraction ───────────────────────────────────────────────

/// Extract JSON from the model's final text output.
fn extract_json_result(text: &str) -> Result<Value> {
    if let Ok(v) = serde_json::from_str::<Value>(text) {
        return Ok(v);
    }
    if let Some(start) = text.find("```json") {
        let after = &text[start + 7..];
        if let Some(end) = after.find("```") {
            if let Ok(v) = serde_json::from_str::<Value>(after[..end].trim()) {
                return Ok(v);
            }
        }
    }
    if let Some(start) = text.find("```") {
        let after = &text[start + 3..];
        if let Some(end) = after.find("```") {
            if let Ok(v) = serde_json::from_str::<Value>(after[..end].trim()) {
                return Ok(v);
            }
        }
    }
    if let Some(v) = crate::llm_parsing::extract_json_object(text) {
        return Ok(v);
    }
    Err(anyhow!("openai_client:no_json_in_response"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_http::{MockResponse, MockServer};
    use std::sync::atomic::AtomicUsize;

    /// Every field the SIWC "Preview limitations" lists as unsupported, plus
    /// the conversation-state field the HTTP route rejects.
    const SIWC_FORBIDDEN_FIELDS: &[&str] = &[
        "background", "conversation", "max_output_tokens", "max_tool_calls", "metadata",
        "moderation", "multi_agent", "prompt", "prompt_cache_retention", "safety_identifier",
        "temperature", "top_logprobs", "top_p", "truncation", "user", "previous_response_id",
    ];

    fn assert_siwc_compliant(body: &Value) {
        assert_eq!(body["store"], json!(false), "store must be false: {body}");
        assert_eq!(body["stream"], json!(true), "stream must be true: {body}");
        for field in SIWC_FORBIDDEN_FIELDS {
            assert!(body.get(field).is_none(), "forbidden field `{field}` sent: {body}");
        }
        for item in body["input"].as_array().unwrap() {
            assert_ne!(item.get("role").and_then(|r| r.as_str()), Some("system"), "system items are rejected");
        }
        let tool_types: Vec<&str> = body["tools"].as_array().unwrap().iter().filter_map(|t| t["type"].as_str()).collect();
        for t in tool_types {
            assert!(["function", "web_search_preview"].contains(&t), "unsupported tool type {t}");
        }
    }

    fn tools() -> Vec<Value> {
        vec![json!({"type": "function", "name": "get_line_data", "parameters": {"type": "object"}}), json!({"type": "web_search_preview"})]
    }

    #[test]
    fn narration_body_is_siwc_compliant_without_tools_and_low_effort() {
        let body = build_narration_body(AuthKind::ChatGpt, "gpt-6-luna", "Résume la progression.");
        assert_siwc_compliant(&body);
        assert_eq!(body["model"], json!("gpt-6-luna"));
        assert_eq!(body["tools"], json!([]), "narration never offers a tool");
        assert_eq!(body["reasoning"], json!({ "effort": "low" }));
        assert!(body.get("include").is_none());
        assert!(body.get("instructions").is_none());
        assert_eq!(body["input"], json!([{ "role": "user", "content": "Résume la progression." }]));
        // A non-reasoning model gets no reasoning field.
        assert!(build_narration_body(AuthKind::ChatGpt, "gpt-4.1", "x").get("reasoning").is_none());
        // API-key narration: same tool-less body.
        assert_eq!(build_narration_body(AuthKind::ApiKey, "gpt-6-luna", "x")["tools"], json!([]));
    }

    #[test]
    fn chatgpt_body_is_store_false_stream_true_without_rejected_fields() {
        for model in ["gpt-6.2-sol", "gpt-4.1", "o4-mini", "gpt-5"] {
            let input = vec![json!({"role": "user", "content": "hi"})];
            let body = build_request_body(AuthKind::ChatGpt, model, &input, &tools(), Some("resp_ignored"));
            assert_siwc_compliant(&body);
        }
        let body = build_request_body(AuthKind::ChatGpt, "gpt-6.2-sol", &[], &tools(), None);
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
        let body = build_request_body(AuthKind::ChatGpt, "gpt-4.1", &[], &tools(), None);
        assert!(body.get("include").is_none(), "non-reasoning models emit no reasoning items");
    }

    #[test]
    fn api_key_body_is_unchanged() {
        let input = vec![json!({"role": "user", "content": "hi"})];
        let body = build_request_body(AuthKind::ApiKey, "gpt-4.1", &input, &tools(), Some("resp_1"));
        assert_eq!(
            body,
            json!({
                "model": "gpt-4.1", "input": input, "tools": tools(), "stream": true,
                "temperature": 0.3, "previous_response_id": "resp_1",
            })
        );
        let body = build_request_body(AuthKind::ApiKey, "o3-mini", &input, &tools(), None);
        assert_eq!(body["reasoning"], json!({"effort": "medium"}));
        assert!(body.get("temperature").is_none());
        assert!(body.get("store").is_none());
    }

    fn round_one_output() -> Vec<Value> {
        vec![
            json!({"type": "reasoning", "id": "rs_1", "summary": [], "encrypted_content": "ENC"}),
            json!({"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "get_line_data", "arguments": "{\"line\":\"A\"}"}),
        ]
    }

    fn tool_output() -> Vec<Value> {
        vec![json!({"type": "function_call_output", "call_id": "call_1", "output": "{\"ok\":true}"})]
    }

    #[test]
    fn chatgpt_tool_loop_resends_accumulated_input_without_previous_response_id() {
        let mut conv = Conversation::new(AuthKind::ChatGpt, "analyse A");
        conv.record_round("resp_1".into(), &round_one_output(), tool_output());
        assert_eq!(conv.previous_response_id(), None);
        assert_eq!(
            conv.input(),
            &[
                json!({"role": "user", "content": "analyse A"}),
                json!({"type": "reasoning", "summary": [], "encrypted_content": "ENC"}),
                json!({"type": "function_call", "call_id": "call_1", "name": "get_line_data", "arguments": "{\"line\":\"A\"}"}),
                json!({"type": "function_call_output", "call_id": "call_1", "output": "{\"ok\":true}"}),
            ]
        );
        let body = build_request_body(AuthKind::ChatGpt, "gpt-6.2-sol", conv.input(), &tools(), conv.previous_response_id());
        assert_siwc_compliant(&body);
        // A second round keeps growing the history.
        conv.record_round("resp_2".into(), &[json!({"type": "function_call", "id": "fc_2", "call_id": "call_2", "name": "x", "arguments": "{}"})], vec![json!({"type": "function_call_output", "call_id": "call_2", "output": "{}"})]);
        assert_eq!(conv.input().len(), 6);
        assert_eq!(conv.input()[0]["content"], "analyse A", "the prompt is resent every round");
    }

    #[test]
    fn api_key_tool_loop_still_chains_previous_response_id() {
        let mut conv = Conversation::new(AuthKind::ApiKey, "analyse A");
        conv.record_round("resp_1".into(), &round_one_output(), tool_output());
        assert_eq!(conv.previous_response_id(), Some("resp_1"));
        assert_eq!(conv.input(), tool_output().as_slice());
    }

    #[test]
    fn chatgpt_errors_map_to_the_documented_recovery() {
        use HttpErrorAction::*;
        let c = |status, body: &str| classify_responses_error(AuthKind::ChatGpt, status, body);
        let err = |code: &str, param: &str| json!({"error": {"code": code, "param": param, "message": "m"}}).to_string();

        assert!(matches!(c(401, r#"{"detail":"missing permission"}"#), Unauthorized(_)));
        assert!(matches!(c(401, &err("subscription_sharing_invalid_user", "")), Unauthorized(_)));
        assert_eq!(c(403, &err("subscription_sharing_user_not_eligible", "")), Fail("chatgpt_access_denied:not_eligible:m".into()));
        assert_eq!(c(403, &err("subscription_sharing_route_not_supported", "")), Fail("chatgpt_access_denied:route_not_supported:m".into()));
        assert_eq!(c(403, &err("chatpass_v2_scope_not_authorized", "")), Fail("chatgpt_access_denied:chatpass_v2_scope_not_authorized:m".into()));
        assert_eq!(c(403, r#"{"detail":"region not supported"}"#), Fail("chatgpt_access_denied:policy:region not supported".into()));
        assert_eq!(c(429, &err("subscription_sharing_usage_limit_exceeded", "")), Fail("chatgpt_usage_limit:m".into()));
        assert!(matches!(c(429, &err("rate_limit_exceeded", "")), Retry(_)));
        assert!(matches!(c(503, &err("subscription_sharing_usage_unavailable", "")), Retry(_)));
        assert!(matches!(c(503, r#"{"detail":"direct routing unavailable"}"#), Retry(_)));
        assert!(matches!(c(400, &err("subscription_sharing_unsupported_capability", "tools[3].type")), Fail(m) if m.starts_with("chatgpt_unsupported_capability:tools[3].type")));
        assert!(matches!(c(400, &err("subscription_sharing_unsupported_capability", "tools[12]")), Fail(_)));
        assert!(matches!(c(400, &json!({"error": {"code": "subscription_sharing_unsupported_capability", "param": "tools", "message": "web_search_preview is not available"}}).to_string()), WebSearchRejected(_)));
        let model = c(400, &err("subscription_sharing_unsupported_capability", "model"));
        assert!(matches!(&model, Fail(m) if crate::llm_models::is_model_unavailable_error(m)), "{model:?}");
    }

    #[test]
    fn chatgpt_error_codes_classify_for_retry_loops() {
        use crate::llm_models::{classify_llm_error, LlmErrorClass};
        for msg in [
            "chatgpt_reauth_required:x",
            "chatgpt_not_signed_in:x",
            "chatgpt_plan_usage_disabled:x",
            "chatgpt_access_denied:not_eligible:x",
            "chatgpt_usage_limit:x",
        ] {
            assert_eq!(classify_llm_error(msg), LlmErrorClass::RunFatal, "{msg}");
        }
        assert_eq!(classify_llm_error("chatgpt_unsupported_capability:tools:x"), LlmErrorClass::RequestFatal);
        assert_eq!(classify_llm_error("chatgpt_refresh_unavailable:x"), LlmErrorClass::Transient);
        assert_eq!(classify_llm_error("openai_stream_incomplete:x"), LlmErrorClass::Transient);
    }

    #[test]
    fn api_key_errors_keep_historical_mapping() {
        let c = |status, body: &str| classify_responses_error(AuthKind::ApiKey, status, body);
        assert!(matches!(c(429, "{}"), HttpErrorAction::Retry(m) if m.starts_with("openai_api_error:429:")));
        assert!(matches!(c(500, "{}"), HttpErrorAction::Retry(_)));
        assert!(matches!(c(401, "{}"), HttpErrorAction::Fail(m) if m.starts_with("openai_api_error:401:")));
        assert!(matches!(c(400, "web_search bad"), HttpErrorAction::Fail(_)), "no web-search degradation on the API key path");
    }

    fn sse(events: &[Value]) -> String {
        events.iter().map(|e| format!("event: x\ndata: {e}\n\n")).collect()
    }

    fn completed(output: Value) -> Value {
        json!({"type": "response.completed", "response": {"id": "resp_9", "output": output, "usage": {"total_tokens": 10, "input_tokens": 7, "output_tokens": 3}}})
    }

    #[test]
    fn stream_parser_requires_completion_under_chatgpt_only() {
        let partial = sse(&[json!({"type": "response.created", "response": {"id": "resp_9"}})]);
        assert!(matches!(
            parse_response_stream(partial.as_bytes(), AuthKind::ChatGpt, &None),
            Err(StreamFailure::Retryable(m)) if m.starts_with("openai_stream_incomplete:")
        ));
        assert!(parse_response_stream(partial.as_bytes(), AuthKind::ApiKey, &None).is_ok());
        let done = sse(&[completed(json!([{"type": "message", "content": [{"type": "output_text", "text": "{}"}]}]))]);
        let parsed = parse_response_stream(done.as_bytes(), AuthKind::ChatGpt, &None).unwrap();
        assert_eq!(parsed.response_id, "resp_9");
        assert_eq!(parsed.output_items.len(), 1);
        assert_eq!(parsed.usage["total_tokens"], 10);
    }

    #[test]
    fn stream_failures_surface_instead_of_empty_success() {
        let failed = |code: &str| sse(&[json!({"type": "response.failed", "response": {"error": {"code": code, "message": "m"}}})]);
        assert_eq!(
            parse_response_stream(failed("subscription_sharing_usage_limit_exceeded").as_bytes(), AuthKind::ChatGpt, &None).unwrap_err(),
            StreamFailure::Fatal("chatgpt_usage_limit:m".into())
        );
        assert!(matches!(
            parse_response_stream(failed("subscription_sharing_usage_unavailable").as_bytes(), AuthKind::ChatGpt, &None),
            Err(StreamFailure::Retryable(_))
        ));
        assert!(matches!(
            parse_response_stream(failed("invalid_prompt").as_bytes(), AuthKind::ApiKey, &None),
            Err(StreamFailure::Fatal(m)) if m == "openai_response_failed:invalid_prompt:m"
        ));
        let incomplete = sse(&[json!({"type": "response.incomplete", "response": {"incomplete_details": {"reason": "max_output_tokens"}}})]);
        assert!(matches!(
            parse_response_stream(incomplete.as_bytes(), AuthKind::ChatGpt, &None),
            Err(StreamFailure::Fatal(m)) if m == "openai_response_incomplete:max_output_tokens"
        ));
    }

    #[test]
    fn stream_parser_merges_function_call_argument_deltas() {
        let stream = sse(&[
            json!({"type": "response.output_item.added", "output_index": 0, "item": {"type": "function_call", "call_id": "call_1", "name": "get_line_data", "arguments": ""}}),
            json!({"type": "response.function_call_arguments.delta", "output_index": 0, "delta": "{\"line\":"}),
            json!({"type": "response.function_call_arguments.delta", "output_index": 0, "delta": "\"A\"}"}),
            json!({"type": "response.output_item.done", "output_index": 0, "item": {"type": "function_call", "id": "fc_1", "call_id": "", "name": "", "arguments": ""}}),
            json!({"type": "response.completed", "response": {"id": "resp_1"}}),
        ]);
        let parsed = parse_response_stream(stream.as_bytes(), AuthKind::ChatGpt, &None).unwrap();
        assert_eq!(parsed.output_items[0]["call_id"], "call_1");
        assert_eq!(parsed.output_items[0]["name"], "get_line_data");
        assert_eq!(parsed.output_items[0]["arguments"], "{\"line\":\"A\"}");
    }

    /// Bearer source driven by the test (no siwc globals).
    struct ScriptedAuth {
        current: Mutex<String>,
        refreshes: AtomicUsize,
    }

    impl BearerSource for ScriptedAuth {
        fn kind(&self) -> AuthKind {
            AuthKind::ChatGpt
        }
        fn bearer(&self) -> Result<String> {
            Ok(self.current.lock().unwrap().clone())
        }
        fn after_unauthorized(&self, stale: &str) -> Result<String> {
            assert_eq!(stale, "AT-old");
            self.refreshes.fetch_add(1, Ordering::SeqCst);
            *self.current.lock().unwrap() = "AT-new".into();
            Ok("AT-new".into())
        }
    }

    fn scripted() -> ScriptedAuth {
        ScriptedAuth { current: Mutex::new("AT-old".into()), refreshes: AtomicUsize::new(0) }
    }

    fn far_deadline() -> Instant {
        Instant::now() + Duration::from_secs(30)
    }

    #[test]
    fn unauthorized_refreshes_the_token_once_and_retries() {
        let server = MockServer::start(|req| {
            if req.header("Authorization") == Some("Bearer AT-old") {
                return MockResponse::json(401, json!({"detail": "token expired"}));
            }
            MockResponse::sse(&[completed(json!([]))])
        });
        let auth = scripted();
        let body = build_request_body(AuthKind::ChatGpt, "gpt-6.2-sol", &[json!({"role": "user", "content": "x"})], &[], None);
        let result = call_responses_streamed(&server.base, &auth, &body, &None, far_deadline(), None, None);
        assert!(result.is_ok());
        assert_eq!(auth.refreshes.load(Ordering::SeqCst), 1);
        let reqs = server.requests();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[1].path(), "/responses");
        assert_siwc_compliant(&reqs[1].json());
    }

    #[test]
    fn repeated_unauthorized_requires_reauth() {
        let server = MockServer::start(|_| MockResponse::json(401, json!({"detail": "no"})));
        let auth = scripted();
        let body = build_request_body(AuthKind::ChatGpt, "gpt-6.2-sol", &[], &[], None);
        match call_responses_streamed(&server.base, &auth, &body, &None, far_deadline(), None, None) {
            Err(RoundError::Failed(e)) => assert!(e.to_string().starts_with("chatgpt_reauth_required:"), "{e}"),
            _ => panic!("expected reauth error"),
        }
        assert_eq!(server.requests().len(), 2, "one refresh, one retry, then stop");
    }

    #[test]
    fn usage_limit_is_not_retried() {
        let server = MockServer::start(|_| {
            MockResponse::json(429, json!({"error": {"code": "subscription_sharing_usage_limit_exceeded", "message": "limit"}}))
        });
        let auth = scripted();
        let body = build_request_body(AuthKind::ChatGpt, "gpt-6.2-sol", &[], &[], None);
        match call_responses_streamed(&server.base, &auth, &body, &None, far_deadline(), None, None) {
            Err(RoundError::Failed(e)) => assert_eq!(e.to_string(), "chatgpt_usage_limit:limit"),
            _ => panic!("expected usage limit error"),
        }
        assert_eq!(server.requests().len(), 1, "usage limit pauses: no retry");
    }

    #[test]
    fn web_search_rejection_is_reported_for_degradation() {
        let server = MockServer::start(|_| {
            MockResponse::json(400, json!({"error": {"code": "subscription_sharing_unsupported_capability", "param": "tools[5]", "message": "web_search_preview is not supported"}}))
        });
        let auth = scripted();
        let body = build_request_body(AuthKind::ChatGpt, "gpt-6.2-sol", &[], &tools(), None);
        assert!(matches!(
            call_responses_streamed(&server.base, &auth, &body, &None, far_deadline(), None, None),
            Err(RoundError::WebSearchRejected(_))
        ));
        assert_eq!(build_tools(ToolScope::McpTools, false).iter().filter(|t| t["type"] == "web_search_preview").count(), 0);
    }

    #[test]
    fn chatgpt_models_listing_keeps_only_listed_visibility() {
        let body = json!({"models": [
            {"slug": "gpt-6.2-sol", "display_name": "GPT-6.2", "visibility": "list"},
            {"slug": "gpt-6.2-internal", "display_name": "x", "visibility": "hide"},
            {"slug": "gpt-6.1-sol", "display_name": "GPT-6.1", "visibility": "list"},
        ]});
        let entries = catalog_from_models_body(&body);
        let visible: Vec<&str> = entries.iter().filter(|e| !e.hidden).map(|e| e.id.as_str()).collect();
        assert_eq!(visible, vec!["gpt-6.2-sol", "gpt-6.1-sol"]);
        let ordered = crate::llm_models::order_candidates(&Default::default(), &entries);
        assert_eq!(ordered, vec!["gpt-6.2-sol", "gpt-6.1-sol"]);
        // API-key shape still parses.
        let api = catalog_from_models_body(&json!({"data": [{"id": "gpt-4.1"}, {"id": "gpt-5"}]}));
        assert_eq!(api.iter().filter(|e| !e.hidden).count(), 2);
    }

    #[test]
    fn chatgpt_models_listing_refreshes_once_on_401() {
        let server = MockServer::start(|req| {
            if req.header("Authorization") == Some("Bearer AT-old") {
                return MockResponse::json(401, json!({"detail": "expired"}));
            }
            MockResponse::json(200, json!({"models": [{"slug": "gpt-6.2-sol", "display_name": "GPT-6.2", "visibility": "list"}]}))
        });
        let auth = NativeAuth { source: Box::new(scripted()), base: server.base.clone() };
        let entries = list_catalog(&auth).unwrap();
        assert_eq!(entries[0].id, "gpt-6.2-sol");
        assert!(server.requests().iter().all(|r| r.method == "GET" && r.path() == "/models"), "listing is never a model call");
    }

    // ── Line-call tool scope, Retry-After, retry telemetry ──────────────

    /// One call with an explicit model, as `run_prompt` returns it.
    #[allow(clippy::too_many_arguments)]
    fn run_prompt_with_model(
        prompt: &str,
        timeout_ms: u64,
        on_progress: &Option<ProgressFn>,
        artifacts: Option<&crate::agentos_artifacts::ArtifactContext>,
        model: &str,
        auth: &NativeAuth,
        scope: ToolScope,
        interrupt: InterruptToken,
    ) -> Result<Value> {
        run_messages_with_model(prompt, timeout_ms, on_progress, artifacts, model, auth, scope, interrupt)
            .map(|messages| final_value(&messages, artifacts))
    }

    /// Collects the labels a call reports through its progress callback.
    fn label_sink() -> (Option<ProgressFn>, std::sync::Arc<Mutex<Vec<String>>>) {
        let labels = std::sync::Arc::new(Mutex::new(Vec::new()));
        let sink = labels.clone();
        let cb: ProgressFn = Box::new(move |_, _, label| sink.lock().unwrap().push(label.to_string()));
        (Some(cb), labels)
    }

    #[test]
    fn line_calls_offer_only_the_web_search_tool() {
        assert_eq!(build_tools(ToolScope::WebSearchOnly, true), vec![json!({"type": "web_search_preview"})]);
        assert!(build_tools(ToolScope::WebSearchOnly, false).is_empty());
        let mcp = build_tools(ToolScope::McpTools, true);
        assert!(mcp.iter().filter(|t| t["type"] == "function").count() > 5, "MCP scope keeps the function tools");
        assert_eq!(ToolScope::WebSearchOnly.max_rounds(), 1);
    }

    #[test]
    fn a_chat_offers_and_runs_only_the_read_only_dossier() {
        let names = |scope| -> Vec<String> {
            build_tools(scope, true).iter().filter_map(|t| Some(t.get("name")?.as_str()?.to_string())).collect()
        };
        assert_eq!(names(ToolScope::Chat), vec![crate::chat_context::DOSSIER_TOOL]);
        assert!(!names(ToolScope::McpTools).contains(&crate::chat_context::DOSSIER_TOOL.to_string()));
        assert!(build_tools(ToolScope::NoTools, true).is_empty(), "no web search either");
        let calls = vec![("c1".to_string(), "finalize_report".to_string(), "{}".to_string())];
        let out = execute_tool_calls(ToolScope::Chat, &calls, 1, &None, None);
        assert!(out[0]["output"].as_str().unwrap().contains("tool_not_available:finalize_report"), "{out:?}");
    }

    #[test]
    fn a_text_answer_leaves_the_commentary_out() {
        let items = [("commentary", "Je verifie."), ("final_answer", "Tu as raison.")]
            .map(|(phase, text)| json!({ "type": "message", "phase": phase, "content": [{ "type": "output_text", "text": text }] }));
        assert_eq!(collect_output(&items, 1, &None).1.final_text(), "Tu as raison.");
    }

    fn scripted_native_auth(base: &str) -> NativeAuth {
        NativeAuth { source: Box::new(scripted()), base: base.to_string() }
    }

    #[test]
    fn web_search_only_call_is_one_request_with_no_function_tool() {
        // The call captures the process-wide interrupt epoch: a concurrent
        // test moving it (wait-budget abandon) would interrupt this call.
        let _epoch = crate::llm_backend::interrupt_test_lock();
        let message = json!([{"type": "message", "content": [{"type": "output_text", "text": "{\"line_id\": \"position:MC\"}"}]}]);
        let server = MockServer::start(move |_| MockResponse::sse(&[completed(message.clone())]));
        let auth = scripted_native_auth(&server.base);
        let out = run_prompt_with_model("analyse", 30_000, &None, None, "gpt-6.2-sol", &auth, ToolScope::WebSearchOnly, crate::llm_backend::InterruptToken::capture()).unwrap();
        assert_eq!(out["line_id"], json!("position:MC"));
        let reqs = server.requests();
        assert_eq!(reqs.len(), 1);
        let body = reqs[0].json();
        assert_siwc_compliant(&body);
        assert_eq!(body["tools"], json!([{"type": "web_search_preview"}]), "no MCP schema resent with the line prompt");
    }

    #[test]
    fn web_search_only_call_never_runs_a_second_round() {
        // The call captures the process-wide interrupt epoch: a concurrent
        // test moving it (wait-budget abandon) would interrupt this call.
        let _epoch = crate::llm_backend::interrupt_test_lock();
        let call = json!([{"type": "function_call", "call_id": "c1", "name": "get_run_context", "arguments": "{}"}]);
        let server = MockServer::start(move |_| MockResponse::sse(&[completed(call.clone())]));
        let auth = scripted_native_auth(&server.base);
        let err = run_prompt_with_model("analyse", 30_000, &None, None, "gpt-6.2-sol", &auth, ToolScope::WebSearchOnly, crate::llm_backend::InterruptToken::capture())
            .unwrap_err()
            .to_string();
        assert!(err.starts_with("openai_client:max_tool_rounds_exceeded:1:get_run_context"), "{err}");
        assert_eq!(server.requests().len(), 1, "no resend of the conversation");
    }

    #[test]
    fn throttled_request_waits_the_server_retry_after_and_is_counted() {
        let hits = std::sync::Arc::new(AtomicUsize::new(0));
        let h = hits.clone();
        let server = MockServer::start(move |_| {
            if h.fetch_add(1, Ordering::SeqCst) == 0 {
                MockResponse::json(429, json!({"error": {"code": "rate_limit_exceeded", "message": "slow down"}}))
                    .with_header("retry-after-ms", "40")
            } else {
                MockResponse::sse(&[completed(json!([]))])
            }
        });
        let auth = scripted();
        let body = build_request_body(AuthKind::ChatGpt, "gpt-6.2-sol", &[], &[], None);
        let (cb, labels) = label_sink();
        let started = Instant::now();
        assert!(call_responses_streamed(&server.base, &auth, &body, &cb, far_deadline(), None, None).is_ok());
        let waited = started.elapsed();
        assert!(waited >= Duration::from_millis(40), "honours retry-after-ms, waited {waited:?}");
        assert!(waited < Duration::from_millis(900), "server hint replaces the 1 s local backoff, waited {waited:?}");
        assert_eq!(server.requests().len(), 2);
        let retries: Vec<String> = labels.lock().unwrap().iter().filter(|l| l.starts_with("retry:")).cloned().collect();
        assert_eq!(retries, vec!["retry:status_429".to_string()]);
    }

    #[test]
    fn a_retry_after_beyond_the_deadline_gives_up_instead_of_sleeping() {
        let server = MockServer::start(|_| {
            MockResponse::json(429, json!({"error": {"code": "rate_limit_exceeded", "message": "later"}}))
                .with_header("retry-after", "20")
        });
        let auth = scripted();
        let body = build_request_body(AuthKind::ChatGpt, "gpt-6.2-sol", &[], &[], None);
        let started = Instant::now();
        let result = call_responses_streamed(&server.base, &auth, &body, &None, Instant::now() + Duration::from_secs(3), None, None);
        assert!(matches!(result, Err(RoundError::Failed(ref e)) if e.to_string().starts_with("openai_api_error:429")));
        assert!(started.elapsed() < Duration::from_secs(2), "did not sleep past the deadline");
        assert_eq!(server.requests().len(), 1);
    }

    #[test]
    fn throttle_retries_are_bounded() {
        let server = MockServer::start(|_| {
            MockResponse::json(429, json!({"error": {"code": "rate_limit_exceeded", "message": "busy"}}))
                .with_header("retry-after-ms", "5")
        });
        let auth = scripted();
        let body = build_request_body(AuthKind::ChatGpt, "gpt-6.2-sol", &[], &[], None);
        let (cb, labels) = label_sink();
        assert!(call_responses_streamed(&server.base, &auth, &body, &cb, far_deadline(), None, None).is_err());
        assert_eq!(server.requests().len(), MAX_RETRIES);
        assert_eq!(labels.lock().unwrap().len(), MAX_RETRIES, "every throttled attempt counted");
    }

    #[test]
    fn retry_after_parsing_and_cap() {
        assert_eq!(parse_retry_after(Some("250"), Some("9")), Some(Duration::from_millis(250)), "ms header wins");
        assert_eq!(parse_retry_after(None, Some("1.5")), Some(Duration::from_millis(1500)));
        assert_eq!(parse_retry_after(None, Some("Wed, 21 Oct 2026 07:28:00 GMT")), None);
        assert_eq!(parse_retry_after(Some("-3"), None), None);
        assert_eq!(retry_delay(1, Some(Duration::from_secs(600))), MAX_RETRY_AFTER);
        assert_eq!(retry_delay(1, None), Duration::from_millis(1000));
        assert_eq!(retry_delay(2, None), Duration::from_millis(2000));
    }

    #[test]
    fn api_key_insufficient_quota_is_final_and_run_fatal() {
        let body = json!({"error": {"code": "insufficient_quota", "message": "You exceeded your current quota"}}).to_string();
        match classify_responses_error(AuthKind::ApiKey, 429, &body) {
            HttpErrorAction::Fail(msg) => {
                assert_eq!(msg, "openai_insufficient_quota:You exceeded your current quota");
                assert_eq!(crate::llm_models::classify_llm_error(&msg), crate::llm_models::LlmErrorClass::RunFatal);
            }
            other => panic!("expected Fail, got {other:?}"),
        }
        let throttle = json!({"error": {"code": "rate_limit_exceeded", "message": "slow"}}).to_string();
        assert!(matches!(classify_responses_error(AuthKind::ApiKey, 429, &throttle), HttpErrorAction::Retry(_)));
    }

    // ── Stop interrupts in-flight native calls (2026-12) ─────────────

    /// Interrupt every in-flight call after `after`, from another thread.
    fn interrupt_after(after: Duration) {
        std::thread::spawn(move || {
            std::thread::sleep(after);
            crate::llm_backend::interrupt_in_flight();
        });
    }

    fn is_interrupted_failure(result: &std::result::Result<StreamedResponse, RoundError>) -> bool {
        matches!(result, Err(RoundError::Failed(e)) if e.to_string().starts_with(crate::llm_backend::LLM_INTERRUPTED))
    }

    #[test]
    fn stop_cuts_a_retry_wait_short_and_sends_no_further_request() {
        let _epoch = crate::llm_backend::interrupt_test_lock();
        let server = MockServer::start(|_| {
            MockResponse::json(429, json!({"error": {"code": "rate_limit_exceeded", "message": "busy"}}))
                .with_header("retry-after-ms", "5000")
        });
        let auth = scripted();
        let body = build_request_body(AuthKind::ChatGpt, "gpt-6.2-sol", &[], &[], None);
        let token = crate::llm_backend::InterruptToken::capture();
        interrupt_after(Duration::from_millis(150));
        let started = Instant::now();
        let result = call_responses_streamed(&server.base, &auth, &body, &None, far_deadline(), None, Some(token));
        assert!(is_interrupted_failure(&result), "interrupted, not a 429 failure");
        assert!(started.elapsed() < Duration::from_secs(2), "the 5 s retry wait was cut short");
        assert_eq!(server.requests().len(), 1, "no request after the interrupt");
    }

    #[test]
    fn an_interrupted_call_sends_no_request_at_all() {
        let _epoch = crate::llm_backend::interrupt_test_lock();
        let server = MockServer::start(|_| MockResponse::sse(&[completed(json!([]))]));
        let auth = scripted();
        let body = build_request_body(AuthKind::ChatGpt, "gpt-6.2-sol", &[], &[], None);
        let token = crate::llm_backend::InterruptToken::capture();
        crate::llm_backend::interrupt_in_flight();
        let result = call_responses_streamed(&server.base, &auth, &body, &None, far_deadline(), None, Some(token));
        assert!(is_interrupted_failure(&result));
        assert!(server.requests().is_empty());
    }

    /// An SSE body that never ends (a response still streaming).
    struct EndlessStream;

    impl std::io::Read for EndlessStream {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            std::thread::sleep(Duration::from_millis(5));
            let event = b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"x\"}\n\n";
            let n = buf.len().min(event.len());
            buf[..n].copy_from_slice(&event[..n]);
            Ok(n)
        }
    }

    #[test]
    fn stop_ends_the_read_of_a_response_still_streaming() {
        let _epoch = crate::llm_backend::interrupt_test_lock();
        let token = crate::llm_backend::InterruptToken::capture();
        interrupt_after(Duration::from_millis(100));
        let started = Instant::now();
        let parsed = parse_response_stream(
            BufReader::new(InterruptibleRead::new(EndlessStream, token)),
            AuthKind::ApiKey,
            &None,
        );
        assert!(parsed.is_err(), "the endless stream stops being read");
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
