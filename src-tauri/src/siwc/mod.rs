//! "Sign in with ChatGPT" (SIWC) — Alfred's own OAuth client for the
//! `native` LLM backend, so inference draws on the user's ChatGPT plan under
//! Alfred's own registration (listed as its own app in ChatGPT Settings →
//! Usage) instead of piggy-backing on the Codex CLI login.
//!
//! Flow (docs: https://developers.openai.com/siwc/llms-full.txt):
//! loopback listener on 127.0.0.1 → system browser on the authorize URL
//! (dynamic registration the first time, the saved issued `oaiapp_…` client
//! afterwards) → callback (state, error, client ID) → PKCE code exchange →
//! ID-token validation (JWKS signature, issuer, audience, nonce) → granted
//! scopes check (`chatgpt.tokens.use.direct`) → encrypted persistence.
//! Access tokens are refreshed near expiry and after a 401; refreshes are
//! serialised by the token mutex because the refresh token rotates. Sign-out
//! revokes the refresh token and deletes the local tokens.
//!
//! Runbook: `docs/siwc-oauth.md` (parent repo).

pub mod id_token;
mod loopback;
pub mod oauth;
pub mod store;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Result};
use serde_json::{json, Value};

use oauth::{AuthorizeHints, CallbackOutcome, Endpoints, PendingAuthorization, TokenEndpointError, TokenResponse};
use store::{CredentialStore, Registration, TokenSet};

/// How long the browser sign-in may take before the attempt is abandoned.
const SIGNIN_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// Refresh proactively when the access token expires within this window.
const REFRESH_MARGIN_MS: i64 = 5 * 60 * 1000;
/// Default access-token lifetime when `expires_in` is absent (docs: 1 h).
const DEFAULT_EXPIRES_IN_SECS: i64 = 3600;
const REVOKE_ATTEMPTS: u32 = 3;

/// Where the account manage-usage link points (docs: "Tracking usage").
pub const MANAGE_USAGE_URL: &str = "https://chatgpt.com/settings/usage";

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339()
}

/// Lifecycle state reported to the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthState {
    /// ChatGPT is not the selected auth source (never signed in, or signed out).
    SignedOut,
    /// Signed in, plan usage granted: native inference uses the ChatGPT plan.
    Connected,
    /// Signed in, but the user did not grant `chatgpt.tokens.use.direct`.
    PlanUsageDisabled,
    /// Selected, but the token set is gone or unusable: sign in again.
    ReauthRequired,
}

impl AuthState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SignedOut => "signed_out",
            Self::Connected => "connected",
            Self::PlanUsageDisabled => "plan_usage_disabled",
            Self::ReauthRequired => "reauth_required",
        }
    }
}

/// Opens the system browser on a URL (injectable for tests).
pub type BrowserOpener = Box<dyn Fn(&str) -> Result<()> + Send + Sync>;

/// One host's SIWC session: persisted registration + cached token set.
pub struct Session {
    store: CredentialStore,
    endpoints: Endpoints,
    /// Token cache; holding the lock serialises refreshes (rotating token).
    tokens: Mutex<Option<TokenSet>>,
    login_generation: AtomicU64,
    open_browser: BrowserOpener,
}

/// The process-wide session (OS keychain + production endpoints).
pub fn session() -> &'static Session {
    static SESSION: OnceLock<Session> = OnceLock::new();
    SESSION.get_or_init(|| {
        Session::new(
            CredentialStore::os_default(),
            Endpoints::production(),
            Box::new(|url| crate::command_handlers::open_external_url(url).map(|_| ())),
        )
    })
}

impl Session {
    pub fn new(store: CredentialStore, endpoints: Endpoints, open_browser: BrowserOpener) -> Self {
        Self {
            store,
            endpoints,
            tokens: Mutex::new(None),
            login_generation: AtomicU64::new(0),
            open_browser,
        }
    }

