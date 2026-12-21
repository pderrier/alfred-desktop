# ChatGPT plan usage limit (« Limite d'usage atteinte »)

Status: implemented 2026-12-21 (branch `fix/codex-usage-limit-state`), not released.

## Rule

A ChatGPT plan whose usage limit is reached is **connected but limited** — never "non connecté", never red, and billing **never** moves to the API key on its own. The user may bill **one analysis** to the saved API key by choosing it explicitly.

## Reading the state (no model call)

`llm_usage_status_local(engine?)` → `llm_usage::status` → `{ state, engine, credential, resets_at_ms, reason }`
(`state`: `ok` | `limited` | `signed_out` | `unavailable`; `credential`: `chatgpt` | `apikey` | `none`; `reason` for `unavailable`: `network` | `no_binary` | `error`).

| Engine / credential | Source |
|---|---|
| codex + ChatGPT login | `codex::read_usage`: a short-lived `codex app-server` (no MCP, `ACCOUNT_PROFILE`, never a pool slot, 25 s budget, response bodies not logged) → `initialize` → `account/rateLimits/read {excludeResetCreditDetails:true}` → `llm_usage::usage_from_rate_limits` |
| codex + API key (`auth.json` apikey) | `ok` (no plan limit), no spawn |
| codex, no `auth.json` credential | `signed_out` |
| native + Sign in with ChatGPT | last `chatgpt_usage_limit` refusal recorded by `openai_client::note_usage_limit` (cleared by a successful ChatGPT call or when its known reset passes) |
| native + API key | `ok` |

`usage_from_rate_limits` (codex ≥ 0.179 `GetAccountRateLimitsResponse`): limited when `ordinaryUsageAllowed == false` (when `null`: `rateLimitReachedType` set, `spendControlReached`, or a window at 100 %), unless purchased Codex credits (`credits.hasCredits` / `unlimited`) keep usage going; reset = latest `resetsAt` (epoch s) among exhausted windows, else `rateLimitUpsell.reset_at`.

Real shape observed 2026-12-21 on a Plus account at its limit (identifiers omitted): `ordinaryUsageAllowed:false`, `rateLimits.limitId:"codex"`, `primary {usedPercent:100, windowDurationMins:300, resetsAt}`, `secondary {usedPercent:32, windowDurationMins:10080, resetsAt}`, `credits {hasCredits:false, unlimited:false}`, `planType:"plus"`, `rateLimitReachedType:"rate_limit_reached"`, `rateLimitResetCredits {availableCount:0}`, `rateLimitUpsell {banner_type:"plus_rate_limit_reached", reset_at}`. On an API-key `auth.json` the RPC answers `-32600 "chatgpt authentication required to read rate limits"` (hence the local `auth.json` check first).

Mid-run refusals: codex `codexErrorInfo: "usageLimitExceeded"` → `codex_usage_limit:` (run-fatal, `llm_models::classify_llm_error`); native 429 `subscription_sharing_usage_limit_exceeded` → `chatgpt_usage_limit:` (run-fatal). The wizard's run-failure hook re-reads the usage at once (`isUsageLimitError`).

## UI (`llm-usage-view.js`, pure)

- `describeUsage(status)` → label « Limite d'usage atteinte · de retour vers HH:MM » (local time; « demain vers », « le JJ/MM vers » for later days; no clause when unknown).
- Splash OpenAI row (`#splash-row-openai.is-limited`, `--splash-warn`), account pill `tone-limited`, popover `is-limited`, Settings `status-limited` — all amber; the connection label stays « connecté ». One warning toast at startup.
- « Lancer une analyse » stays enabled (tooltip gives the reason). `openRunWizard` → `decideRunStart`: while limited, `app-usage-limit-modal.js` explains and offers « Utiliser ma clé API pour cette analyse (facturé à l'usage) » (key saved) or « Ajouter une clé API dans les réglages » (opens Settings). Past runs, synthesis, orders and line detail stay usable.
- Re-read: at most once a minute on account refreshes; timer just after the known reset (+30 s, capped 1 h; 15 min when unknown).

## One analysis on the API key (`llm_usage::ApiKeyRunScope`)

Run option `llm_credential: "api_key"` (set by the wizard only after the modal choice; reset on every wizard opening). `analysis_ops::start_analysis` begins the scope before the run exists and the worker thread drops it after the terminal state (success, failure, Stop, panic unwind).

- codex: `codex::prepare_api_key_home` logs an Alfred-owned `CODEX_HOME` (`<data dir>/codex-apikey-home`) in with `codex login --with-api-key`, restarts the pool; analysis / narration / synthesis app-servers (`SpawnProfile.run_credential`) spawn with that `CODEX_HOME`; `release_api_key_home` restarts the pool and deletes the key copy. `codex_auth_kind()` reports `codex-apikey` for token telemetry.
- native: `openai_client::resolve_native_auth` returns the API key while the scope is active.
- The user's `~/.codex/auth.json` is never touched; nothing persists (a restart ends the scope).

## Removed (2026-12-21)

`probe_codex_quota_local` (1-token `codex exec` on every launch), the automatic `codex-swap-to-apikey` / `codex-reveal-key-input` / `codex-restore-oauth` policy (`decideFallback`), settings `codex_auth_auto_fallback` and `codex_auth_oauth_retry_after_ms`. `runtime_settings::migrate_removed_settings` drops them; a marker at `1` (an automatic swap, never the user's choice) restores the ChatGPT login once in the background (`codex::swap_to_oauth`, local `model/list` check, rolled back if refused). The manual « Moteur Codex · Abonnement ChatGPT / Clé API OpenAI » choice (Settings, `llm-connection.js`, `swap_codex_to_apikey_local` / `swap_codex_to_oauth_local`) and the non-blocking OAuth proposal banner (`oauth-proposal-policy.js`) are unchanged.
