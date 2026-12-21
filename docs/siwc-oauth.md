# Sign in with ChatGPT (SIWC) — native backend runbook

Status: implemented 2026-12-21, not released, not yet validated live. OpenAI source of truth: https://developers.openai.com/siwc/llms-full.txt (open-source "ChatGPT plan usage" flow).

## What it is
Alfred's own OAuth client for the `native` LLM backend. Inference draws on the user's ChatGPT plan (Plus/Pro) as **Alfred's own app** (ChatGPT Settings → Usage → App limits) instead of the Codex CLI login. The `codex` mode is untouched (`native-oauth` was removed 2026-12-21; a persisted value migrates to `codex`).

Auth source rule (`openai_client::resolve_native_auth`): ChatGPT while `registration.active` (set by a successful sign-in, cleared only by an explicit sign-out), else the API key. A ChatGPT failure (expired session, plan usage declined, usage limit) is an error — **never a silent switch to the API key** (docs: "OpenAI does not silently switch the request to another billing path").

## Code map (`src-tauri/src/`)
| File | Role |
|---|---|
| `siwc/oauth.rs` | PKCE S256, state, nonce, `urn:uuid` host ID, authorize URL, callback validation, token exchange / refresh / revoke, token-endpoint error classes |
| `siwc/id_token.rs` | RS256 JWKS verification (`ring`) + iss / aud / exp / iat / nonce / sub |
| `siwc/store.rs` | `registration.json` + encrypted `tokens.bin`, keychain key (`keyring`) |
| `siwc/loopback.rs` | `127.0.0.1:<random>/auth/callback` listener + French result page |
| `siwc/mod.rs` | `Session`: login / status / bearer / 401 refresh / logout; `session()` global |
| `openai_client.rs` | `BearerSource` (API key / ChatGPT), SIWC request body, stateless tool loop, error mapping, `/v1/models` catalog |
| `command_handlers.rs` + `main.rs` | `chatgpt_auth_status_local`, `chatgpt_login_local`, `chatgpt_logout_local` (bridge actions `chatgpt:auth-status-local` / `chatgpt:login-local` / `chatgpt:logout-local`) |
| `test_http.rs` (tests only) | scripted 127.0.0.1 HTTP server: mock auth server, recorded SSE |
| `../src/desktop-shell/chatgpt-auth-view.js` | pure view-model + French copy, used by `app.js` (Settings → Connexion à OpenAI) and `app-bootstrap.js` (splash) |
| `../src/desktop-shell/llm-connection.js` | « Connexion à OpenAI » choice: derive / plan / apply over `llm_backend`, codex credential, SIWC, `openai_api_key` |

## Flow
1. `ensure_registration()` creates and persists `ext_agent_host_id = urn:uuid:<v4>` before the first sign-in.
2. Bind `127.0.0.1:0`; redirect `http://127.0.0.1:<port>/auth/callback` (never `localhost`).
3. Authorize URL `https://auth.openai.com/api/accounts/authorize`: first time `client_id=dynamic_agent_client` + `agent_name_hint=Alfred`; afterwards the saved issued `oaiapp_…` client + `login_hint` (saved email) + `id_token_hint` (retained ID token, while signed in). Always `ext_agent_host_id`, `response_type=code`, scopes `openid profile email offline_access resource.invoke chatgpt.tokens.use.direct`, `resource=https://api.openai.com/v1`, fresh `state` / `nonce` / PKCE. `prompt=consent` only when the stored grant lacks `chatgpt.tokens.use.direct` (user re-enabling plan use). The URL is never logged.
4. Browser opened with `command_handlers::open_external_url`. Wait ≤ 5 min; a newer sign-in attempt cancels the older one.
5. Callback: state first (constant-time), then `error` (`access_denied` → `chatgpt_consent_declined`), then `code` + client ID (registration requires an issued `client_id` ≠ `dynamic_agent_client`; re-auth rejects a different one).
6. Code exchange at `/api/accounts/oauth/token` with the issued client, verifier, same redirect URI and resource. No client secret.
7. ID token: JWKS from `https://auth.openai.com/.well-known/jwks.json`, RS256, `iss=https://auth.openai.com`, `aud` = issued client, `exp`/`iat` ±5 s, nonce, `sub`. A returning registration must keep the same `sub` (`chatgpt_account_mismatch`).
8. `chatgpt.tokens.use.direct` absent from the granted scopes → signed in but `plan_usage_disabled` (no inference; UI offers to authorize or to sign out and use the API key).
9. Persist tokens (encrypted) + registration (`client_id`, `subject`, `email`, `active=true`); reset the model catalog and unusable-model set; the browser gets the success page.

