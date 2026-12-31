//! Run progress — the ONE derived progress model of a running analysis,
//! pushed as `alfred://run-progress` and returned by the status poll.
//!
//! Every indicator of the live view (stage cards, line counter, filters,
//! sidebar row, header ETA, top bar, overlay popups) and the run narrator read
//! this model; none derives its own stage or count from raw events.
//!
//! - **Stage** — `collect → lines → synthesis → done | failed`, monotonic: a
//!   late line event, a `collecting_data` tick of the watchlist (collected
//!   while lines are analysed) or a coverage check run by a line batch never
//!   moves it back. Synthesis starts only when the orchestrator dispatches the
//!   synthesis turn (`llm_generating`), never from a tool's progress event.
//! - **Coverage reprise** — lines re-dispatched before the synthesis are an
//!   explicit sub-state of `lines` (`reprise_lines`), not a stage flip.
//! - **Lines** — one count definition: every line of `line_status` (positions
//!   and the confirmed watchlist), split by kind; `finished` = done + failed.
//!
//! Fed from the single chokepoints of the run: line status writes
//! (`run_state::publish_line_status`, reopen), orchestrator stages
//! (`run_state::set_native_run_stage`, the MCP `stage` event), the coverage
//! reprise and the worker's terminal outcome. A run is tracked from
//! `start` to `finish` in the desktop process only (the `--mcp-server` child
//! never starts one: every call there is a no-op).

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};

use serde::Serialize;
use serde_json::{json, Value};

/// Tauri event carrying the whole model on every change.
pub const EVENT: &str = "alfred://run-progress";

/// Orchestrator stage of the coverage reprise (persisted like the others).
pub const COVERAGE_REPRISE_STAGE: &str = "coverage_reprise";

/// Run stages, in order. `Done` and `Failed` are terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Collect,
    Lines,
    Synthesis,
    Done,
    Failed,
}

impl Stage {
    pub fn is_terminal(self) -> bool {
        matches!(self, Stage::Done | Stage::Failed)
    }
}

/// Line counts — the one definition shared by every indicator.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct LineCounts {
    /// Lines of the run: positions + watchlist lines known so far (the
    /// watchlist joins once confirmed, mid-run).
    pub total: usize,
    pub positions: usize,
    pub watchlist: usize,
    pub waiting: usize,
    pub collecting: usize,
    /// In flight after collection (analysing, repairing, retrying).
    pub analyzing: usize,
    /// Done + failed: the line will not move any more in this pass.
    pub finished: usize,
    pub failed: usize,
    /// Of the finished ones: card kept after a light check, not analysed again.
    pub checked: usize,
}

/// The derived progress of one run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RunProgress {
    pub run_id: String,
    /// Bumped on every change: the UI keeps the highest it has seen, so a
    /// poll answer computed before a push event never rolls the view back.
    pub seq: u64,
    pub stage: Stage,
    /// Lines re-dispatched by the coverage reprise (sub-state of `lines`).
    pub reprise_lines: Option<usize>,
    pub lines: LineCounts,
}

impl RunProgress {
    pub fn new(run_id: &str) -> Self {
        Self { run_id: run_id.to_string(), seq: 0, stage: Stage::Collect, reprise_lines: None, lines: LineCounts::default() }
    }
}

/// One observation fed to the reducer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Signal {
    /// An orchestrator stage (`set_native_run_stage`, MCP `stage` event).
    Orchestrator(String),
    /// Fresh line counts.
    Lines(LineCounts),
    /// The coverage reprise re-dispatches this many lines.
    Reprise(usize),
    /// The worker ended (authoritative outcome).
    Ended { ok: bool },
}

/// Stage of an orchestrator stage string (`None` when it carries no stage).
pub fn stage_of(orchestrator_stage: &str) -> Option<Stage> {
    match orchestrator_stage {
        "starting" | "finary_fetching" | "snapshot_received" | "enriching_market" | "collecting_data" => Some(Stage::Collect),
        "analyzing_lines" | COVERAGE_REPRISE_STAGE => Some(Stage::Lines),
        "llm_generating" => Some(Stage::Synthesis),
        "completed" | "completed_degraded" => Some(Stage::Done),
        "failed" => Some(Stage::Failed),
        _ => None,
    }
}