    fn token_guard(&self) -> std::sync::MutexGuard<'_, Option<TokenSet>> {
        self.tokens.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Cached token set, loading it from disk on first use.
    fn current_tokens(&self, guard: &mut Option<TokenSet>) -> Result<Option<TokenSet>> {
        if guard.is_none() {
            *guard = self.store.load_tokens()?;
        }
        Ok(guard.clone())
    }

    /// Is ChatGPT the selected auth source of the native backend? Local read.
    pub fn is_selected(&self) -> Result<bool> {
        Ok(self.store.load_registration()?.is_some_and(|r| r.active))
    }

    /// Local-only status (no network, never a model call).
    pub fn status(&self) -> Value {
        let registration = self.store.load_registration();
        let tokens = {
            let mut guard = self.token_guard();
            self.current_tokens(&mut guard)
        };
        let reg = registration.as_ref().ok().cloned().flatten().unwrap_or_default();
        let state = match (&registration, &tokens) {
            (Err(_), _) => AuthState::ReauthRequired,
            (Ok(_), _) if !reg.active => AuthState::SignedOut,
            (Ok(_), Ok(Some(t))) if t.plan_usage_granted() => AuthState::Connected,
            (Ok(_), Ok(Some(_))) => AuthState::PlanUsageDisabled,
            (Ok(_), Ok(None) | Err(_)) => AuthState::ReauthRequired,
        };
        let detail = registration.err().or(tokens.err()).map(|e| e.to_string());
        json!({
            "state": state.as_str(),
            "selected": reg.active,
            "connected": state == AuthState::Connected,
            "email": reg.email,
            "registered": reg.client_id.is_some(),
            "manage_usage_url": MANAGE_USAGE_URL,
            "detail": detail,
        })
    }

    /// Run the full browser sign-in. Blocks until the callback arrives, the
    /// attempt times out (5 min), or a newer attempt supersedes it.
    pub fn login(&self) -> Result<Value> {
        let generation = self.login_generation.fetch_add(1, Ordering::SeqCst) + 1;
        let registration = self.store.ensure_registration()?;
        let listener = loopback::CallbackListener::bind()?;
        let pending = PendingAuthorization::new(
            oauth::redirect_uri_for_port(listener.port()),
            registration.client_id.clone(),
        )?;
        let previous = {
            let mut guard = self.token_guard();
            self.current_tokens(&mut guard).ok().flatten()
        };
        let hints = AuthorizeHints {
            id_token_hint: previous.as_ref().and_then(|t| t.id_token.as_deref()),
            login_hint: registration.email.as_deref(),
            // The user signs in again after declining plan usage: ask for
            // consent explicitly (docs: "ChatGPT plan use isn't enabled").
            force_consent: previous.as_ref().is_some_and(|t| !t.plan_usage_granted()),
        };
        let url = oauth::authorize_url(&self.endpoints, &pending, &registration.ext_agent_host_id, &hints);
        crate::debug_log(&format!(
            "siwc: sign-in started ({}), callback port {}",
            if pending.is_registration() { "new registration" } else { "re-authorization" },
            listener.port()
        ));
        (self.open_browser)(&url)?;
        let request = listener.wait(Instant::now() + SIGNIN_TIMEOUT, &|| {
            self.login_generation.load(Ordering::SeqCst) != generation
        })?;
        let params = oauth::parse_callback_target(&request.target).unwrap_or_default();
        match self.finish_authorization(registration, &pending, &params) {
            Ok(status) => {
                request.respond_page(true, "Alfred est connecté à ton compte ChatGPT. Tu peux fermer cet onglet et revenir dans Alfred.");
                Ok(status)
            }
            Err(err) => {
                request.respond_page(false, "La connexion n'a pas abouti. Reviens dans Alfred pour voir le détail.");
                crate::debug_log(&format!("siwc: sign-in failed: {err}"));
                Err(err)
            }
        }
    }