## Storage
`<data dir>/chatgpt-auth/` (`data dir` = parent of `runtime-settings.json`):
- `registration.json` — not secret (host ID, issued client ID, subject, email, `active`). Survives sign-out.
- `tokens.bin` — `ALFSIWC1 | nonce | AES-256-GCM(JSON{access_token, refresh_token, id_token, expires_at_ms, earliest_refresh_at_ms, scopes, saved_at})`, written atomically, `0600` on Unix.
- Encryption key: 32 random bytes in the OS credential store, service `alfred-desktop`, account `chatgpt-credentials-key` (Windows Credential Manager / macOS Keychain / Linux kernel keyutils — the latter does not survive a reboot; Linux is dev-only).
- Why not everything in the keychain: Windows Credential Manager caps a secret at 2560 bytes and three JWTs exceed it.
- Secrets never go to `runtime-settings.json` (the pre-existing `openai_api_key` still does — out of scope).
- Lost key / tampered file → `chatgpt_credentials_unreadable` → status `reauth_required`.

## Refresh
- Proactive when the access token expires within 5 min, and not before `earliest_refresh_at` unless already expired. Form: `grant_type=refresh_token`, issued `client_id`, `refresh_token`, `resource`; `scope` omitted.
- After a 401: `bearer_after_unauthorized(stale)` refreshes once; concurrent callers reuse the new token (the token mutex serialises refreshes — the refresh token rotates).
- The rotated set (access, refresh, expiry, scopes) replaces the file atomically; a refresh response missing `refresh_token` / `scope` / `id_token` keeps the previous value.
- `invalid_grant` / `invalid_refresh_token` / `token_expired` / `refresh_token_expired` / `refresh_token_invalidated` / `refresh_token_reused` → tokens cleared, `chatgpt_reauth_required` (registration stays selected: no API-key fallback). `invalid_client` → issued client forgotten (host ID kept), the next sign-in re-registers. 5xx / network → `chatgpt_refresh_unavailable`, credentials kept.

## Sign-out
`revocation_endpoint` from `/.well-known/openid-configuration`, form `token=<refresh>`, `token_type_hint=refresh_token`, `client_id`; 3 attempts with backoff on transient failures; tokens cleared locally whatever happens; `remote_revocation_confirmed:false` → the UI tells the user to remove Alfred in ChatGPT settings. Registration kept (`active=false`).

## Requests under ChatGPT (`openai_client`)
- Always `https://api.openai.com/v1` (a custom `openai_api_base` never receives the OAuth token).
- Body: `model`, `input`, `tools`, `stream:true`, `store:false`, `reasoning` (o-series only, as before), `include:["reasoning.encrypted_content"]` for reasoning-capable models. Never `temperature`, `max_output_tokens`, `metadata`, `previous_response_id`, nor any other field of the docs' unsupported list (pinned by `chatgpt_body_is_store_false_stream_true_without_rejected_fields`).
- Tool loop: the whole conversation is resent every round (prompt + every output item with its `id` stripped + every `function_call_output`).
- Success only on `response.completed`; `response.failed` / `error` / `response.incomplete` events are errors (also on the API-key path, where they used to be swallowed as an empty success).
- Web search: `web_search_preview` kept; if the route rejects it (400 mentioning web search), the round is retried once without it, the debug log says so, and it stays off for the session (reset on account change).
- Model catalog: `GET /v1/models` → `{models:[{slug, display_name, visibility}]}`, only `visibility:"list"`, ranked by `llm_models::order_candidates`; `ALFRED_MODEL` / `openai_model` overrides only if listed (the `openai_model` default `gpt-4.1` is an API model). Listing failure is an error (no `gpt-5` last resort under ChatGPT).
- API-key request body is unchanged (temperature 0.3 for non-reasoning models, `previous_response_id` chaining).

## Error mapping
| Provider answer | Alfred code | Behaviour |
|---|---|---|
| 401 (any) / `subscription_sharing_invalid_user` | then `chatgpt_reauth_required` | refresh once, retry; second 401 is run-fatal |
| 403 `subscription_sharing_user_not_eligible` | `chatgpt_access_denied:not_eligible` | run-fatal |
| 403 `subscription_sharing_route_not_supported` | `chatgpt_access_denied:route_not_supported` | run-fatal |
| 403 `chatpass_v2_*` | `chatgpt_access_denied:<code>` | run-fatal |
| 403 other (region, `{"detail":…}`) | `chatgpt_access_denied:policy` | run-fatal |
| 429 `subscription_sharing_usage_limit_exceeded` (HTTP or `response.failed`) | `chatgpt_usage_limit` | run-fatal, NOT retried, hint links https://chatgpt.com/settings/usage; recorded as the « Limite d'usage atteinte » state with the reset from `x-codex-*-reset-at` / body `resets_at` / `retry-after` (see `docs/llm-usage-limit.md`) |
| 429 other, 5xx, `*_usage_unavailable`, `*_user_unavailable` | — | existing bounded retry (4 attempts) |
| 400 `subscription_sharing_unsupported_capability`, param `model` | `chatgpt_unsupported_capability:model_not_found` | model marked unusable, next candidate |
| 400 other unsupported capability | `chatgpt_unsupported_capability:<param>` | request-fatal |
| no session / declined grant | `chatgpt_not_signed_in` / `chatgpt_plan_usage_disabled` | run-fatal |