/// Move to `next` when it is ahead of `current` (never backwards). Leaving
/// `lines` closes the coverage reprise.
fn advance(model: &mut RunProgress, next: Stage) {
    if next > model.stage {
        model.stage = next;
        if next > Stage::Lines {
            model.reprise_lines = None;
        }
    }
}

/// Pure reducer of the model (`seq` is the registry's business).
pub fn reduce(prev: &RunProgress, signal: Signal) -> RunProgress {
    let mut next = prev.clone();
    match signal {
        Signal::Ended { ok } => {
            next.stage = if ok { Stage::Done } else { Stage::Failed };
            next.reprise_lines = None;
        }
        _ if prev.stage.is_terminal() => {}
        Signal::Orchestrator(stage) => {
            if let Some(s) = stage_of(&stage) {
                advance(&mut next, s);
            }
        }
        Signal::Lines(counts) => {
            // A line analysed (or finished) means the line stage is on, even
            // while the collection of the other lines goes on (pipelined).
            if counts.analyzing + counts.finished > 0 {
                advance(&mut next, Stage::Lines);
            }
            next.lines = counts;
        }
        Signal::Reprise(lines) => {
            if prev.stage <= Stage::Lines {
                next.stage = Stage::Lines;
                next.reprise_lines = (lines > 0).then_some(lines);
            }
        }
    }
    next
}

/// « 36 lignes (31 positions + 5 watchlist) », « 12 lignes » — the one label
/// of the line total (mirrored by `live-run-model.js::lineCountLabel`).
pub fn line_count_label(c: &LineCounts) -> String {
    let lines = format!("{} ligne{}", c.total, if c.total > 1 { "s" } else { "" });
    if c.watchlist == 0 {
        return lines;
    }
    format!("{lines} ({} position{} + {} watchlist)", c.positions, if c.positions > 1 { "s" } else { "" }, c.watchlist)
}

/// Count the lines of a run state (`line_status` + `watchlist.items`).
pub fn count_lines(state: &Value) -> LineCounts {
    let watchlist: HashSet<String> = state
        .get("watchlist")
        .and_then(|w| w.get("items"))
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|i| i.get("ticker").and_then(|t| t.as_str()))
                .map(|t| t.trim().to_uppercase())
                .collect()
        })
        .unwrap_or_default();
    let mut c = LineCounts::default();
    let Some(line_status) = state.get("line_status").and_then(|v| v.as_object()) else {
        return c;
    };
    for (ticker, value) in line_status {
        c.total += 1;
        if watchlist.contains(&ticker.trim().to_uppercase()) {
            c.watchlist += 1;
        } else {
            c.positions += 1;
        }
        let status = crate::run_state_cache::line_status_of(value);
        match crate::run_state_cache::line_status_rank(status) {
            2 => {
                c.finished += 1;
                c.checked += usize::from(value.get("checked").and_then(Value::as_bool) == Some(true));
            }
            1 => {
                c.finished += 1;
                c.failed += 1;
            }
            // Same reading as the live list (`live-run-model.js::toLineState`).
            _ => match status {
                "collecting" => c.collecting += 1,
                "analyzing" | "repairing" => c.analyzing += 1,
                _ => c.waiting += 1,
            },
        }
    }
    c
}

// ── Registry (desktop process) ────────────────────────────────────────────

fn registry() -> &'static Mutex<HashMap<String, RunProgress>> {
    static REGISTRY: OnceLock<Mutex<HashMap<String, RunProgress>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn emit(model: &RunProgress) {
    crate::emit_event(EVENT, serde_json::to_value(model).unwrap_or_else(|_| json!({})));
}

/// Apply a signal to a tracked run; push the model when it changed.
/// `signal` is built under the registry lock (counts read from the run cache
/// inside it), so two concurrent updates never apply stale counts last.
fn update(run_id: &str, signal: impl FnOnce() -> Option<Signal>) {
    let changed = {
        let mut guard = registry().lock().unwrap_or_else(|p| p.into_inner());
        let Some(model) = guard.get_mut(run_id) else { return };
        let Some(signal) = signal() else { return };
        let mut next = reduce(model, signal);
        if next == *model {
            return;
        }
        next.seq = model.seq + 1;
        *model = next.clone();
        next
    };
    emit(&changed);
}

