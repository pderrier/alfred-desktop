# Synthesis coherence — finalize commit, decision context, canonical signals, strategy

Source incident: run `01a2b270f2fd` (codex, 36 lines, v0.5.2). The global
synthesis was overwritten by a fallback, said it had "neither signals nor
operations", proposed only sales (one contradicting the investor's "keep small
lines" rule), never allocated the monthly envelope, and « Ce qui a bougé »
reported 6 fake "upgrades".

## 1. Synthesis commit — the desktop process is the run-state's single writer

**Root cause.** In codex mode the MCP tools run in a subprocess. `finalize_report`
used to compose and write the completed report there, while the desktop process
still held the run in its `RunStateCache` (`running`, stage `llm_generating`).
After the turn, `merge_mcp_results` patched the validated synthesis into that
stale entry and `flush_now` wrote it over the completed file (the relay's
`synthesis_progress` writes made the 2 s background flush do the same). The
on-disk check then read `running` → "finalize_report not called" → fallback that
re-composed the report from auto-derived actions.

**Fix.** `finalize_report` no longer writes the run file: it appends a
`{"type":"finalize","draft":…}` sidecar entry (requires a validated synthesis).
After the turn the desktop calls `native_mcp_analysis::commit_synthesis_report`:
merge sidecar → `evict` → `persist_retry_global_synthesis(draft)` →
`run_state::emit_run_stage("completed")` (run-progress chokepoint). Native
dispatches the same tool in-process and commits through the same function
(parity). Detection = "a finalize entry was merged", not a clobberable status.

**Fallback is visible.** No finalize (codex turn ended early, native retries
exhausted) → `compose_degraded_synthesis`: uses the validated synthesis if any,
else a JSON in the model's text, else an explicit "Synthese globale non
finalisee" placeholder; `llm_utilise = codex-mcp-partial`; run forced
`completed_degraded` with `degraded_reason = synthesis_not_finalized` (UI:
« Partial analysis » / « incomplète » + retry synthesis).

**Actions.** `validate_synthesis` runs the report's own
`report::validate_immediate_actions` (after `normalize_actions_order_type`), so
the model sees `price_limit_forbidden_for_market` etc. before finalizing.
P2-7 backfill never adds a `limit_price` to an explicit MARKET order (the
rationale price only feeds the amount estimate). Auto-derived actions
(`enrich_actions_from_recommendations`) are built by `action_from_recommendation`
(backfill + order type follows the price → LIMIT when a limit price exists) and
only fill free slots up to `MAX_IMMEDIATE_ACTIONS` (5).

### 1b. Coverage and sector in the MCP child (same root)

The codex `--mcp-server` child is long-lived (pooled app-servers) and its
`run_state_cache` copy of the run predates every merge the desktop does.
- `check_coverage` read that copy → lines already merged looked missing and
  line batches re-analysed them (run 01a2b270f2fd: 48 analyses for 36 lines).
  It now uses `mcp_server::load_authoritative_run_state` (run file +
  `.merging` + live sidecar via `run_state::overlay_mcp_results`). The batch
  prompt forbids `check_coverage`/synthesis tools; the tool description says
  "synthesis only".
- `get_line_data` patched the sector (P1-57) into that copy, dirtying it, so
  the child's background flush wrote the whole stale run over the desktop's
  file. The sector now rides the sidecar (`{"type":"sector"}`), applied by
  `merge_mcp_results` and `overlay_mcp_results` (`run_state::apply_sector_result`).
  The child no longer writes the run file at all — pinned by
  `mcp_server::tests::mcp_child_tools_never_write_the_run_file` (every
  exposed tool called through the child's JSON-RPC entry point, cache
  flushed, run file byte-identical, sidecar populated).
- Still reading the child cache (stale-but-read-only): `get_run_context`,
  `get_line_data`, `validate_recommendation` (line_done counter, guidelines).

### 1c. Native synthesis never panics

v0.5.2 `run_native_synthesis` `continue`d on an empty `synthese_marche` even on
the last attempt, falling into `unreachable!` (app panic). The loop now always
exits explicitly: validated → commit; retries exhausted (empty or invalid) →
`compose_degraded_synthesis`. The LLM call is injected
(`run_native_synthesis_with`) so tests drive the loop without a model.

