//! In-memory run state cache — eliminates disk I/O during parallel analysis.
//!
//! The full run state is held in memory. All reads and mutations go through
//! this cache. A background thread flushes dirty entries to disk every 2s.
//!
//! Usage:
//! - `load(data_dir, run_id)` — load from disk into cache (first access)
//! - `read(run_id)` — read cached state (no disk I/O)
//! - `patch(data_dir, run_id, mutator)` — mutate in memory, mark dirty
//! - `flush_now(run_id)` — force immediate disk write (run completion)
//! - `evict(run_id)` — flush + remove from cache

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use serde_json::Value;

struct CacheEntry {
    state: Value,
    dirty: bool,
    last_flush: Instant,
    data_dir: PathBuf,
}

struct Cache {
    entries: HashMap<String, CacheEntry>,
}

static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
static FLUSH_STARTED: OnceLock<()> = OnceLock::new();

const FLUSH_INTERVAL: Duration = Duration::from_secs(2);

fn cache() -> &'static Mutex<Cache> {
    CACHE.get_or_init(|| {
        Mutex::new(Cache {
            entries: HashMap::new(),
        })
    })
}

fn run_state_path(data_dir: &Path, run_id: &str) -> PathBuf {
    data_dir
        .join("runtime-state")
        .join(format!("{run_id}.json"))
}

/// Start the background flush thread (idempotent).
fn ensure_flush_thread() {
    FLUSH_STARTED.get_or_init(|| {
        std::thread::Builder::new()
            .name("run-state-flush".into())
            .spawn(|| loop {
                std::thread::sleep(FLUSH_INTERVAL);
                flush_dirty();
            })
            .ok();
    });
}

/// Load a run state into the cache. Returns the cached copy.
pub fn load(data_dir: &Path, run_id: &str) -> Result<Value> {
    ensure_flush_thread();
    let mut guard = cache().lock().unwrap_or_else(|p| p.into_inner());
    if let Some(entry) = guard.entries.get(run_id) {
        return Ok(entry.state.clone());
    }
    let path = run_state_path(data_dir, run_id);
    let raw = std::fs::read_to_string(&path)
        .map_err(|e| anyhow!("run_not_found:{run_id}:{e}"))?;
    let state: Value =
        serde_json::from_str(&raw).map_err(|e| anyhow!("run_state_parse_failed:{run_id}:{e}"))?;
    guard.entries.insert(
        run_id.to_string(),
        CacheEntry {
            state: state.clone(),
            dirty: false,
            last_flush: Instant::now(),
            data_dir: data_dir.to_path_buf(),
        },
    );
    Ok(state)
}

/// Mutate the cached run state. No disk I/O — flushed by background thread.
pub fn patch<F>(data_dir: &Path, run_id: &str, mutator: F) -> Result<Value>
where
    F: FnOnce(&mut Value),
{
    ensure_flush_thread();
    let mut guard = cache().lock().unwrap_or_else(|p| p.into_inner());
    if !guard.entries.contains_key(run_id) {
        // Load from disk on first access
        let path = run_state_path(data_dir, run_id);
        let raw = std::fs::read_to_string(&path)
            .map_err(|e| anyhow!("run_not_found:{run_id}:{e}"))?;
        let state: Value = serde_json::from_str(&raw)
            .map_err(|e| anyhow!("run_state_parse_failed:{run_id}:{e}"))?;
        guard.entries.insert(
            run_id.to_string(),
            CacheEntry {
                state,
                dirty: false,
                last_flush: Instant::now(),
                data_dir: data_dir.to_path_buf(),
            },
        );
    }
    let entry = match guard.entries.get_mut(run_id) {
        Some(e) => e,
        None => return Err(anyhow!("cache_entry_missing_after_load:{}", run_id)),
    };
    mutator(&mut entry.state);
    entry.dirty = true;
    Ok(entry.state.clone())
}

/// Flush all dirty entries to disk. Called by background thread.
fn flush_dirty() {
    let to_flush: Vec<(String, PathBuf, String)> = {
        let mut guard = cache().lock().unwrap_or_else(|p| p.into_inner());
        let mut batch = Vec::new();
        for (run_id, entry) in guard.entries.iter_mut() {
            if entry.dirty {
                if let Ok(s) = serde_json::to_string_pretty(&entry.state) {
                    batch.push((run_id.clone(), entry.data_dir.clone(), s));
                }
                entry.dirty = false;
                entry.last_flush = Instant::now();
            }
        }
        batch
    };
    // Write outside the lock — no contention with tool threads
    for (run_id, data_dir, serialized) in &to_flush {
        let path = run_state_path(data_dir, run_id);
        if let Err(e) = std::fs::write(&path, serialized) {
            crate::debug_log(&format!("run_state_cache: flush failed for {run_id}: {e}"));
        }
        // Update run index
        if let Ok(state) = serde_json::from_str::<Value>(serialized) {
            crate::run_index::upsert(run_id, &crate::run_index::summary_from_run_state(&state));
        }
    }
}