    /// Callback → code exchange → ID-token validation → persistence.
    fn finish_authorization(
        &self,
        mut registration: Registration,
        pending: &PendingAuthorization,
        params: &std::collections::HashMap<String, String>,
    ) -> Result<Value> {
        let (code, client_id, callback_scope) = match oauth::validate_callback(pending, params)? {
            CallbackOutcome::Declined => {
                return Err(anyhow!(
                    "chatgpt_consent_declined:the ChatGPT authorization was declined in the browser"
                ))
            }
            CallbackOutcome::Authorized { code, client_id, scope } => (code, client_id, scope),
        };
        let response = oauth::exchange_code(&self.endpoints, &client_id, &code, pending).map_err(|e| match e {
            TokenEndpointError::Unusable(_) => {
                anyhow!("chatgpt_code_exchange_failed:the sign-in code was refused, start the sign-in again")
            }
            other => anyhow!("chatgpt_code_exchange_failed:{other}"),
        })?;
        let id_token = response
            .id_token
            .clone()
            .ok_or_else(|| anyhow!("chatgpt_id_token_invalid:token response without id_token"))?;
        let jwks = id_token::fetch_jwks(&self.endpoints.jwks)?;
        let identity = id_token::validate(
            &id_token,
            &jwks,
            &id_token::Expected { issuer: &self.endpoints.issuer, client_id: &client_id, nonce: &pending.nonce },
            now_ms() / 1000,
        )?;
        if registration.client_id.as_deref() == Some(client_id.as_str()) {
            if let Some(known) = registration.subject.as_deref() {
                if known != identity.subject {
                    return Err(anyhow!(
                        "chatgpt_account_mismatch:this ChatGPT account is not the one registered on this computer"
                    ));
                }
            }
        }
        let refresh_token = response.refresh_token.clone().ok_or_else(|| {
            anyhow!("chatgpt_no_refresh_token:the sign-in did not grant offline access")
        })?;
        let mut tokens = token_set_from(&response, refresh_token, None, now_ms());
        if response.scope.is_none() {
            tokens.scopes = callback_scope.as_deref().map(oauth::parse_scopes).unwrap_or_default();
        }
        registration.client_id = Some(client_id);
        registration.subject = Some(identity.subject);
        registration.email = identity.email;
        registration.active = true;
        {
            let mut guard = self.token_guard();
            self.store.save_tokens(&tokens)?;
            self.store.save_registration(&registration)?;
            *guard = Some(tokens.clone());
        }
        on_account_changed();
        crate::debug_log(&format!(
            "siwc: signed in, plan usage {}",
            if tokens.plan_usage_granted() { "granted" } else { "NOT granted" }
        ));
        Ok(self.status())
    }

    /// Bearer for a `/v1/responses` or `/v1/models` request, refreshed when
    /// close to expiry.
    pub fn bearer(&self) -> Result<String> {
        let registration = self.store.load_registration()?.unwrap_or_default();
        if !registration.active {
            return Err(anyhow!("chatgpt_not_signed_in:sign in with ChatGPT first"));
        }
        let mut guard = self.token_guard();
        let tokens = self
            .current_tokens(&mut guard)
            .map_err(|e| anyhow!("chatgpt_reauth_required:{e}"))?
            .ok_or_else(|| anyhow!("chatgpt_reauth_required:no ChatGPT session on this computer"))?;
        if !tokens.plan_usage_granted() {
            return Err(anyhow!(
                "chatgpt_plan_usage_disabled:ChatGPT plan usage was not authorized for Alfred"
            ));
        }
        let now = now_ms();
        let expiring = tokens.expires_at_ms - now < REFRESH_MARGIN_MS;
        let expired = tokens.expires_at_ms <= now;
        let refresh_allowed = tokens.earliest_refresh_at_ms.is_none_or(|t| now >= t);
        if expired || (expiring && refresh_allowed) {
            return self.refresh_locked(&mut guard, &registration, tokens);
        }
        Ok(tokens.access_token)
    }