## 2. Decision context (synthesis input) — `strategy_context.rs`

`build_synthesis_decision_context(run_state)` is injected verbatim in BOTH the
codex synthesis prompt and the native report prompt (before: codex got no
per-line signal at all, native a flat list without weights):

- portfolio value / P&L / cash (`render_cash_for_prompt`)
- investor strategy (`agent_guidelines`, verbatim)
- held lines sorted by weight: `ticker | poids | signal | conviction | attractivite | PV | niveau cle | (strategie: derogation)`
- watchlist verdicts with attractiveness
- last 10 operations of the account (fees excluded)

followed by `SYNTHESIS_DECISION_RULES` (strategy first, allocate the envelope,
weight by size × conviction, never claim data is missing) and
`ALLOCATION_SCHEMA`.

## 3. Canonical signals

`llm_prompts.rs`: `signal_key`, `canonical_line_signal(raw, is_watchlist)`
(case/accents, cross-kind watch word SURVEILLER↔SURVEILLANCE, held verbs
ALLEGER/VENDRE/RENFORCER/ACHETER), `canonicalize_recommendation_signal`
(called in `validate_recommendation` before validation), `signal_stance`
(1 exit … 7 strong buy) and `signal_change_direction`.
`command_handlers::run_diff_from_line_memory` compares by stance (legacy
`SURVEILLANCE` → `SURVEILLER` is no change) and emits `direction`; the UI
(`run-diff-view.js`) reads it — it used to compare strings lexicographically.
Contract fixture shared by Rust and JS: `test/fixtures/signal-vocabulary-contract.json`.

## 4. Strategy coherence (lot A)

- **A1** `get_line_data` returns additive `portfolio_context` (strategy verbatim,
  cash, line weight) — codex reads it, native renders it
  (`render_line_portfolio_context`). Line output gains additive
  `attractivite_nouvel_euro` (0-100) + `attractivite_raison`; out of range = hard
  issue, missing = warning.
- **A2** synthesis ranks candidates (positions + watchlist with a buy-allowing
  signal) and fills `allocation_enveloppe {enveloppe_eur, lignes[{ticker,
  montant_eur, limit_price}], justification_cash}`; `validate_synthesis`
  enforces it when cash is known and > 0 (`envelope_allocation_issues`): targets
  must have a buy-allowing signal, amounts + limit prices, ≥ 90 % of the
  envelope allocated or a ≥ 40-char cash justification. Persisted in
  `composed_payload.allocation_enveloppe` (additive).
  **Envelope cap** — one sentence (`ENVELOPE_CAP_RULE`, `concat!`-ed into rule
  2 and `ALLOCATION_SCHEMA`): the envelope is capped by the cash available
  now; the monthly deposit is invested once it lands as cash. An envelope
  above cash gets `allocation_enveloppe_exceeds_cash: enveloppe_eur X >
  liquidites disponibles Y — plafonne enveloppe_eur a Y (…)`; a sum above
  cash `allocation_exceeds_cash: …`. **Target matching** — an allocation line
  (`ticker` and/or `line_id`) matches its recommendation by any identity:
  ticker (any case), line id, canonical symbol
  (`canonical_line_memory_key` of the run's `resolved_symbol`), ISIN.
- **A3** guidelines are never keyword-parsed. A VENTE/ALLEGEMENT on a run with
  guidelines must carry the model's `strategie_conformite` (`conforme` |
  `derogation` + `strategie_justification` ≥ 30 chars), else hard issue
  (`strategie_conformite_missing` / `strategie_derogation_unjustified`).
  Deterministic small-line protection would need a structured preference
  (proposed: `small_line_keep_threshold_eur`, user-preferences schema) — not
  implemented.
- **A4** `CONVICTION_RUBRIC` (forte / moderee / faible criteria) in every line
  builder (codex batch, native, line analysis, repair).

Parity pins: `line_builders_carry_strategy_rules`,
`synthesis_prompts_share_the_decision_context_and_rules`.
