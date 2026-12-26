//! Live activity of a running analysis — `alfred://run-activity`.
//!
//! Every human progress label of the LLM calls (step changes, tool calls,
//! web searches, reasoning previews, streaming text tails, byte counters) is
//! pushed to the live view as it happens, for codex and native alike, so the
//! user sees continuous signs of work between two narrations.
//!
//! This channel is apart from the per-line status (`alfred://line-progress`):
//! streaming previews and byte counters never become a line's progress text
//! (`is_batch_noise`), but they are real activity and are shown here.
//! Streaming labels are throttled per line (latest wins at the UI, which keeps
//! the most recent one); step labels always go through.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::json;

/// Tauri event carrying one activity: `{ run_id, line, label }`. `line` is a
/// ticker, `__synthesis__`, or empty for batch-level text (a codex batch
/// answer covers several lines).
pub const EVENT: &str = "alfred://run-activity";

/// Minimum gap between two streaming labels of the same line.
pub const STREAM_MIN_INTERVAL: Duration = Duration::from_millis(300);

/// Throttle entries older than this are pruned (bounded map across runs).
const STALE_AFTER: Duration = Duration::from_secs(600);
const PRUNE_ABOVE: usize = 256;

/// Labels that are never a line's progress text: byte counters
/// (`writing (1.2kB)…`), tool-loop rounds (`round N`) and agent-text previews
/// (`…<last chars of the answer>`). In a batch the agent text is the
/// batch-level answer ("…analyser les 10 autres"), not the lead line's
/// analysis — prod run 01a297f73f6e ended with it as a line's progress.
pub fn is_batch_noise(label: &str) -> bool {
    label.starts_with("writing (") || label.starts_with("round ") || label.starts_with('\u{2026}')
}

/// Labels emitted continuously while the model streams (throttled).
pub fn is_streaming(label: &str) -> bool {
    is_batch_noise(label) || label.starts_with("...") || label.starts_with("thinking:")
}

/// Should an activity be emitted, given the previous emission of its line?
pub fn should_emit(streaming: bool, last: Option<Instant>, now: Instant) -> bool {
    !streaming || last.is_none_or(|t| now.duration_since(t) >= STREAM_MIN_INTERVAL)
}

fn last_emits() -> &'static Mutex<HashMap<String, Instant>> {
    static LAST: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    LAST.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Push one activity of `run_id` (empty labels and LLM telemetry tokens are
/// dropped — they are not activity text).
pub fn publish(run_id: &str, line: &str, label: &str) {
    let label = label.trim();
    if run_id.is_empty() || label.is_empty() || crate::llm_backend::is_telemetry_label(label) {
        return;
    }
    let now = Instant::now();
    {
        let mut last = last_emits().lock().unwrap_or_else(|p| p.into_inner());
        let key = format!("{run_id}\u{1f}{line}");
        if !should_emit(is_streaming(label), last.get(&key).copied(), now) {
            return;
        }
        last.insert(key, now);
        if last.len() > PRUNE_ABOVE {
            last.retain(|_, t| now.duration_since(*t) < STALE_AFTER);
        }
    }
    crate::emit_event(EVENT, json!({ "run_id": run_id, "line": line, "label": label }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_noise_is_counters_rounds_and_text_previews() {
        assert!(is_batch_noise("writing (1.2kB)\u{2026}"));
        assert!(is_batch_noise("round 3"));
        assert!(is_batch_noise("\u{2026}er les 10 autres. - **V\u{e9}toquinol**"));
        assert!(!is_batch_noise("writing recommendation\u{2026}"));
        assert!(!is_batch_noise("calling tool\u{2026}"));
        assert!(!is_batch_noise("thinking: why the margin fell\u{2026}"));
    }

    #[test]
    fn streaming_labels_include_reasoning_previews_and_relayed_tails() {
        assert!(is_streaming("thinking: why the margin fell..."));
        assert!(is_streaming("...la marge recule"));
        assert!(is_streaming("writing (3.0kB)\u{2026}"));
        assert!(!is_streaming("searching: LVMH guidance\u{2026}"));
        assert!(!is_streaming("validating recommendation\u{2026}"));
    }

    #[test]
    fn step_labels_always_pass_streaming_labels_are_throttled_per_line() {
        let t0 = Instant::now();
        assert!(should_emit(true, None, t0), "first streaming label of a line");
        assert!(!should_emit(true, Some(t0), t0 + Duration::from_millis(100)));
        assert!(should_emit(true, Some(t0), t0 + STREAM_MIN_INTERVAL));
        assert!(should_emit(false, Some(t0), t0 + Duration::from_millis(1)), "a step change is never throttled");
    }
}