    /// After a 401 on `stale`: refresh once (unless another caller already
    /// did) and return the new bearer.
    pub fn bearer_after_unauthorized(&self, stale: &str) -> Result<String> {
        let registration = self.store.load_registration()?.unwrap_or_default();
        let mut guard = self.token_guard();
        let tokens = self
            .current_tokens(&mut guard)
            .map_err(|e| anyhow!("chatgpt_reauth_required:{e}"))?
            .ok_or_else(|| anyhow!("chatgpt_reauth_required:no ChatGPT session on this computer"))?;
        if tokens.access_token != stale {
            return Ok(tokens.access_token);
        }
        self.refresh_locked(&mut guard, &registration, tokens)
    }

    /// Refresh with the token lock held; persists the rotated token set.
    fn refresh_locked(
        &self,
        guard: &mut Option<TokenSet>,
        registration: &Registration,
        tokens: TokenSet,
    ) -> Result<String> {
        let client_id = registration
            .client_id
            .clone()
            .ok_or_else(|| anyhow!("chatgpt_reauth_required:no issued client ID"))?;
        match oauth::refresh(&self.endpoints, &client_id, &tokens.refresh_token) {
            Ok(response) => {
                let fresh = token_set_from(&response, response.refresh_token.clone().unwrap_or(tokens.refresh_token.clone()), Some(&tokens), now_ms());
                self.store.save_tokens(&fresh)?;
                let bearer = fresh.access_token.clone();
                *guard = Some(fresh);
                crate::debug_log("siwc: access token refreshed");
                Ok(bearer)
            }
            Err(TokenEndpointError::Unusable(detail)) => {
                crate::debug_log(&format!("siwc: refresh token unusable ({detail}), clearing local tokens"));
                self.store.clear_tokens()?;
                *guard = None;
                Err(anyhow!("chatgpt_reauth_required:the ChatGPT session expired or was disconnected ({detail})"))
            }
            Err(TokenEndpointError::InvalidClient(detail)) => {
                // The issued registration is gone: forget it (keep the host ID)
                // so the next sign-in registers a new client.
                crate::debug_log(&format!("siwc: issued client rejected ({detail}), registration reset"));
                self.store.clear_tokens()?;
                let reset = Registration {
                    ext_agent_host_id: registration.ext_agent_host_id.clone(),
                    active: registration.active,
                    ..Registration::default()
                };
                self.store.save_registration(&reset)?;
                *guard = None;
                Err(anyhow!("chatgpt_reauth_required:Alfred's ChatGPT registration is no longer valid ({detail})"))
            }
            Err(TokenEndpointError::Transient(detail)) => Err(anyhow!(
                "chatgpt_refresh_unavailable:could not reach the OpenAI sign-in service ({detail})"
            )),
            Err(TokenEndpointError::Other(detail)) => Err(anyhow!("chatgpt_refresh_failed:{detail}")),
        }
    }

    /// Sign out: revoke the refresh token (bounded retries on transient
    /// failures), then clear the local tokens whatever the outcome. The
    /// registration (host ID, issued client ID) is kept for the next sign-in.
    pub fn logout(&self) -> Result<Value> {
        let mut guard = self.token_guard();
        let registration = self.store.load_registration()?.unwrap_or_default();
        let tokens = self.current_tokens(&mut guard).ok().flatten();
        let confirmed = match (&tokens, registration.client_id.as_deref()) {
            (Some(t), Some(client_id)) => self.revoke_with_retry(client_id, &t.refresh_token),
            _ => true,
        };
        self.store.clear_tokens()?;
        *guard = None;
        if registration.active {
            self.store.save_registration(&Registration { active: false, ..registration })?;
        }
        drop(guard);
        on_account_changed();
        crate::debug_log(&format!("siwc: signed out (remote revocation confirmed: {confirmed})"));
        let mut status = self.status();
        status["remote_revocation_confirmed"] = json!(confirmed);
        Ok(status)
    }