/// Force flush a specific run to disk immediately.
pub fn flush_now(run_id: &str) {
    let to_write = {
        let mut guard = cache().lock().unwrap_or_else(|p| p.into_inner());
        guard.entries.get_mut(run_id).and_then(|entry| {
            entry.dirty = false;
            entry.last_flush = Instant::now();
            serde_json::to_string_pretty(&entry.state)
                .ok()
                .map(|s| (entry.data_dir.clone(), s))
        })
    };
    if let Some((data_dir, serialized)) = to_write {
        let path = run_state_path(&data_dir, run_id);
        if let Err(e) = std::fs::write(&path, &serialized) {
            crate::debug_log(&format!("run_state_cache: flush_now failed for {run_id}: {e}"));
        }
        if let Ok(state) = serde_json::from_str::<Value>(&serialized) {
            crate::run_index::upsert(run_id, &crate::run_index::summary_from_run_state(&state));
        }
    }
}

/// Evict a run from cache. Flushes if dirty.
pub fn evict(run_id: &str) {
    flush_now(run_id);
    let mut guard = cache().lock().unwrap_or_else(|p| p.into_inner());
    guard.entries.remove(run_id);
}

/// Drop a run from the cache WITHOUT flushing to disk.
///
/// Use this when an authoritative write has already happened directly to the
/// disk file from outside this cache (e.g. the separate MCP-server process'
/// `finalize_report` wrote the completed report + validation_corrections +
/// completed orchestration). In that case the resident cache entry is strictly
/// staler than disk, and `evict` (which flushes first) would clobber the disk
/// state with the stale snapshot — the exact bug this avoids. After dropping,
/// the next `load`/`load_run_by_id` reads the authoritative on-disk state.
pub fn drop_without_flush(run_id: &str) {
    let mut guard = cache().lock().unwrap_or_else(|p| p.into_inner());
    guard.entries.remove(run_id);
}

// ── Line status (single writer for every `line_status` entry) ──────────────

/// Key under which synthesis progress rides in `line_status` (not a line).
pub const SYNTHESIS_LINE_KEY: &str = "__synthesis__";

/// Status string of a `line_status` value (`"done"` or `{"status": "done", …}`).
pub fn line_status_of(value: &Value) -> &str {
    value
        .as_str()
        .or_else(|| value.get("status").and_then(|s| s.as_str()))
        .unwrap_or("")
}

/// Monotonic rank of a line status within a run: in-flight (0) < failed /
/// aborted (1) < done (2). A write may never lower the rank — a done line
/// stays done even when MCP tools the model calls after `submit` (persist
/// deep news / shared insights) emit `analyzing` progress for it.
fn line_status_rank(status: &str) -> u8 {
    match status {
        "done" | "completed" => 2,
        "failed" | "aborted" => 1,
        _ => 0,
    }
}

/// `{completed, total}` for the live counter, derived from the line statuses:
/// a line counts as completed once it is done, failed or aborted. `None` when
/// no line has a status yet.
pub fn line_progress_from_status(line_status: &serde_json::Map<String, Value>) -> Option<Value> {
    let lines = line_status.iter().filter(|(ticker, _)| ticker.as_str() != SYNTHESIS_LINE_KEY);
    let (mut completed, mut total) = (0u64, 0u64);
    for (_, value) in lines {
        total += 1;
        if line_status_rank(line_status_of(value)) > 0 {
            completed += 1;
        }
    }
    (total > 0).then(|| serde_json::json!({ "completed": completed, "total": total }))
}

/// Cache a line status update. Returns `false` when the write is rejected:
/// empty ticker, or a downgrade of a line already done/failed (see
/// `line_status_rank`). Callers only push the UI event when this returns
/// `true`. A run that is not cached has no state to protect: `true`.
pub fn cache_line_status(run_id: &str, ticker: &str, value: Value) -> bool {
    write_line_status(run_id, ticker, value, false)
}