/// Start tracking a run (the worker starts it).
pub fn start(run_id: &str) {
    if run_id.is_empty() {
        return;
    }
    let model = RunProgress::new(run_id);
    registry().lock().unwrap_or_else(|p| p.into_inner()).insert(run_id.to_string(), model.clone());
    emit(&model);
}

/// The line statuses of the run changed: recount.
pub fn note_lines(run_id: &str) {
    update(run_id, || crate::run_state_cache::read_with(run_id, count_lines).map(Signal::Lines));
}

/// The orchestrator moved to `stage`.
pub fn note_stage(run_id: &str, stage: &str) {
    update(run_id, || Some(Signal::Orchestrator(stage.to_string())));
}

/// The coverage reprise re-dispatches `lines` lines.
pub fn note_reprise(run_id: &str, lines: usize) {
    update(run_id, || Some(Signal::Reprise(lines)));
}

/// The worker ended: push the final model and stop tracking the run.
pub fn finish(run_id: &str, ok: bool) {
    update(run_id, || Some(Signal::Ended { ok }));
    registry().lock().unwrap_or_else(|p| p.into_inner()).remove(run_id);
}

/// Current model of a tracked run.
pub fn current(run_id: &str) -> Option<RunProgress> {
    registry().lock().unwrap_or_else(|p| p.into_inner()).get(run_id).cloned()
}

/// Wire shape of the current model (status poll), `null` when untracked.
pub fn snapshot(run_id: &str) -> Value {
    current(run_id).and_then(|m| serde_json::to_value(m).ok()).unwrap_or(Value::Null)
}

/// Activity of the synthesis turn (`synthesis_progress`, `__synthesis__`
/// labels). Before the synthesis stage it is line-analysis work (a line batch
/// checking coverage): published as batch-level activity, never as synthesis.
pub fn publish_synthesis_activity(run_id: &str, label: &str) {
    let line = if is_synthesis_running(run_id) { crate::run_stats::SYNTHESIS_LINE } else { "" };
    crate::run_activity::publish(run_id, line, label);
}

