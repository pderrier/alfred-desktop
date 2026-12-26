# Line provenance and the data-loading gate

Code: `src-tauri/src/line_provenance.rs` (sidecar + fold), `mcp_server.rs`
(`tool_get_line_data`, `tool_validate_recommendation`, `reject_unloaded_line`),
`services/native_mcp_analysis.rs` (`build_batch_prompt`, `load_native_line_data`,
`run_native_line_analysis`), `mcp_progress_relay.rs`.

## Contract

A line recommendation is **only stored for a line whose data the model received in
this run** through `get_line_data`. Same rule in every LLM mode (codex, native).

- `tool_get_line_data` is the single funnel that hands a line's data to the model
  (codex: MCP tool call by the agent; native: `load_native_line_data` →
  `dispatch_tool_direct` before the per-line prompt). It appends `{"kind":"received"}`
  to `runtime-state/<run>_line_provenance.jsonl`.
- `tool_validate_recommendation` folds that sidecar for the recommendation's line
  (`line_provenance::line`; ticker = `line_id` suffix via `recommendation_ticker`)
  **first**. `context_loaded == false` → refusal `issues: ["line_data_not_loaded"]`
  with `required_action` naming the exact `get_line_data(run_id=…, line_id=…)` call.
  The model self-corrects in the same turn.
- The refusal has its own retry budget (`bump_validation_attempt`, kind-scoped;
  quality issues keep theirs) and is **never waived**: after `MAX_VALIDATION_RETRIES`
  (2) refusals the response carries `final: true` and a `line_progress` event
  `status: failed`, `error: "line_data_not_loaded: …"` is written; the progress relay
  turns it into a failed line status carrying the error (visible). The coverage
  reprise (`reanalyze_missing_lines`, 2 sweeps) may re-dispatch the line; if it is
  still uncovered the run ends `completed_degraded`.
- Loading the data later heals the line (the gate reads the fact, not the counter).
- `tool_get_line_data` refuses a call without `line_id` (`missing_line_id: …`) and a
  line the run knows nothing about (no row AND no market entry → `unknown_line_id: …`),
  listing the run's line ids. A watchlist row lost to a flush race still has its
  market entry and is served.
- Native: a `get_line_data` error fails the line before any LLM call
  (`line_data_unavailable:…`); a validation that does not store (data refusal, or the
  force-store after retries) fails the line (`recommendation_not_stored:…`) instead of
  returning Ok.

## Root cause (codex run, v0.5.1, 2026-12-26)

The codex batch prompt documented `get_line_data(run_id=…, ticker="TICKER")`, but the
tool schema requires `line_id`. The run's progress sidecar shows every batch's first
5 calls as `loading context…` with an **empty ticker**: the tool ran with
`line_id=""`, returned an empty payload without error and recorded nothing. Two
batches retried with `line_id`; the third (5 lines) web-searched each company instead,
and `validate_recommendation` accepted the 5 recommendations → their provenance folded
to all-absent (red pictograms) although the collected data existed.

Fixes: the prompt uses `line_id="type:TICKER"`; the contract test
`batch_prompt_tool_calls_match_the_tool_schemas` pins every documented tool call
against the tool schemas; an empty/unknown `line_id` is a tool error; the validate
gate enforces the contract.

## Known limit

The gate reads run-scoped provenance: a line loaded in an earlier codex session of
the same run (e.g. before a coverage-reprise re-dispatch) passes the gate in the later
session even if that session did not reload it. The provenance shown in the UI is the
same fact, so gate and display never disagree.

## Tests

- `tests.rs`: `validate_recommendation_rejects_line_whose_data_was_never_loaded`,
  `validate_recommendation_unloaded_line_fails_visibly_after_retry_cap`,
  `get_line_data_refuses_missing_or_unknown_line_id`.
- `native_mcp_analysis.rs`: `batch_prompt_tool_calls_match_the_tool_schemas`,
  `native_line_data_load_error_is_a_line_failure`.
- `line_provenance.rs`: `recommendation_ticker_prefers_the_line_id`.
- `mcp_progress_relay.rs`: `relay_surfaces_a_line_error_as_failed_status`.