    fn revoke_with_retry(&self, client_id: &str, refresh_token: &str) -> bool {
        for attempt in 0..REVOKE_ATTEMPTS {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(500 * (1 << attempt)));
            }
            let outcome = oauth::discover_revocation_endpoint(&self.endpoints)
                .and_then(|url| oauth::revoke(&url, client_id, refresh_token));
            match outcome {
                Ok(()) => return true,
                // The token is already dead server-side: nothing left to revoke.
                Err(TokenEndpointError::Unusable(_)) => return true,
                Err(TokenEndpointError::Transient(detail)) => {
                    crate::debug_log(&format!("siwc: revocation attempt {} failed ({detail})", attempt + 1));
                }
                Err(other) => {
                    crate::debug_log(&format!("siwc: revocation refused ({other})"));
                    return false;
                }
            }
        }
        false
    }
}

/// Build the stored token set from a token response. `previous` supplies the
/// ID token / scopes a refresh response may omit.
fn token_set_from(
    response: &TokenResponse,
    refresh_token: String,
    previous: Option<&TokenSet>,
    now: i64,
) -> TokenSet {
    let expires_in = response.expires_in.filter(|s| *s > 0).unwrap_or(DEFAULT_EXPIRES_IN_SECS);
    TokenSet {
        access_token: response.access_token.clone(),
        refresh_token,
        id_token: response.id_token.clone().or_else(|| previous.and_then(|p| p.id_token.clone())),
        expires_at_ms: now + expires_in * 1000,
        earliest_refresh_at_ms: response.earliest_refresh_at.as_ref().and_then(oauth::parse_epoch_ms),
        scopes: response
            .scope
            .as_deref()
            .map(oauth::parse_scopes)
            .or_else(|| previous.map(|p| p.scopes.clone()))
            .unwrap_or_default(),
        saved_at: now_iso(),
    }
}

