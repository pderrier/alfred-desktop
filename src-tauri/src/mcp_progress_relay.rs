//! MCP progress relay — reads JSONL events from the MCP server and emits Tauri events.
//!
//! The MCP server runs as a child of Codex (not Tauri), so it cannot emit
//! Tauri events directly. Instead it writes JSONL to a progress file, and
//! this relay thread reads new lines and calls `crate::emit_event()`.

use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::{json, Value};

use crate::models::{LineDoneEvent, LineProgress, LineRecommendationSummary};

/// Start a background thread that relays MCP progress events to Tauri.
/// Returns a handle and a stop flag.
pub fn start_relay(run_id: &str, data_dir: &str) -> (JoinHandle<()>, Arc<AtomicBool>) {
    let progress_path = PathBuf::from(data_dir)
        .join("runtime-state")
        .join(format!("{run_id}_mcp_progress.jsonl"));
    let run_id = run_id.to_string();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_clone = Arc::clone(&stop);

    let handle = thread::spawn(move || {
        relay_loop(&progress_path, &run_id, &stop_clone);
    });

    (handle, stop)
}

fn relay_loop(path: &PathBuf, run_id: &str, stop: &AtomicBool) {
    // Wait for the file to appear (MCP server creates it on first event)
    let mut attempts = 0;
    while !path.exists() && attempts < 300 && !stop.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(100));
        attempts += 1;
    }
    if !path.exists() {
        return;
    }

    let file = match File::open(path) {
        Ok(f) => f,
        Err(_) => return,
    };
    let mut reader = BufReader::new(file);
    let mut line = String::new();

    // Seek to end — we only want new events
    let _ = reader.seek(SeekFrom::End(0));

    while !stop.load(Ordering::Relaxed) {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => {
                // No new data — wait a bit
                thread::sleep(Duration::from_millis(100));
            }
            Ok(_) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(event) = serde_json::from_str::<Value>(trimmed) {
                    dispatch_event(run_id, &event);
                    // Check for terminal event
                    if event.get("type").and_then(|v| v.as_str()) == Some("done") {
                        break;
                    }
                }
            }
            Err(_) => {
                thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

fn dispatch_event(run_id: &str, event: &Value) {
    let event_type = event.get("type").and_then(|v| v.as_str()).unwrap_or("");

    // Feed every event into the run-narration ring buffer. The narrator is a
    // no-op when not started for this run_id, so this call is always safe.
    crate::run_narrator::record_event(run_id, event);

    match event_type {
        "line_progress" => {
            let ticker = event.get("ticker").and_then(|v| v.as_str()).unwrap_or("");
            let status = event.get("status").and_then(|v| v.as_str()).unwrap_or("analyzing");
            let progress = event.get("progress").and_then(|v| v.as_str()).unwrap_or("");
            // A line the MCP tools gave up on carries its error (e.g.
            // `line_data_not_loaded`): surfaced as the line's failure.
            if let Some(error) = event.get("error").and_then(|v| v.as_str()) {
                let _ = crate::run_state::update_line_status_with_error(run_id, ticker, status, Some(error));
                return;
            }
            // Single chokepoint (telemetry filter + monotonic cache + UI push).
            let _ = crate::run_state::update_line_status_with_progress(run_id, ticker, status, progress);
        }
        "line_done" => {
            let ticker = event.get("ticker").and_then(|v| v.as_str()).unwrap_or("");
            let recommendation = event.get("recommendation").cloned().unwrap_or(json!({}));
            let completed = event.get("completed").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
            let total = event.get("total").and_then(|v| v.as_u64()).unwrap_or(0) as usize;

            // Update line status to done
            crate::run_state_cache::cache_line_status(
                run_id,
                ticker,
                json!({"status": "done"}),
            );

            // Push line-done event with recommendation summary
            let rec_summary = LineRecommendationSummary::from_json(&recommendation);
            let line_progress = LineProgress::new(completed, total);
            crate::emit_event(
                "alfred://line-done",
                serde_json::to_value(LineDoneEvent {
                    run_id: run_id.to_string(),
                    ticker: ticker.to_string(),
                    recommendation: rec_summary,
                    line_progress,
                })
                .unwrap_or(json!({})),
            );
        }
        "synthesis_progress" => {
            let progress = event.get("progress").and_then(|v| v.as_str()).unwrap_or("");
            crate::run_activity::publish(run_id, crate::run_stats::SYNTHESIS_LINE, progress);
            crate::run_state_cache::cache_line_status(
                run_id,
                "__synthesis__",
                json!({"status": "generating", "progress": progress}),
            );
            crate::emit_event(
                "alfred://synthesis-progress",
                json!({"run_id": run_id, "progress": progress}),
            );
        }
        "stage" => {
            let stage = event.get("stage").and_then(|v| v.as_str()).unwrap_or("");
            let line_progress = event.get("line_progress").cloned();
            crate::emit_event(
                "alfred://run-stage",
                json!({
                    "stage": stage,
                    "line_progress": line_progress,
                }),
            );
        }
        "done" => {
            // Terminal — relay thread will exit
        }
        _ => {
            // Unknown event type — ignore
        }
    }
}

/// Write a progress event to the JSONL file (called from Codex streaming callback).
pub fn write_progress_event(data_dir: &std::path::Path, run_id: &str, ticker: &str, status: &str, progress: &str) {
    let path = data_dir
        .join("runtime-state")
        .join(format!("{run_id}_mcp_progress.jsonl"));
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        use std::io::Write;
        let event = serde_json::json!({
            "type": "line_progress",
            "ticker": ticker,
            "status": status,
            "progress": progress,
        });
        let _ = writeln!(file, "{}", serde_json::to_string(&event).unwrap_or_default());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A cached run with an empty line_status, in a fresh temp data dir.
    fn seed_relay_run(prefix: &str) -> (String, std::path::PathBuf) {
        let run_id = format!("{prefix}-{}-{:?}", std::process::id(), std::time::SystemTime::now());
        let run_id: String = run_id.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
        let dir = std::env::temp_dir().join(&run_id);
        std::fs::create_dir_all(dir.join("runtime-state")).unwrap();
        std::fs::write(
            dir.join("runtime-state").join(format!("{run_id}.json")),
            json!({"line_status": {}}).to_string(),
        )
        .unwrap();
        crate::run_state_cache::load(&dir, &run_id).unwrap();
        (run_id, dir)
    }

    /// Replays the prod run 01a297f73f6e sequence through the relay: after
    /// `line_done`, the model's persist tools (shared insights / deep news)
    /// emit `analyzing` progress, and the synthesis callback emits raw
    /// `tokens:` labels. The final line_status must keep the line done and
    /// never carry a telemetry label.
    #[test]
    fn relay_keeps_done_lines_done_and_drops_telemetry_labels() {
        let (run_id, dir) = seed_relay_run("relay-test");

        let progress = |ticker: &str, label: &str| {
            json!({"type": "line_progress", "ticker": ticker, "status": "analyzing", "progress": label})
        };
        dispatch_event(&run_id, &progress("EQS", "loading context…"));
        dispatch_event(&run_id, &json!({"type": "line_done", "ticker": "EQS", "completed": 1, "total": 2}));
        dispatch_event(&run_id, &progress("EQS", "sharing insights…"));
        dispatch_event(&run_id, &progress("EQS", "caching deep news…"));
        dispatch_event(&run_id, &progress("VU", "writing recommendation..."));
        dispatch_event(&run_id, &progress("VU", "tokens:279262:277909:1353"));
        dispatch_event(&run_id, &progress("__synthesis__", "composing…"));
        dispatch_event(&run_id, &progress("__synthesis__", "tokens:279262:277909:1353"));

        let ls = crate::run_state_cache::read_cached_line_status(&run_id).unwrap();
        assert_eq!(ls["EQS"], json!({"status": "done"}));
        assert_eq!(ls["VU"]["progress"], json!("writing recommendation..."));
        assert_eq!(ls["__synthesis__"]["progress"], json!("composing…"));
        assert_eq!(
            crate::run_state_cache::line_progress_from_status(ls.as_object().unwrap()),
            Some(json!({"completed": 1, "total": 2}))
        );

        crate::run_state_cache::evict(&run_id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A line the MCP tools gave up on (`validate_recommendation` refusing a
    /// line whose data was never loaded) reaches line_status as a failure
    /// carrying its error — never as a silent in-progress label.
    #[test]
    fn relay_surfaces_a_line_error_as_failed_status() {
        let (run_id, dir) = seed_relay_run("relay-err");

        dispatch_event(&run_id, &json!({
            "type": "line_progress", "ticker": "AAA", "status": "failed",
            "progress": "line data never loaded", "error": "line_data_not_loaded: x",
        }));

        let ls = crate::run_state_cache::read_cached_line_status(&run_id).unwrap();
        assert_eq!(ls["AAA"], json!({"status": "failed", "error": "line_data_not_loaded: x"}));

        crate::run_state_cache::evict(&run_id);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

