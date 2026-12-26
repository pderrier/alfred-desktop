# LLM line context size and run statistics

How big the per-line payload the model receives is, why it matters for codex
batches, and how `run_statistics` accounts for tokens.

## The `get_line_data` payload (both engines)

`mcp_server::tool_get_line_data` is the single funnel: codex calls it as an MCP
tool, the native engine through `dispatch_tool_direct` (`load_native_line_data`),
then renders the same fields into `build_native_line_prompt`. Any shape change
applies to both engines (parity contract).

### Line memory: served once, as a compact view

The persisted entry (`runtime-state/line-memory.json`, written by
`sync_line_memory`) keeps everything: 20 past syntheses (`run_history`), 10
signals, deep-news URL lists. Before 2026-12 the payload carried it **twice**:

- `position.memoire_ligne` — the collection-time hydration of the run-state
  position row (`hydrate_row_with_line_memory`, read by the line modal), with
  the full `run_history`;
- `line_memory` — the entry read from the line-memory file.

Now the model gets it once: `position` is served without `memoire_ligne`
(`line_memory_view::position_for_llm`) and `line_memory` is
`line_memory_view::llm_view(entry)`:

| Served | Not served (why) |
|---|---|
| signal, conviction, trend, memory_narrative (falls back to legacy key_reasoning), price_tracking, price_data_unavailable, news_themes, user_action, action_recommandee, reanalyse_after/reason, deep_news_memory_summary, deep_news_selected_url/quality_score/relevance/staleness, structural_news_insights, schema_version | run_history (full syntheses), last_recommendation (= newest signal), key_reasoning (legacy name), deep_news_seen/banned_urls + ban_reasons (already applied to `news`), ticker/updated_at/run_id_last_update (bookkeeping) |
| `signal_history`: the last 3 signals `{date, signal, conviction, price_at_signal, reason}`; `reason` = the opening (≤160 chars, one line) of that day's synthesis | older signals |

The key name `signal_history` is kept so the shared MEMOIRE LIGNE renderer
(`llm_prompts::build_memory_section`) renders the view identically
(pinned by `view_keeps_the_memory_section_rendering_identical`). Every field
the writer persists must be classified kept/dropped
(`line_memory_view_classifies_every_persisted_field`). The run state and the
line-memory file are untouched.

MCP tool results are also serialized as compact JSON (they were pretty-printed).

### Measured (real 36-line and 20-line codex runs, replayed offline)

`get_line_data` tool text per line, same data, `--mcp-server` replay without
network:

| | before (v0.5.2) | after |
|---|---|---|
| run A (36 lines): avg / max chars | 30 375 / 35 520 | 7 052 / 8 163 (−77 %) |
| run B (20 lines): avg / max chars | 22 260 / 34 208 | 6 879 / 8 161 (−69 %) |
| `line_memory` block (avg, compact) | 11 238 | 2 627 |
| `position` block (avg, compact) | 9 776 (of which `memoire_ligne` 10 998 incl. nesting) | 292 |

Remaining bulk after the diet: `line_memory` ~2.5k chars, `news` ~2.4k (5
articles: title, source, URL — needed by `persist_deep_news`/`ban_deep_news` —
and a ~130-char snippet), `collection_quality` ~0.65k. News was left as is.

Where the saving lands:

- **native**: `build_native_line_prompt` pretty-prints `position` into the
  prompt, so each native line prompt (and each of its correction attempts)
  loses ~10k chars of duplicated memory.
- **codex**: codex ≥ 0.17x runs MCP tools from a JS "code mode" sandbox (the
  rollout shows `exec` scripts calling `tools.mcp__alfred_mcp__get_line_data`).
  The raw payload does not enter the model context; only what the script
  prints does. The model spent a round probing key sizes (it printed a
  28 719-char payload length) and destructured `position:{memoire_ligne,...}`
  away itself. The diet removes that need; the context saving is indirect.

## Codex batch context growth

A codex batch analyses `mcp_batch_size` (default 5) lines on one app-server
thread. Every model response re-sends the whole thread context: in a real
5-line batch the per-response input went 12.7k → 13.5k → … → 27.6k tokens
over 16 responses (344k cumulative). But **95 % of it was prompt-cache hits**
(`cached_input_tokens` 327k of 344k): the uncached input of the whole batch
was ~17.5k tokens. Growth comes from the scripts' printed outputs (~37k chars)
and the model's own scripts (~17k chars, mostly the recommendation literals).

Decision: no batch-size change. Cumulative input ≈ `R·base + δ·R(R−1)/2`
(R ≈ 3 responses per line); the base term per line does not depend on the
batch size and the growth term is almost entirely cached. A smaller batch
would trim cached tokens only, at the cost of more threads (rate limit) and
wall-clock. Revisit with `per_batch` + `cached_input_tokens` from real runs.

`token_usage.cost_eur` (« Coût estimé ») prices cached input at the model's
cached-input rate (`run_stats::MODEL_PRICING`, exact model id: gpt-5,
gpt-5-codex $0.125/M, gpt-5-mini $0.025/M). A model absent from the table, or
a run that mixed models, keeps the GPT-5 input/output estimate with cached
tokens at the FULL input rate (no known cached rate — the estimate overstates
rather than guesses). The production model of the owner's codex runs
(`gpt-6.3-astra`) is not in the table yet, so its estimate is unchanged until
a published rate is added. The footer shows the cached part:
« 356 000 tokens (in 344 000 dont 327 000 en cache / out 12 000) ».

## Run statistics (`run_state.run_statistics`)

Source: `<run_id>_mcp_progress.jsonl`, aggregated by
`run_stats::aggregate_from_progress_file` at run end.

### Token semantics

The codex app-server's `thread/tokenUsage/updated` carries
`tokenUsage.total` (CUMULATIVE for the thread) and `tokenUsage.last` (the
latest response alone). Alfred records both in the `token_usage` event:
`total/input/output/cached_input` = cumulative (`total`), `last_input` /
`last_output` = the response alone (`last`). Native events are one per call
(`last_*` = the call). Summing codex events is wrong (a 2.48M-input run summed
to 17.1M); the aggregator takes the max per thread (`stream`) and sums across
threads.

### Fields (existing fields keep their meaning; additions are parallel)

- `token_usage`: + `cached_input_tokens`, `model_responses` (analysis token
  events), `max_context_tokens` (largest single-response input).
- `per_line[ticker]`: `attribution` `line` (native: own `llm_calls`,
  `retries`, tokens) or `batch` (codex: `batch_threads`, tokens live in
  `per_batch`); both engines: `duration_ms` (data served → `line_done`),
  `analyses`, `validations`.
- `per_batch[]` (new, codex): `thread`, `lines`, `model_responses`, token
  totals, `first_context_tokens`, `max_context_tokens`, `tokens_per_line`
  (average, not an attribution).
- `synthesis_llm`: tokens, `llm_calls`, `model`, and the outcome event
  (`synthesis_outcome`): `mode`, `path` (`normal` | `fallback` | `failed`),
  `detail` (`finalize_report`, `finalize_report_not_called`, `validated`,
  `synthesis_not_finalized` (native retries exhausted → degraded report),
  `llm_error`), `attempts`, `duration_ms`.

### Fixed with this change

- Codex synthesis tokens were written as `__synthesis__` progress text (the
  callback did not route telemetry labels): absent from the run total, and
  `synthesis_llm` was always null on codex.
- Codex batch and synthesis retries ran without a progress callback (taken on
  the first attempt only): their tokens and progress were lost.