Run-error hints (French): `src/shared/run-operations-controller.js` `ERROR_HINTS`; retry classes: `llm_models::classify_llm_error`.

## UI
- « Connexion à OpenAI » (Settings card, splash selector, onboarding chat wording, account row / pill / popover — `llm-connection.js`):
  - **Moteur Codex (recommandé)**: « Abonnement ChatGPT » (`codex login`) or « Clé API OpenAI » (`codex login --with-api-key`, billed per use on an OpenAI developer account).
  - **Bêta — moteur d'analyse natif d'Alfred** (collapsed): « Abonnement ChatGPT (connexion Alfred) » = this SIWC flow (status, Se connecter / Se reconnecter / Autoriser l'usage de ton forfait ChatGPT, Se déconnecter, Gérer l'usage) or « Clé API OpenAI ».
  - Choosing the native API key while ChatGPT is selected signs out of ChatGPT first (explicit switch). A failed credential step leaves `llm_backend` untouched.
- Run narration uses SIWC directly (light `luna` model, no tool) whenever SIWC is connected, whatever the analysis backend.
- Native account pill / Run gating: ChatGPT connected when selected, else API key saved — local facts only (the codex probe and the codex "OAuth proposal" banner are skipped for ChatGPT users).
- Not done yet: first-sign-in "You're using your ChatGPT plan" modal, "Using ChatGPT plan" badge near model selection, onboarding chat-wizard intent, multi-account picker.

## Manual test checklist
Steps 1–8 make no `/v1/responses` call.
1. `npm run dev`. Settings → Connexion à OpenAI → Bêta → « Abonnement ChatGPT (connexion Alfred) » → the block shows "Non connecté à ChatGPT".
2. Click "Se connecter avec ChatGPT": the system browser opens on `auth.openai.com`; the consent screen proposes the agent name "Alfred" and asks for ChatGPT plan usage. Approve.
3. The browser shows "Connexion réussie"; Alfred shows "Connecté avec ChatGPT (<email>)". Debug log: `siwc: signed in, plan usage granted`, no URL and no token.
4. Files: `<data dir>/chatgpt-auth/registration.json` has `client_id` `oaiapp_…`, `ext_agent_host_id` `urn:uuid:…`, `active:true`; `tokens.bin` is binary (no `eyJ` visible). Windows: Credential Manager → Windows Credentials → Generic Credentials has an entry for `chatgpt-credentials-key` / `alfred-desktop` (keyring names it `chatgpt-credentials-key.alfred-desktop`).
5. https://chatgpt.com/settings/usage → App limits lists Alfred.
6. "Gérer l'usage" opens that page.
7. Quit and relaunch: the splash passes ("Vérification de ta connexion ChatGPT…") without a browser.
8. Sign out: toast "Déconnecté de ChatGPT…"; `tokens.bin` gone, `registration.json` keeps `client_id` with `active:false`. Sign in again: no registration screen, same `client_id`.
9. (Spends plan quota — only when you decide.) One small CSV analysis in native mode; debug log `openai_client: responses api, auth=chatgpt model=…` and `models listed (chatgpt)`; report structure identical to an API-key run. A `rejected the web search tool` line means web search is not allowed for this account/model (degraded, run continues).
10. Error paths: decline consent → "Tu as refusé l'autorisation…"; disconnect Alfred in ChatGPT settings then run → `chatgpt_reauth_required` hint; Alfred weekly limit 10 % exhausted → `chatgpt_usage_limit` hint with the usage link.

## Open questions (verify live)
- `earliest_refresh_at` format undocumented (Unix seconds, ms or RFC 3339 all accepted).
- Whether plain top-level `function` tools are accepted (docs: "Group function/custom tools in namespaces or supply them through `additional_tools`"); Codex app-server sends them top-level, so kept.
- Whether `web_search_preview` (vs `web_search`) is accepted; degradation covers a refusal.
- Echoed output items: `id` stripped (Codex behaviour on this route), reasoning resent with `encrypted_content`.
- Token response without `scope` → the callback `scope` is used.
- `invalid_client` on refresh → re-registration (docs only say "fix the client configuration").
- Eligibility of Alfred for the open-source path not formally confirmed by OpenAI.
