//! OAuth protocol pieces of "Sign in with ChatGPT" (SIWC), open-source
//! dynamic-registration flow (https://developers.openai.com/siwc/llms-full.txt,
//! "Registration and sign-in", "Accounts and sessions", "Token reference").
//!
//! Pure helpers (random values, PKCE, authorize URL, callback validation,
//! token-response parsing, token-endpoint error classification) plus the three
//! HTTP calls against the OpenAI auth server (code exchange, refresh, revoke).
//! Nothing here touches disk or global state — `siwc::Session` owns that.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::{anyhow, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use ring::digest::{digest, SHA256};
use ring::rand::{SecureRandom, SystemRandom};
use serde::Deserialize;
use serde_json::Value;

/// `client_id` of the first-time registration entrypoint. Never saved, never
/// used for code exchange or refresh.
pub const DYNAMIC_CLIENT_ID: &str = "dynamic_agent_client";
/// `agent_name_hint` sent on first registration only. Must match across
/// installations (docs: "your app's actual name, used consistently").
pub const AGENT_NAME_HINT: &str = "Alfred";
/// Identity scopes + ChatGPT plan usage scopes, in the documented order.
pub const SCOPES: &str =
    "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
/// The grant that authorises inference on the user's ChatGPT plan.
pub const PLAN_USAGE_SCOPE: &str = "chatgpt.tokens.use.direct";
/// `resource` parameter of authorize / code exchange / refresh.
pub const RESOURCE: &str = "https://api.openai.com/v1";
/// Loopback callback path. Only the port may vary between attempts.
pub const CALLBACK_PATH: &str = "/auth/callback";

const HTTP_TIMEOUT_SECS: u64 = 30;

/// OpenAI auth-server endpoints. Production values come from the SIWC docs
/// (`https://auth.openai.com/.well-known/openid-configuration`); tests point
/// them at a local mock server.
#[derive(Debug, Clone)]
pub struct Endpoints {
    pub issuer: String,
    pub authorize: String,
    pub token: String,
    pub jwks: String,
    pub discovery: String,
}

impl Endpoints {
    pub fn production() -> Self {
        Self {
            issuer: "https://auth.openai.com".to_string(),
            authorize: "https://auth.openai.com/api/accounts/authorize".to_string(),
            token: "https://auth.openai.com/api/accounts/oauth/token".to_string(),
            jwks: "https://auth.openai.com/.well-known/jwks.json".to_string(),
            discovery: "https://auth.openai.com/.well-known/openid-configuration".to_string(),
        }
    }
}

// ── Random values / PKCE ──────────────────────────────────────────

/// `n` bytes from the OS CSPRNG, base64url without padding.
pub fn random_urlsafe(n: usize) -> Result<String> {
    let mut buf = vec![0u8; n];
    SystemRandom::new()
        .fill(&mut buf)
        .map_err(|_| anyhow!("siwc_random_unavailable"))?;
    Ok(URL_SAFE_NO_PAD.encode(buf))
}

/// PKCE S256 challenge: base64url(SHA-256(verifier)) without padding.
pub fn code_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(digest(&SHA256, verifier.as_bytes()).as_ref())
}