/// True once the run reached the synthesis stage (or an untracked run: the
/// label is then shown as it comes).
pub fn is_synthesis_running(run_id: &str) -> bool {
    current(run_id).is_none_or(|m| m.stage >= Stage::Synthesis)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counts(waiting: usize, analyzing: usize, finished: usize) -> LineCounts {
        let total = waiting + analyzing + finished;
        LineCounts { total, positions: total, waiting, analyzing, finished, ..LineCounts::default() }
    }

    fn run(signals: Vec<Signal>) -> RunProgress {
        signals.into_iter().fold(RunProgress::new("r"), |m, s| reduce(&m, s))
    }

    #[test]
    fn stage_is_monotonic_late_line_and_collection_events_never_move_it_back() {
        let m = run(vec![
            Signal::Orchestrator("collecting_data".into()),
            Signal::Lines(counts(4, 1, 0)),
            Signal::Orchestrator("enriching_market".into()),
            Signal::Orchestrator("llm_generating".into()),
            // late line event and the watchlist collection tick during synthesis
            Signal::Lines(counts(0, 1, 4)),
            Signal::Orchestrator("collecting_data".into()),
            Signal::Orchestrator("analyzing_lines".into()),
        ]);
        assert_eq!(m.stage, Stage::Synthesis);
        assert_eq!(m.lines, counts(0, 1, 4), "counts still follow the lines");
    }

    #[test]
    fn lines_stage_starts_with_the_first_analysed_line_not_before() {
        let collecting = LineCounts { total: 3, positions: 3, waiting: 2, collecting: 1, ..LineCounts::default() };
        assert_eq!(run(vec![Signal::Lines(collecting.clone())]).stage, Stage::Collect);
        let m = run(vec![Signal::Lines(collecting), Signal::Lines(counts(2, 1, 0))]);
        assert_eq!(m.stage, Stage::Lines);
    }

    #[test]
    fn synthesis_only_from_the_orchestrator_never_from_counts() {
        let m = run(vec![Signal::Lines(counts(0, 0, 5))]);
        assert_eq!(m.stage, Stage::Lines, "all lines finished is not the synthesis");
        assert_eq!(stage_of("llm_generating"), Some(Stage::Synthesis));
        assert_eq!(stage_of("unknown_stage"), None);
    }

    #[test]
    fn coverage_reprise_is_a_sub_state_of_lines_closed_by_the_synthesis() {
        let m = run(vec![Signal::Lines(counts(0, 0, 5)), Signal::Orchestrator(COVERAGE_REPRISE_STAGE.into()), Signal::Reprise(2)]);
        assert_eq!((m.stage, m.reprise_lines), (Stage::Lines, Some(2)));
        let m = reduce(&m, Signal::Lines(counts(0, 2, 3)));
        assert_eq!(m.reprise_lines, Some(2), "re-dispatched lines keep the reprise on");
        let m = reduce(&m, Signal::Orchestrator("llm_generating".into()));
        assert_eq!((m.stage, m.reprise_lines), (Stage::Synthesis, None));
        let late = reduce(&m, Signal::Reprise(1));
        assert_eq!(late, m, "a reprise after the synthesis started is ignored");
    }

    #[test]
    fn terminal_outcome_is_the_workers_and_freezes_the_model() {
        let done = run(vec![Signal::Orchestrator("llm_generating".into()), Signal::Orchestrator("completed".into())]);
        assert_eq!(done.stage, Stage::Done);
        // synthesis fallback after the MCP `completed` stage: nothing moves
        assert_eq!(reduce(&done, Signal::Orchestrator("llm_generating".into())), done);
        assert_eq!(reduce(&done, Signal::Lines(counts(1, 0, 0))), done);
        assert_eq!(reduce(&done, Signal::Ended { ok: false }).stage, Stage::Failed);
        let failed = run(vec![Signal::Lines(counts(1, 1, 0)), Signal::Ended { ok: false }]);
        assert_eq!(failed.stage, Stage::Failed);
    }

    #[test]
    fn counts_split_positions_and_watchlist_and_classify_every_status() {
        let state = json!({
            "watchlist": {"items": [{"ticker": "wla"}, {"ticker": "WLB"}]},
            "line_status": {
                "AAA": "waiting",
                "QQQ": "queued",
                "BBB": {"status": "collecting"},
                "CCC": {"status": "analyzing", "progress": "loading context…"},
                "DDD": {"status": "repairing"},
                "EEE": {"status": "done", "checked": true},
                "FFF": {"status": "failed", "error": "x"},
                "GGG": "completed",
                "WLA": {"status": "analyzing"},
                "WLB": "aborted",
            },
        });
        let c = count_lines(&state);
        assert_eq!(c, LineCounts { total: 10, positions: 8, watchlist: 2, waiting: 2, collecting: 1, analyzing: 3, finished: 4, failed: 2, checked: 1 });
        assert_eq!(count_lines(&json!({})), LineCounts::default());
    }

    #[test]
    fn line_count_label_names_the_total_and_its_split() {
        let c = LineCounts { total: 36, positions: 31, watchlist: 5, ..LineCounts::default() };
        assert_eq!(line_count_label(&c), "36 lignes (31 positions + 5 watchlist)");
        let c = LineCounts { total: 12, positions: 12, ..LineCounts::default() };
        assert_eq!(line_count_label(&c), "12 lignes");
        let c = LineCounts { total: 2, positions: 1, watchlist: 1, ..LineCounts::default() };
        assert_eq!(line_count_label(&c), "2 lignes (1 position + 1 watchlist)");
    }

    #[test]
    fn wire_shape_is_snake_case_with_counts() {
        let m = reduce(&RunProgress::new("r1"), Signal::Lines(counts(1, 1, 1)));
        let v = serde_json::to_value(&m).unwrap();
        assert_eq!(v["stage"], json!("lines"));
        assert_eq!(v["reprise_lines"], Value::Null);
        assert_eq!(v["lines"]["finished"], json!(1));
        assert_eq!(v["run_id"], json!("r1"));
    }

    /// Every stage, in wire order. The match is exhaustive: a new `Stage`
    /// variant does not compile until it is placed here — and the contract
    /// fixture (shared with the JS model) then fails until it names it.
    fn every_stage() -> Vec<Stage> {
        let all = [Stage::Collect, Stage::Lines, Stage::Synthesis, Stage::Done, Stage::Failed];
        for stage in all {
            match stage {
                Stage::Collect | Stage::Lines | Stage::Synthesis | Stage::Done | Stage::Failed => {}
            }
        }
        all.to_vec()
    }

    fn sorted_keys(object: &Value) -> Vec<String> {
        let mut keys: Vec<String> = object.as_object().unwrap().keys().cloned().collect();
        keys.sort_unstable();
        keys
    }

    fn sorted_names(list: &Value) -> Vec<String> {
        let mut names: Vec<String> = list.as_array().unwrap().iter().map(|k| k.as_str().unwrap().to_string()).collect();
        names.sort_unstable();
        names
    }

    /// Contract of `alfred://run-progress`: the serialised model of every
    /// stage is exactly the shared fixture the JS live-run model is tested
    /// against (`test/run-progress-contract.test.js`), and the label is the
    /// one `lineCountLabel` mirrors.
    #[test]
    fn run_progress_wire_shape_matches_the_shared_contract() {
        let fixture: Value =
            serde_json::from_str(include_str!("../../test/fixtures/run-progress-contract.json")).unwrap();
        let stages: Vec<Value> = every_stage().iter().map(|s| serde_json::to_value(s).unwrap()).collect();
        assert_eq!(Value::Array(stages), fixture["stages"], "stage enum values");

        let lines = |total, positions, watchlist, waiting, collecting, analyzing, finished, failed, checked| LineCounts {
            total, positions, watchlist, waiting, collecting, analyzing, finished, failed, checked,
        };
        let models = [
            (Stage::Collect, None, lines(36, 31, 5, 30, 6, 0, 0, 0, 0)),
            (Stage::Lines, Some(2), lines(36, 31, 5, 0, 0, 2, 34, 1, 12)),
            (Stage::Synthesis, None, lines(12, 12, 0, 0, 0, 0, 12, 0, 0)),
            (Stage::Done, None, lines(12, 12, 0, 0, 0, 0, 12, 0, 0)),
            (Stage::Failed, None, lines(2, 1, 1, 0, 0, 0, 2, 1, 0)),
        ];
        let samples = fixture["samples"].as_array().unwrap();
        assert_eq!(samples.len(), models.len());
        let covered: Vec<Stage> = models.iter().map(|(s, _, _)| *s).collect();
        assert_eq!(covered, every_stage(), "one sample per stage");

        for (i, ((stage, reprise_lines, lines), sample)) in models.into_iter().zip(samples).enumerate() {
            let model = RunProgress { run_id: "run-contract".into(), seq: i as u64 + 1, stage, reprise_lines, lines };
            let wire = serde_json::to_value(&model).unwrap();
            assert_eq!(wire, sample["progress"], "sample {i} ({stage:?})");
            assert_eq!(sorted_keys(&wire), sorted_names(&fixture["keys"]), "top-level keys");
            assert_eq!(sorted_keys(&wire["lines"]), sorted_names(&fixture["line_keys"]), "line count keys");
            assert_eq!(line_count_label(&model.lines), sample["label"].as_str().unwrap(), "label of sample {i}");
        }
    }

    #[test]
    fn registry_tracks_bumps_seq_only_on_change_and_forgets_on_finish() {
        let run_id = format!("rp-test-{}", std::process::id());
        start(&run_id);
        note_stage(&run_id, "collecting_data");
        assert_eq!(current(&run_id).unwrap().seq, 0, "no change, no bump");
        note_stage(&run_id, "analyzing_lines");
        assert_eq!(current(&run_id).unwrap().seq, 1);
        assert!(!is_synthesis_running(&run_id));
        note_stage(&run_id, "llm_generating");
        assert!(is_synthesis_running(&run_id));
        finish(&run_id, true);
        assert!(current(&run_id).is_none());
        assert_eq!(snapshot(&run_id), Value::Null);
        note_stage(&run_id, "analyzing_lines"); // untracked: no-op
        assert!(current(&run_id).is_none());
    }
}