/// A different account / auth source may see a different model catalog.
fn on_account_changed() {
    crate::openai_client::reset_account_caches();
    crate::llm_models::unusable_models().clear();
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use crate::test_http::{MockResponse, MockServer, Recorded};
    use std::sync::Arc;

    pub const ISSUED: &str = "oaiapp_test_issued";

    pub fn endpoints(server: &MockServer) -> Endpoints {
        Endpoints {
            issuer: "https://auth.openai.com".into(),
            authorize: server.url("/api/accounts/authorize"),
            token: server.url("/api/accounts/oauth/token"),
            jwks: server.url("/.well-known/jwks.json"),
            discovery: server.url("/.well-known/openid-configuration"),
        }
    }

    pub fn token_body(access: &str, refresh: &str, scope: &str, id_token: Option<String>) -> Value {
        let mut body = json!({
            "access_token": access, "refresh_token": refresh, "token_type": "Bearer",
            "expires_in": 3600, "scope": scope,
        });
        if let Some(id) = id_token {
            body["id_token"] = json!(id);
        }
        body
    }

    /// Mock auth server. `on_token` answers the token endpoint.
    pub fn auth_server(on_token: impl Fn(&Recorded) -> MockResponse + Send + Sync + 'static) -> MockServer {
        let on_token = Arc::new(on_token);
        MockServer::start(move |req| match req.path() {
            "/api/accounts/oauth/token" => on_token(req),
            "/.well-known/jwks.json" => MockResponse::json(200, id_token::test_support::jwks("kid-1")),
            "/.well-known/openid-configuration" => MockResponse::json(200, json!({
                "issuer": "https://auth.openai.com",
                "revocation_endpoint": format!("{}/api/accounts/oauth/revoke", req.header("Host").map(|h| format!("http://{h}")).unwrap_or_default()),
            })),
            "/api/accounts/oauth/revoke" => MockResponse { status: 200, content_type: "application/json", body: String::new(), headers: Vec::new() },
            _ => MockResponse::json(404, json!({"error": "not_found"})),
        })
    }

    pub fn signed_id_token(nonce: &str, sub: &str) -> String {
        let now = now_ms() / 1000;
        id_token::test_support::sign(
            "kid-1",
            &json!({
                "iss": "https://auth.openai.com", "aud": ISSUED, "sub": sub,
                "email": "user@example.com", "nonce": nonce, "iat": now, "exp": now + 3600,
            }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;
    use crate::test_http::MockResponse;
    use std::collections::HashMap;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;
    use store::test_support::MemoryVault;

    fn session_with(server: &crate::test_http::MockServer, dir: &std::path::Path, opener: BrowserOpener) -> Session {
        Session::new(
            CredentialStore::new(dir.to_path_buf(), Box::new(MemoryVault::default())),
            endpoints(server),
            opener,
        )
    }

    fn no_browser() -> BrowserOpener {
        Box::new(|_| Ok(()))
    }

    /// Seed an active registration + token set expiring at `expires_at_ms`.
    fn seed(session: &Session, expires_at_ms: i64, scopes: &[&str]) {
        session
            .store
            .save_registration(&Registration {
                ext_agent_host_id: "urn:uuid:host".into(),
                client_id: Some(ISSUED.into()),
                subject: Some("sub-1".into()),
                email: Some("user@example.com".into()),
                active: true,
            })
            .unwrap();
        session
            .store
            .save_tokens(&TokenSet {
                access_token: "AT-1".into(),
                refresh_token: "RT-1".into(),
                id_token: None,
                expires_at_ms,
                earliest_refresh_at_ms: None,
                scopes: scopes.iter().map(|s| s.to_string()).collect(),
                saved_at: now_iso(),
            })
            .unwrap();
    }

    const PLAN: &[&str] = &["chatgpt.tokens.use.direct", "offline_access", "openid"];

    /// End-to-end sign-in against the mock auth server: the injected
    /// "browser" reads the authorize URL and calls the loopback callback
    /// like OpenAI's redirect would.
    #[test]
    fn full_login_registers_validates_and_persists() {
        let nonce_seen: Arc<Mutex<String>> = Arc::default();
        let nonce_for_token = nonce_seen.clone();
        let server = auth_server(move |req| {
            let form = req.form();
            assert_eq!(form["grant_type"], "authorization_code");
            assert_eq!(form["client_id"], ISSUED, "exchange must use the issued client, never dynamic_agent_client");
            assert_eq!(form["code"], "code-1");
            assert_eq!(form["resource"], "https://api.openai.com/v1");
            assert!(form["redirect_uri"].starts_with("http://127.0.0.1:"));
            assert_eq!(form["code_verifier"].len(), 43);
            let id = signed_id_token(&nonce_for_token.lock().unwrap(), "sub-1");
            MockResponse::json(200, token_body("AT-1", "RT-1", "chatgpt.tokens.use.direct email offline_access openid profile resource.invoke", Some(id)))
        });
        let dir = tempfile::tempdir().unwrap();
        let nonce_sink = nonce_seen.clone();
        let opener: BrowserOpener = Box::new(move |url| {
            let q: HashMap<String, String> =
                url::form_urlencoded::parse(url.split_once('?').unwrap().1.as_bytes()).into_owned().collect();
            assert_eq!(q["client_id"], "dynamic_agent_client");
            assert_eq!(q["agent_name_hint"], "Alfred");
            assert!(q["ext_agent_host_id"].starts_with("urn:uuid:"));
            *nonce_sink.lock().unwrap() = q["nonce"].clone();
            let callback = format!(
                "{}?code=code-1&state={}&client_id={ISSUED}&scope=openid",
                q["redirect_uri"], q["state"]
            );
            std::thread::spawn(move || {
                let _ = crate::net::agent().get(&callback).call();
            });
            Ok(())
        });
        let session = session_with(&server, dir.path(), opener);
        let status = session.login().unwrap();
        assert_eq!(status["state"], "connected");
        assert_eq!(status["email"], "user@example.com");
        let reg = session.store.load_registration().unwrap().unwrap();
        assert_eq!(reg.client_id.as_deref(), Some(ISSUED));
        assert_eq!(reg.subject.as_deref(), Some("sub-1"));
        assert!(reg.active);
        assert_eq!(session.bearer().unwrap(), "AT-1");
    }

    #[test]
    fn missing_plan_grant_keeps_sign_in_but_blocks_inference() {
        let server = auth_server(|_| MockResponse::json(500, json!({})));
        let dir = tempfile::tempdir().unwrap();
        let session = session_with(&server, dir.path(), no_browser());
        seed(&session, now_ms() + 3_600_000, &["openid", "offline_access"]);
        assert_eq!(session.status()["state"], "plan_usage_disabled");
        let err = session.bearer().unwrap_err().to_string();
        assert!(err.starts_with("chatgpt_plan_usage_disabled:"), "{err}");
    }

    #[test]
    fn near_expiry_refreshes_and_rotates_the_refresh_token() {
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        let server = auth_server(move |req| {
            c.fetch_add(1, Ordering::SeqCst);
            let form = req.form();
            assert_eq!(form["grant_type"], "refresh_token");
            assert_eq!(form["client_id"], ISSUED);
            assert_eq!(form["refresh_token"], "RT-1");
            assert_eq!(form["resource"], "https://api.openai.com/v1");
            assert!(!form.contains_key("scope"), "refresh must omit scope to retain the grant");
            MockResponse::json(200, json!({"access_token": "AT-2", "refresh_token": "RT-2", "expires_in": 3600}))
        });
        let dir = tempfile::tempdir().unwrap();
        let session = session_with(&server, dir.path(), no_browser());
        seed(&session, now_ms() + 60_000, PLAN);
        assert_eq!(session.bearer().unwrap(), "AT-2");
        assert_eq!(session.bearer().unwrap(), "AT-2", "fresh token is reused, no second refresh");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // Rotated token set persisted together (scopes kept from before).
        let stored = session.store.load_tokens().unwrap().unwrap();
        assert_eq!(stored.refresh_token, "RT-2");
        assert_eq!(stored.access_token, "AT-2");
        assert!(stored.plan_usage_granted());
    }

    #[test]
    fn unauthorized_refreshes_once_even_with_concurrent_callers() {
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        let server = auth_server(move |_| {
            c.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(50));
            MockResponse::json(200, json!({"access_token": "AT-2", "refresh_token": "RT-2", "expires_in": 3600}))
        });
        let dir = tempfile::tempdir().unwrap();
        let session = Arc::new(session_with(&server, dir.path(), no_browser()));
        seed(&session, now_ms() + 3_600_000, PLAN);
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let s = session.clone();
                std::thread::spawn(move || s.bearer_after_unauthorized("AT-1").unwrap())
            })
            .collect();
        for h in handles {
            assert_eq!(h.join().unwrap(), "AT-2");
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1, "a rotating refresh token must be used exactly once");
    }

    #[test]
    fn unusable_refresh_token_clears_tokens_and_requires_reauth() {
        let server = auth_server(|_| MockResponse::json(400, json!({"error": "refresh_token_reused"})));
        let dir = tempfile::tempdir().unwrap();
        let session = session_with(&server, dir.path(), no_browser());
        seed(&session, now_ms() - 1, PLAN);
        let err = session.bearer().unwrap_err().to_string();
        assert!(err.starts_with("chatgpt_reauth_required:"), "{err}");
        assert_eq!(session.store.load_tokens().unwrap(), None);
        assert_eq!(session.status()["state"], "reauth_required");
        // Still selected: the native backend must NOT silently fall back to the API key.
        assert!(session.is_selected().unwrap());
    }

    #[test]
    fn transient_refresh_failure_keeps_credentials() {
        let server = auth_server(|_| MockResponse::json(503, json!({"error": "temporarily_unavailable"})));
        let dir = tempfile::tempdir().unwrap();
        let session = session_with(&server, dir.path(), no_browser());
        seed(&session, now_ms() - 1, PLAN);
        let err = session.bearer().unwrap_err().to_string();
        assert!(err.starts_with("chatgpt_refresh_unavailable:"), "{err}");
        assert!(session.store.load_tokens().unwrap().is_some());
    }

    #[test]
    fn invalid_client_resets_the_registration_but_keeps_the_host_id() {
        let server = auth_server(|_| MockResponse::json(401, json!({"error": "invalid_client"})));
        let dir = tempfile::tempdir().unwrap();
        let session = session_with(&server, dir.path(), no_browser());
        seed(&session, now_ms() - 1, PLAN);
        assert!(session.bearer().unwrap_err().to_string().starts_with("chatgpt_reauth_required:"));
        let reg = session.store.load_registration().unwrap().unwrap();
        assert_eq!(reg.ext_agent_host_id, "urn:uuid:host");
        assert_eq!(reg.client_id, None);
    }

    #[test]
    fn logout_revokes_then_clears_tokens_and_keeps_registration() {
        let server = auth_server(|_| MockResponse::json(500, json!({})));
        let dir = tempfile::tempdir().unwrap();
        let session = session_with(&server, dir.path(), no_browser());
        seed(&session, now_ms() + 3_600_000, PLAN);
        let status = session.logout().unwrap();
        assert_eq!(status["state"], "signed_out");
        assert_eq!(status["remote_revocation_confirmed"], true);
        let revoke = server
            .requests()
            .into_iter()
            .find(|r| r.path() == "/api/accounts/oauth/revoke")
            .expect("revocation request");
        let form = revoke.form();
        assert_eq!(form["token"], "RT-1");
        assert_eq!(form["token_type_hint"], "refresh_token");
        assert_eq!(form["client_id"], ISSUED);
        assert_eq!(session.store.load_tokens().unwrap(), None);
        let reg = session.store.load_registration().unwrap().unwrap();
        assert_eq!(reg.client_id.as_deref(), Some(ISSUED));
        assert!(!reg.active);
        assert!(session.bearer().unwrap_err().to_string().starts_with("chatgpt_not_signed_in:"));
    }

    #[test]
    fn status_reports_signed_out_without_any_record() {
        let server = auth_server(|_| MockResponse::json(500, json!({})));
        let dir = tempfile::tempdir().unwrap();
        let session = session_with(&server, dir.path(), no_browser());
        let status = session.status();
        assert_eq!(status["state"], "signed_out");
        assert_eq!(status["connected"], false);
        assert!(server.requests().is_empty(), "status must never touch the network");
    }

    #[test]
    fn finish_authorization_rejects_wrong_nonce_and_declined_consent() {
        let server = auth_server(|_| {
            MockResponse::json(200, token_body("AT", "RT", PLAN.join(" ").as_str(), Some(signed_id_token("other-nonce", "sub-1"))))
        });
        let dir = tempfile::tempdir().unwrap();
        let session = session_with(&server, dir.path(), no_browser());
        let reg = session.store.ensure_registration().unwrap();
        let pending = PendingAuthorization::new(oauth::redirect_uri_for_port(1), None).unwrap();
        let mut params: HashMap<String, String> = HashMap::new();
        params.insert("state".into(), pending.state.clone());
        params.insert("code".into(), "c".into());
        params.insert("client_id".into(), ISSUED.into());
        let err = session.finish_authorization(reg.clone(), &pending, &params).unwrap_err().to_string();
        assert!(err.contains("nonce mismatch"), "{err}");
        assert_eq!(session.store.load_tokens().unwrap(), None, "nothing persisted on a failed validation");

        let mut declined: HashMap<String, String> = HashMap::new();
        declined.insert("state".into(), pending.state.clone());
        declined.insert("error".into(), "access_denied".into());
        let err = session.finish_authorization(reg, &pending, &declined).unwrap_err().to_string();
        assert!(err.starts_with("chatgpt_consent_declined:"), "{err}");
    }
}