/// A fresh UUIDv4 host identifier in the documented `urn:uuid:` form.
pub fn new_host_id() -> Result<String> {
    let mut b = [0u8; 16];
    SystemRandom::new()
        .fill(&mut b)
        .map_err(|_| anyhow!("siwc_random_unavailable"))?;
    b[6] = (b[6] & 0x0f) | 0x40; // version 4
    b[8] = (b[8] & 0x3f) | 0x80; // RFC 4122 variant
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    Ok(format!(
        "urn:uuid:{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    ))
}

/// Constant-time string equality (state / nonce comparison).
pub fn constant_time_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Everything one authorization attempt must remember until its callback
/// completes: fresh `state`, `nonce`, PKCE verifier, the exact redirect URI,
/// and — for a re-authorization — the saved issued client ID.
#[derive(Clone)]
pub struct PendingAuthorization {
    pub state: String,
    pub nonce: String,
    pub code_verifier: String,
    pub redirect_uri: String,
    /// `None` = first-time dynamic registration; `Some` = saved issued client.
    pub saved_client_id: Option<String>,
}

impl std::fmt::Debug for PendingAuthorization {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingAuthorization")
            .field("redirect_uri", &self.redirect_uri)
            .field("saved_client_id", &self.saved_client_id)
            .finish_non_exhaustive()
    }
}

impl PendingAuthorization {
    pub fn new(redirect_uri: String, saved_client_id: Option<String>) -> Result<Self> {
        Ok(Self {
            state: random_urlsafe(32)?,
            nonce: random_urlsafe(32)?,
            // 32 random bytes → 43 base64url chars (RFC 7636 minimum length).
            code_verifier: random_urlsafe(32)?,
            redirect_uri,
            saved_client_id,
        })
    }

    pub fn is_registration(&self) -> bool {
        self.saved_client_id.is_none()
    }
}

/// `http://127.0.0.1:<port>/auth/callback` — never `localhost` (docs).
pub fn redirect_uri_for_port(port: u16) -> String {
    format!("http://127.0.0.1:{port}{CALLBACK_PATH}")
}

/// Optional re-authorization parameters.
#[derive(Debug, Default, Clone)]
pub struct AuthorizeHints<'a> {
    /// Retained ID token of this account (re-authorization only).
    pub id_token_hint: Option<&'a str>,
    /// Saved email of this account (re-authorization only).
    pub login_hint: Option<&'a str>,
    /// Ask OpenAI to show the consent screen again (user re-enables plan use).
    pub force_consent: bool,
}

/// Authorize URL for one attempt. Registration sends `dynamic_agent_client` +
/// `agent_name_hint`; re-authorization sends the saved issued client ID and
/// omits `agent_name_hint`. Every value is URL-encoded.
///
/// The URL can carry `id_token_hint`: callers must never log it.
pub fn authorize_url(
    endpoints: &Endpoints,
    pending: &PendingAuthorization,
    host_id: &str,
    hints: &AuthorizeHints<'_>,
) -> String {
    let mut q = url::form_urlencoded::Serializer::new(String::new());
    match pending.saved_client_id.as_deref() {
        None => {
            q.append_pair("client_id", DYNAMIC_CLIENT_ID);
            q.append_pair("agent_name_hint", AGENT_NAME_HINT);
        }
        Some(client_id) => {
            q.append_pair("client_id", client_id);
            if let Some(hint) = hints.id_token_hint {
                q.append_pair("id_token_hint", hint);
            }
            if let Some(hint) = hints.login_hint {
                q.append_pair("login_hint", hint);
            }
        }
    }
    q.append_pair("ext_agent_host_id", host_id);
    q.append_pair("response_type", "code");
    q.append_pair("redirect_uri", &pending.redirect_uri);
    q.append_pair("scope", SCOPES);
    q.append_pair("resource", RESOURCE);
    q.append_pair("state", &pending.state);
    q.append_pair("nonce", &pending.nonce);
    q.append_pair("code_challenge_method", "S256");
    q.append_pair("code_challenge", &code_challenge(&pending.code_verifier));
    if hints.force_consent {
        // OAuth authorization parameter (not the Responses body `prompt`).
        q.append_pair("prompt", "consent");
    }
    format!("{}?{}", endpoints.authorize, q.finish())
}

// ── Callback ──────────────────────────────────────────────────────

/// Parse an HTTP request target (`/auth/callback?code=…`). `None` when the
/// path is not the callback path (favicon, probes, …).
pub fn parse_callback_target(target: &str) -> Option<HashMap<String, String>> {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    if path != CALLBACK_PATH {
        return None;
    }
    Some(url::form_urlencoded::parse(query.as_bytes()).into_owned().collect())
}

/// A validated callback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallbackOutcome {
    /// Code to exchange with the resolved issued client ID.
    Authorized {
        code: String,
        client_id: String,
        scope: Option<String>,
    },
    /// The user declined consent (`error=access_denied`).
    Declined,
}

