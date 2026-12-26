# Run progress model — one stage, one count

> Since v0.5.3 (owner report 2026-12-26: stages disagreed, line counters
> differed, the bottom popup repeated the live view). Read before touching how
> a running analysis shows its progress.

## The model

`src-tauri/src/run_progress.rs` derives ONE progress object per running
analysis, in the desktop process:

```json
{ "run_id": "…", "seq": 12, "stage": "lines", "reprise_lines": null,
  "lines": { "total": 36, "positions": 31, "watchlist": 5, "waiting": 0,
             "collecting": 2, "analyzing": 11, "finished": 23, "failed": 1 } }
```

- **stage** — `collect → lines → synthesis → done | failed`, monotonic
  (`reduce`, pure, unit-tested). `lines` starts with the first line analysed
  (collection and analysis are pipelined). `synthesis` starts only when the
  orchestrator dispatches the synthesis turn (`llm_generating`) — never from a
  tool progress event. A late line event, the watchlist's `collecting_data`
  tick or an MCP `stage` after `done` never move it back. The worker's
  outcome (`finish`) is authoritative for `done` / `failed`.
- **reprise_lines** — the coverage reprise (lines re-dispatched before the
  synthesis) is a sub-state of `lines`, never a stage flip. Orchestrator stage
  `coverage_reprise`, set by `run_state::begin_coverage_reprise`.
- **lines** — the one count definition: every `line_status` entry (positions
  + the confirmed watchlist, split by `watchlist.items`), `finished` = done +
  failed. The total grows when the watchlist is confirmed mid-run; every
  indicator grows with it. Status reading is the live list's
  (`toLineState`): `collecting`; `analyzing` / `repairing`; done / completed;
  failed / aborted; anything else waiting. Label: `line_count_label` / `lineCountLabel`
  → « 36 lignes (31 positions + 5 watchlist) ».
- **seq** — bumped on each change; the UI keeps the highest (`acceptProgress`),
  so a poll answer computed before a push never rolls the view back.

**Wire contract** — `test/fixtures/run-progress-contract.json` (keys, line
count keys, stage values, one sample per stage with its label and counter).
Rust `run_progress_wire_shape_matches_the_shared_contract` serialises a
`RunProgress` per stage (exhaustive `Stage` match) and diffs it against the
fixture; `test/run-progress-contract.test.js` feeds the same samples through
`acceptProgress` / `linesOf` / `lineCountLabel` / `liveCountText`. Change the
shape on one side and the other side's test fails.

Fed from the run's chokepoints only: `run_state::publish_line_status` and
`reopen_line_for_reanalysis` (recount), `set_native_run_stage` and the relayed
MCP `stage` event (`emit_run_stage`; `commit_synthesis_report` announces
`completed` this way once the report is persisted — `finalize_report` only
drafts into the sidecar), `begin_coverage_reprise`,
`analysis_ops` (`start` / `finish`). Pushed as `alfred://run-progress` on every
change and returned as `progress` by the status poll
(`run_local_analysis_status`). The `--mcp-server` child never tracks a run.

Removed with it: the per-batch `line_done.completed/total` (computed in the MCP
child from a stale run-state snapshot: 1/20, 20/20, 1/31… for a 36-line run),
`orchestration.collection_progress / line_progress`, the poll's
`collection_progress / line_progress`, `line_progress_from_status`,
`count_covered_lines`, the `__synthesis__` pseudo-line in `line_status`, the
`alfred://synthesis-progress` event, the JS stage derivation (`toStage`,
`advanceStage`, `stageFromLines`, `synthesisActive`) and the top bar's
high-water mark.

## Synthesis activity

`synthesis_progress` events and `__synthesis__` labels are activity
(`run_progress::publish_synthesis_activity`): attributed to « Synthèse du
plan » only once the stage is `synthesis`; before that (a line batch calling
`check_coverage`) they are batch-level line activity. The narrator applies the
same rule (`lines: …` vs `synthesis: …` event lines) and states the model's
stage and count in its prompt.

## Indicators (all read the model)

| Indicator | Reads |
|---|---|
| Stage cards (`#live-stages`) | `stage`, `lines`, `reprise_lines` (`buildStageStrip`) |
| Counter (`#live-count`) | `liveCountText` |
| Filter chips | `filterCounts` (rows of the list come from line events) |
| Header « Analyse en cours · ETA » | `getLiveSummary` (finished/total) |
| Sidebar account row | `getLiveSummary` |
| Top bar | finished/total, visible while the run goes |
| Overlay « N/M lignes » (`alfred-analysis-progress`) | model counts, every 3 finished |
| Overlay early-run stage toast | orchestrator stage + model counts |
| Run narrator prompt | model stage + `line_count_label` |
| Journal | stage transitions of the model (collect done, reprise, synthesis) |

## Bottom popup (Alfred overlay) visibility

The three run-progress triggers (`alfred-analysis-narration`,
`alfred-analysis-progress`, `alfred-run-stage-toast`) go through
`gateRunProgressPopup`: no popup while the live view of the run is on screen
in a visible window (`shell-layout.js::isLiveRunOnScreen` — workspace in live
mode, no dialog over it — and `document.visibilityState`). Shown when the user
is elsewhere (another account, a past run, settings or any dialog) or the
window is minimised. Decision: `runProgressPopupAllowed` (pure, tested).
Overlay-additive: the triggers stay registered and unchanged otherwise.