/// Explicit re-dispatch of a line (coverage reprise): the one write allowed to
/// move a terminal line back to in-flight.
pub fn reopen_line_status(run_id: &str, ticker: &str, value: Value) {
    write_line_status(run_id, ticker, value, true);
}

fn write_line_status(run_id: &str, ticker: &str, value: Value, reopen: bool) -> bool {
    if ticker.trim().is_empty() {
        crate::debug_log(&format!(
            "[line_status] run {run_id}: rejected status without ticker: {value}"
        ));
        return false;
    }
    let mut guard = cache().lock().unwrap_or_else(|p| p.into_inner());
    let Some(entry) = guard.entries.get_mut(run_id) else {
        return true;
    };
    let Some(obj) = entry.state.as_object_mut() else {
        return true;
    };
    let ls = obj
        .entry("line_status")
        .or_insert_with(|| serde_json::json!({}));
    let Some(ls_obj) = ls.as_object_mut() else {
        return true;
    };
    if !reopen {
        let current = ls_obj.get(ticker).map(line_status_of).unwrap_or("");
        if line_status_rank(line_status_of(&value)) < line_status_rank(current) {
            return false;
        }
    }
    ls_obj.insert(ticker.to_string(), value);
    entry.dirty = true;
    true
}

/// The cached state of a run when this process holds it (the active run).
/// No disk I/O; never loads a run into the cache.
pub fn read(run_id: &str) -> Option<Value> {
    let guard = cache().lock().unwrap_or_else(|p| p.into_inner());
    guard.entries.get(run_id).map(|e| e.state.clone())
}

/// Read cached line_status for a run (for polling).
pub fn read_cached_line_status(run_id: &str) -> Option<Value> {
    let guard = cache().lock().ok()?;
    guard
        .entries
        .get(run_id)
        .and_then(|e| e.state.get("line_status").cloned())
}

/// Flush pending line status updates (legacy path — delegates to flush_dirty).
pub fn flush_to_disk() {
    flush_dirty();
}

/// Remove cached data for a run (legacy alias for evict).
pub fn clear_run(run_id: &str) {
    evict(run_id);
}

/// Check if dirty entries need flushing (legacy compat).
pub fn should_flush() -> bool {
    if let Ok(guard) = cache().lock() {
        guard.entries.values().any(|e| e.dirty)
    } else {
        false
    }
}