/// Validate a callback against its pending attempt, in the documented order:
/// state first (even for errors), then OAuth `error`, then code + client ID.
pub fn validate_callback(
    pending: &PendingAuthorization,
    params: &HashMap<String, String>,
) -> Result<CallbackOutcome> {
    let state = params.get("state").map(String::as_str).unwrap_or_default();
    if state.is_empty() || !constant_time_eq(state, &pending.state) {
        return Err(anyhow!("chatgpt_state_mismatch:the sign-in response does not belong to this attempt"));
    }
    if let Some(error) = params.get("error").filter(|e| !e.is_empty()) {
        if error == "access_denied" {
            return Ok(CallbackOutcome::Declined);
        }
        let description = params.get("error_description").cloned().unwrap_or_default();
        return Err(anyhow!("chatgpt_authorize_failed:{error}:{description}"));
    }
    let code = params
        .get("code")
        .filter(|c| !c.is_empty())
        .cloned()
        .ok_or_else(|| anyhow!("chatgpt_authorize_failed:callback without code"))?;
    let returned = params.get("client_id").filter(|c| !c.is_empty()).cloned();
    let client_id = match (&pending.saved_client_id, returned) {
        (None, Some(issued)) if issued != DYNAMIC_CLIENT_ID => issued,
        (None, _) => {
            return Err(anyhow!(
                "chatgpt_registration_incomplete:the callback did not return an issued client ID"
            ))
        }
        (Some(saved), None) => saved.clone(),
        (Some(saved), Some(returned)) if &returned == saved => returned,
        (Some(_), Some(_)) => {
            return Err(anyhow!(
                "chatgpt_client_mismatch:the callback returned a different client ID than this account's registration"
            ))
        }
    };
    Ok(CallbackOutcome::Authorized {
        code,
        client_id,
        scope: params.get("scope").cloned(),
    })
}

// ── Token responses ───────────────────────────────────────────────

/// Token-endpoint success body (code exchange and refresh).
#[derive(Deserialize, Clone)]
pub struct TokenResponse {
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub id_token: Option<String>,
    #[serde(default)]
    pub expires_in: Option<i64>,
    #[serde(default)]
    pub scope: Option<String>,
    /// Format undocumented (field name only) — see [`parse_epoch_ms`].
    #[serde(default)]
    pub earliest_refresh_at: Option<Value>,
}

impl std::fmt::Debug for TokenResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenResponse")
            .field("expires_in", &self.expires_in)
            .field("scope", &self.scope)
            .finish_non_exhaustive()
    }
}

/// Split a space-separated `scope` value.
pub fn parse_scopes(scope: &str) -> Vec<String> {
    let mut v: Vec<String> = scope.split_whitespace().map(String::from).collect();
    v.sort();
    v.dedup();
    v
}

/// Best-effort epoch-ms from an undocumented timestamp field: Unix seconds,
/// Unix milliseconds (> 1e12), a numeric string, or RFC 3339.
pub fn parse_epoch_ms(value: &Value) -> Option<i64> {
    let from_number = |n: f64| -> Option<i64> {
        if !n.is_finite() || n <= 0.0 {
            return None;
        }
        Some(if n > 1e12 { n as i64 } else { (n * 1000.0) as i64 })
    };
    match value {
        Value::Number(n) => n.as_f64().and_then(from_number),
        Value::String(s) => s
            .trim()
            .parse::<f64>()
            .ok()
            .and_then(from_number)
            .or_else(|| {
                chrono::DateTime::parse_from_rfc3339(s.trim())
                    .ok()
                    .map(|d| d.timestamp_millis())
            }),
        _ => None,
    }
}

/// How a token-endpoint failure must be handled ("Refresh errors").
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenEndpointError {
    /// The refresh token / code can never work again: clear the tokens and
    /// repeat OAuth with the saved issued client ID.
    Unusable(String),
    /// `invalid_client`: the issued client is no longer valid.
    InvalidClient(String),
    /// Network failure or 5xx: keep the credentials, retry later.
    Transient(String),
    /// Anything else (4xx with an unexpected body).
    Other(String),
}