/// Clear all in-memory cache entries. For test isolation only — do not call in production.
#[cfg(test)]
pub fn reset_cache() {
    let mut guard = cache().lock().unwrap_or_else(|p| p.into_inner());
    guard.entries.clear();
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn unique_run_id() -> String {
        format!(
            "test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        )
    }

    /// `drop_without_flush` must NOT write the stale cache snapshot over an
    /// authoritative direct-to-disk write made after the snapshot. This is the
    /// production clobber: the MCP-server process writes the finalized report to
    /// disk, then the desktop process must discard its (older) cache entry
    /// without flushing. Contrast with `evict`, which flushes first.
    #[test]
    fn drop_without_flush_preserves_direct_disk_write() {
        let dir = std::env::temp_dir().join(unique_run_id());
        std::fs::create_dir_all(dir.join("runtime-state")).unwrap();
        let run_id = unique_run_id();
        let path = run_state_path(&dir, &run_id);

        // Seed disk + load into cache (status: running).
        std::fs::write(&path, json!({ "status": "running" }).to_string()).unwrap();
        load(&dir, &run_id).unwrap();
        // Mutate in cache → dirty (the stale snapshot).
        patch(&dir, &run_id, |s| {
            s.as_object_mut().unwrap().insert("stale".into(), json!(true));
        })
        .unwrap();

        // Authoritative direct-to-disk write (simulates the finalize compose).
        std::fs::write(&path, json!({ "status": "completed" }).to_string()).unwrap();

        // Drop without flush → disk must keep the completed write.
        drop_without_flush(&run_id);
        let on_disk: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            on_disk.get("status").and_then(|v| v.as_str()),
            Some("completed"),
            "drop_without_flush must not clobber the direct-to-disk write"
        );
        assert!(
            on_disk.get("stale").is_none(),
            "the stale cache snapshot must not have been flushed"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Sanity contrast: `evict` DOES flush the dirty cache (and thus would
    /// clobber a later direct-disk write — which is exactly why finalize uses
    /// `drop_without_flush` instead).
    #[test]
    fn evict_flushes_dirty_cache_to_disk() {
        let dir = std::env::temp_dir().join(unique_run_id());
        std::fs::create_dir_all(dir.join("runtime-state")).unwrap();
        let run_id = unique_run_id();
        let path = run_state_path(&dir, &run_id);

        std::fs::write(&path, json!({ "status": "running" }).to_string()).unwrap();
        load(&dir, &run_id).unwrap();
        patch(&dir, &run_id, |s| {
            s.as_object_mut().unwrap().insert("cached".into(), json!(true));
        })
        .unwrap();

        evict(&run_id);
        let on_disk: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(on_disk.get("cached").and_then(|v| v.as_bool()), Some(true));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Seed a cached run (empty line_status) and return (dir, run_id).
    fn seed_cached_run() -> (PathBuf, String) {
        let dir = std::env::temp_dir().join(unique_run_id());
        std::fs::create_dir_all(dir.join("runtime-state")).unwrap();
        let run_id = unique_run_id();
        std::fs::write(run_state_path(&dir, &run_id), json!({ "line_status": {} }).to_string()).unwrap();
        load(&dir, &run_id).unwrap();
        (dir, run_id)
    }

    fn cached_status(run_id: &str, ticker: &str) -> Value {
        read_cached_line_status(run_id).unwrap().get(ticker).cloned().unwrap_or(Value::Null)
    }

    /// Prod run 01a297f73f6e: MCP tools called AFTER `submit` (persist shared
    /// insights / deep news) emitted `analyzing` progress that overwrote the
    /// terminal `done` — the run ended with 0 lines done and the live counter
    /// stuck at 0/21. A done line must stay done.
    #[test]
    fn line_status_done_is_not_downgraded_by_later_progress() {
        let (dir, run_id) = seed_cached_run();
        assert!(cache_line_status(&run_id, "EQS", json!({"status": "analyzing", "progress": "loading context…"})));
        assert!(cache_line_status(&run_id, "EQS", json!({"status": "done"})));
        assert!(!cache_line_status(&run_id, "EQS", json!({"status": "analyzing", "progress": "caching deep news…"})));
        assert!(!cache_line_status(&run_id, "EQS", json!({"status": "failed", "error": "late"})));
        assert_eq!(cached_status(&run_id, "EQS"), json!({"status": "done"}));
        evict(&run_id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn line_status_failed_is_kept_against_progress_but_superseded_by_done() {
        let (dir, run_id) = seed_cached_run();
        assert!(cache_line_status(&run_id, "VU", json!({"status": "failed", "error": "boom"})));
        assert!(!cache_line_status(&run_id, "VU", json!({"status": "analyzing", "progress": "thinking…"})));
        assert!(cache_line_status(&run_id, "VU", json!({"status": "done"})));
        assert_eq!(cached_status(&run_id, "VU"), json!({"status": "done"}));
        evict(&run_id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The coverage reprise explicitly re-dispatches a missing (failed) line:
    /// that — and only that — may move a terminal line back to analyzing.
    #[test]
    fn reopen_line_status_is_the_only_way_back_from_terminal() {
        let (dir, run_id) = seed_cached_run();
        assert!(cache_line_status(&run_id, "VU", json!({"status": "failed", "error": "boom"})));
        reopen_line_status(&run_id, "VU", json!({"status": "analyzing", "progress": "re-analyse couverture…"}));
        assert_eq!(cached_status(&run_id, "VU")["status"], json!("analyzing"));
        assert!(cache_line_status(&run_id, "VU", json!({"status": "analyzing", "progress": "loading context…"})));
        evict(&run_id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An event without a ticker (malformed `get_line_data` line_id) must not
    /// create a phantom `""` line that inflates the live total.
    #[test]
    fn line_status_with_empty_ticker_is_rejected() {
        let (dir, run_id) = seed_cached_run();
        assert!(!cache_line_status(&run_id, "", json!({"status": "analyzing", "progress": "loading context…"})));
        assert!(read_cached_line_status(&run_id).unwrap().as_object().unwrap().is_empty());
        evict(&run_id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn line_progress_counts_only_real_lines_in_terminal_state() {
        let ls = json!({
            "A": {"status": "done"},
            "B": "failed",
            "C": "aborted",
            "D": {"status": "analyzing", "progress": "thinking…"},
            "__synthesis__": {"status": "generating", "progress": "…"},
        });
        assert_eq!(line_progress_from_status(ls.as_object().unwrap()), Some(json!({"completed": 3, "total": 4})));
        assert_eq!(line_progress_from_status(&serde_json::Map::new()), None);
    }
}