impl std::fmt::Display for TokenEndpointError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unusable(m) => write!(f, "unusable_grant:{m}"),
            Self::InvalidClient(m) => write!(f, "invalid_client:{m}"),
            Self::Transient(m) => write!(f, "transient:{m}"),
            Self::Other(m) => write!(f, "token_endpoint_error:{m}"),
        }
    }
}

const UNUSABLE_GRANT_CODES: &[&str] = &[
    "invalid_grant",
    "invalid_refresh_token",
    "token_expired",
    "refresh_token_expired",
    "refresh_token_invalidated",
    "refresh_token_reused",
];

/// Machine-readable error code of an OAuth / OpenAI error body: `error`
/// (string, RFC 6749), `error.code` (object form), or top-level `code`.
pub fn error_code_of(body: &Value) -> Option<String> {
    body.get("error")
        .and_then(|e| e.as_str().map(String::from).or_else(|| e.get("code").and_then(|c| c.as_str()).map(String::from)))
        .or_else(|| body.get("code").and_then(|c| c.as_str()).map(String::from))
        .filter(|c| !c.is_empty())
}

/// Classify a token-endpoint failure. `status == None` = transport failure.
pub fn classify_token_error(status: Option<u16>, body: &str) -> TokenEndpointError {
    let Some(status) = status else {
        return TokenEndpointError::Transient(body.to_string());
    };
    let parsed: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let code = error_code_of(&parsed).unwrap_or_default();
    let detail = format!("{status}:{code}");
    if UNUSABLE_GRANT_CODES.contains(&code.as_str()) {
        TokenEndpointError::Unusable(detail)
    } else if code == "invalid_client" {
        TokenEndpointError::InvalidClient(detail)
    } else if status >= 500 || status == 429 {
        TokenEndpointError::Transient(detail)
    } else {
        TokenEndpointError::Other(detail)
    }
}

fn http_agent() -> ureq::Agent {
    crate::net::agent_builder()
        .timeout(Duration::from_secs(HTTP_TIMEOUT_SECS))
        .redirects(0)
        .build()
}

/// POST a form to the token endpoint and parse the token response.
fn post_token_form(
    endpoints: &Endpoints,
    form: &[(&str, &str)],
) -> std::result::Result<TokenResponse, TokenEndpointError> {
    match http_agent().post(&endpoints.token).send_form(form) {
        Ok(resp) => {
            let body = resp
                .into_string()
                .map_err(|e| TokenEndpointError::Transient(format!("read:{e}")))?;
            serde_json::from_str::<TokenResponse>(&body)
                .map_err(|e| TokenEndpointError::Other(format!("200:unparseable token response ({e})")))
        }
        Err(ureq::Error::Status(status, resp)) => {
            let body = resp.into_string().unwrap_or_default();
            Err(classify_token_error(Some(status), &body))
        }
        Err(e) => Err(classify_token_error(None, &e.to_string())),
    }
}

/// Exchange the authorization code (issued client ID, PKCE verifier, same
/// redirect URI and resource; no client secret).
pub fn exchange_code(
    endpoints: &Endpoints,
    client_id: &str,
    code: &str,
    pending: &PendingAuthorization,
) -> std::result::Result<TokenResponse, TokenEndpointError> {
    post_token_form(
        endpoints,
        &[
            ("grant_type", "authorization_code"),
            ("client_id", client_id),
            ("code", code),
            ("code_verifier", &pending.code_verifier),
            ("redirect_uri", &pending.redirect_uri),
            ("resource", RESOURCE),
        ],
    )
}

/// Refresh with the rotating refresh token. `scope` is omitted to retain the
/// grant (docs: "omit scope to retain the grant").
pub fn refresh(
    endpoints: &Endpoints,
    client_id: &str,
    refresh_token: &str,
) -> std::result::Result<TokenResponse, TokenEndpointError> {
    post_token_form(
        endpoints,
        &[
            ("grant_type", "refresh_token"),
            ("client_id", client_id),
            ("refresh_token", refresh_token),
            ("resource", RESOURCE),
        ],
    )
}

/// `revocation_endpoint` from the OIDC discovery document (the docs require
/// reading it from discovery rather than hard-coding it).
pub fn discover_revocation_endpoint(
    endpoints: &Endpoints,
) -> std::result::Result<String, TokenEndpointError> {
    let resp = http_agent().get(&endpoints.discovery).call().map_err(|e| match e {
        ureq::Error::Status(s, _) if s < 500 => TokenEndpointError::Other(format!("discovery:{s}")),
        other => TokenEndpointError::Transient(format!("discovery:{other}")),
    })?;
    let doc: Value = resp
        .into_json()
        .map_err(|e| TokenEndpointError::Transient(format!("discovery:read:{e}")))?;
    doc.get("revocation_endpoint")
        .and_then(|v| v.as_str())
        .filter(|v| !v.is_empty())
        .map(String::from)
        .ok_or_else(|| TokenEndpointError::Other("discovery:no revocation_endpoint".to_string()))
}

/// Revoke the renewable session. An empty HTTP 200 is success, including for
/// an already-invalid token.
pub fn revoke(
    revocation_url: &str,
    client_id: &str,
    refresh_token: &str,
) -> std::result::Result<(), TokenEndpointError> {
    match http_agent().post(revocation_url).send_form(&[
        ("token", refresh_token),
        ("token_type_hint", "refresh_token"),
        ("client_id", client_id),
    ]) {
        Ok(_) => Ok(()),
        Err(ureq::Error::Status(status, resp)) => {
            let body = resp.into_string().unwrap_or_default();
            Err(classify_token_error(Some(status), &body))
        }
        Err(e) => Err(TokenEndpointError::Transient(e.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pending(saved: Option<&str>) -> PendingAuthorization {
        PendingAuthorization {
            state: "state-abc".into(),
            nonce: "nonce-xyz".into(),
            code_verifier: "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk".into(),
            redirect_uri: redirect_uri_for_port(54321),
            saved_client_id: saved.map(String::from),
        }
    }

    fn params(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn pkce_challenge_matches_rfc7636_appendix_b() {
        assert_eq!(
            code_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn random_values_are_fresh_urlsafe_and_long_enough() {
        let p1 = PendingAuthorization::new(redirect_uri_for_port(1), None).unwrap();
        let p2 = PendingAuthorization::new(redirect_uri_for_port(1), None).unwrap();
        assert_ne!(p1.state, p2.state);
        assert_ne!(p1.nonce, p2.nonce);
        assert_ne!(p1.code_verifier, p2.code_verifier);
        assert_ne!(p1.state, p1.nonce);
        for v in [&p1.state, &p1.nonce, &p1.code_verifier] {
            assert!(v.len() >= 43, "{v}");
            assert!(v.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
        }
    }

    #[test]
    fn host_id_is_a_v4_urn_uuid() {
        let id = new_host_id().unwrap();
        let re = regex::Regex::new(
            "^urn:uuid:[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$",
        )
        .unwrap();
        assert!(re.is_match(&id), "{id}");
        assert_ne!(id, new_host_id().unwrap());
    }

    #[test]
    fn redirect_uri_is_loopback_ip_not_localhost() {
        assert_eq!(redirect_uri_for_port(1455), "http://127.0.0.1:1455/auth/callback");
    }

    fn query_of(url: &str) -> HashMap<String, String> {
        let (_, q) = url.split_once('?').unwrap();
        url::form_urlencoded::parse(q.as_bytes()).into_owned().collect()
    }

    #[test]
    fn registration_authorize_url_carries_every_documented_parameter() {
        let p = pending(None);
        let url = authorize_url(
            &Endpoints::production(),
            &p,
            "urn:uuid:1",
            &AuthorizeHints { id_token_hint: Some("ignored"), login_hint: Some("ignored"), force_consent: false },
        );
        assert!(url.starts_with("https://auth.openai.com/api/accounts/authorize?"));
        let q = query_of(&url);
        assert_eq!(q["client_id"], "dynamic_agent_client");
        assert_eq!(q["agent_name_hint"], "Alfred");
        assert_eq!(q["ext_agent_host_id"], "urn:uuid:1");
        assert_eq!(q["response_type"], "code");
        assert_eq!(q["redirect_uri"], "http://127.0.0.1:54321/auth/callback");
        assert_eq!(
            q["scope"],
            "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct"
        );
        assert_eq!(q["resource"], "https://api.openai.com/v1");
        assert_eq!(q["state"], "state-abc");
        assert_eq!(q["nonce"], "nonce-xyz");
        assert_eq!(q["code_challenge_method"], "S256");
        assert_eq!(q["code_challenge"], "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
        // Hints are re-authorization only.
        assert!(!q.contains_key("id_token_hint"));
        assert!(!q.contains_key("login_hint"));
        assert!(!q.contains_key("prompt"));
        // The raw URL is encoded (spaces, colons, slashes).
        assert!(url.contains("scope=openid+profile"));
        assert!(url.contains("redirect_uri=http%3A%2F%2F127.0.0.1%3A54321%2Fauth%2Fcallback"));
    }

    #[test]
    fn reauthorization_url_uses_saved_client_and_omits_agent_name() {
        let p = pending(Some("oaiapp_saved"));
        let url = authorize_url(
            &Endpoints::production(),
            &p,
            "urn:uuid:1",
            &AuthorizeHints { id_token_hint: Some("eyJ.hint"), login_hint: Some("a@b.c"), force_consent: true },
        );
        let q = query_of(&url);
        assert_eq!(q["client_id"], "oaiapp_saved");
        assert!(!q.contains_key("agent_name_hint"));
        assert_eq!(q["ext_agent_host_id"], "urn:uuid:1");
        assert_eq!(q["id_token_hint"], "eyJ.hint");
        assert_eq!(q["login_hint"], "a@b.c");
        assert_eq!(q["prompt"], "consent");
    }

    #[test]
    fn callback_target_parsing_requires_exact_path() {
        let p = parse_callback_target("/auth/callback?code=c1&state=s&scope=a+b").unwrap();
        assert_eq!(p["code"], "c1");
        assert_eq!(p["scope"], "a b");
        assert!(parse_callback_target("/callback?code=c1").is_none());
        assert!(parse_callback_target("/favicon.ico").is_none());
        assert!(parse_callback_target("/auth/callback/extra?code=1").is_none());
    }

    #[test]
    fn registration_callback_yields_issued_client_id() {
        let out = validate_callback(
            &pending(None),
            &params(&[("code", "c1"), ("state", "state-abc"), ("client_id", "oaiapp_new"), ("scope", "openid")]),
        )
        .unwrap();
        assert_eq!(
            out,
            CallbackOutcome::Authorized { code: "c1".into(), client_id: "oaiapp_new".into(), scope: Some("openid".into()) }
        );
    }

    #[test]
    fn registration_callback_without_issued_client_is_incomplete() {
        for extra in [vec![], vec![("client_id", "dynamic_agent_client")]] {
            let mut p = vec![("code", "c1"), ("state", "state-abc")];
            p.extend(extra);
            let err = validate_callback(&pending(None), &params(&p)).unwrap_err().to_string();
            assert!(err.starts_with("chatgpt_registration_incomplete:"), "{err}");
        }
    }

    #[test]
    fn reauth_callback_keeps_saved_client_and_rejects_a_different_one() {
        let out = validate_callback(&pending(Some("oaiapp_saved")), &params(&[("code", "c"), ("state", "state-abc")])).unwrap();
        assert!(matches!(out, CallbackOutcome::Authorized { ref client_id, .. } if client_id == "oaiapp_saved"));
        let err = validate_callback(
            &pending(Some("oaiapp_saved")),
            &params(&[("code", "c"), ("state", "state-abc"), ("client_id", "oaiapp_other")]),
        )
        .unwrap_err()
        .to_string();
        assert!(err.starts_with("chatgpt_client_mismatch:"), "{err}");
    }

    #[test]
    fn state_is_validated_before_anything_else() {
        for p in [
            params(&[("code", "c"), ("state", "forged"), ("client_id", "oaiapp_x")]),
            params(&[("code", "c"), ("client_id", "oaiapp_x")]),
            params(&[("error", "access_denied"), ("state", "forged")]),
        ] {
            let err = validate_callback(&pending(None), &p).unwrap_err().to_string();
            assert!(err.starts_with("chatgpt_state_mismatch:"), "{err}");
        }
    }

    #[test]
    fn declined_consent_and_other_oauth_errors() {
        assert_eq!(
            validate_callback(&pending(None), &params(&[("error", "access_denied"), ("state", "state-abc")])).unwrap(),
            CallbackOutcome::Declined
        );
        let err = validate_callback(
            &pending(None),
            &params(&[("error", "server_error"), ("error_description", "boom"), ("state", "state-abc")]),
        )
        .unwrap_err()
        .to_string();
        assert_eq!(err, "chatgpt_authorize_failed:server_error:boom");
        let err = validate_callback(&pending(None), &params(&[("state", "state-abc")])).unwrap_err().to_string();
        assert!(err.starts_with("chatgpt_authorize_failed:"), "{err}");
    }

    #[test]
    fn scopes_and_timestamps_parse() {
        assert_eq!(
            parse_scopes("resource.invoke openid  chatgpt.tokens.use.direct openid"),
            vec!["chatgpt.tokens.use.direct", "openid", "resource.invoke"]
        );
        assert_eq!(parse_epoch_ms(&serde_json::json!(1790032532)), Some(1_790_032_532_000));
        assert_eq!(parse_epoch_ms(&serde_json::json!(1_790_032_532_000_i64)), Some(1_790_032_532_000));
        assert_eq!(parse_epoch_ms(&serde_json::json!("1790032532")), Some(1_790_032_532_000));
        assert_eq!(parse_epoch_ms(&serde_json::json!("2026-09-29T00:00:00Z")), Some(1_790_640_000_000));
        assert_eq!(parse_epoch_ms(&serde_json::json!(null)), None);
        assert_eq!(parse_epoch_ms(&serde_json::json!("soon")), None);
    }

    #[test]
    fn token_errors_classify_per_refresh_error_table() {
        for code in UNUSABLE_GRANT_CODES {
            let body = format!(r#"{{"error":"{code}"}}"#);
            assert!(matches!(classify_token_error(Some(400), &body), TokenEndpointError::Unusable(_)), "{code}");
        }
        assert!(matches!(
            classify_token_error(Some(401), r#"{"error":{"code":"refresh_token_reused","message":"x"}}"#),
            TokenEndpointError::Unusable(_)
        ));
        assert!(matches!(classify_token_error(Some(401), r#"{"error":"invalid_client"}"#), TokenEndpointError::InvalidClient(_)));
        assert!(matches!(classify_token_error(Some(503), "oops"), TokenEndpointError::Transient(_)));
        assert!(matches!(classify_token_error(None, "connection refused"), TokenEndpointError::Transient(_)));
        assert!(matches!(classify_token_error(Some(400), r#"{"error":"invalid_request"}"#), TokenEndpointError::Other(_)));
    }

    #[test]
    fn token_response_debug_never_prints_secrets() {
        let t: TokenResponse = serde_json::from_str(
            r#"{"access_token":"AT-SECRET","refresh_token":"RT-SECRET","id_token":"ID-SECRET","expires_in":3600,"scope":"openid"}"#,
        )
        .unwrap();
        let dbg = format!("{t:?}");
        assert!(!dbg.contains("SECRET"), "{dbg}");
        let p = pending(None);
        let dbg = format!("{p:?}");
        assert!(!dbg.contains("state-abc") && !dbg.contains("nonce-xyz") && !dbg.contains("dBjft"), "{dbg}");
    }
}
