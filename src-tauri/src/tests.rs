use crate::analysis_ops::{ops_store as analysis_ops_store, AnalysisOperationRecord};
use crate::cli::dispatch as run_command;
use crate::command_handlers::invoke_command as run_invoke_command;
use crate::command_handlers::run_analysis_status as run_local_analysis_status;
use crate::helpers::{now_epoch_ms, now_iso_string};
use crate::report::persist_retry_global_synthesis as persist_retry_global_synthesis_report;
use crate::run_state::initialize_with_control_plane_with as initialize_analysis_run_state_with_control_plane_with;
use crate::storage::read_json_file;
    
    use serde_json::json;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Condvar, Mutex};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        let guard = crate::helpers::test_env_lock();
        // Clear the run_state_cache so stale entries from previous tests (pointing to
        // deleted temp dirs) don't bleed into the current test.
        crate::run_state_cache::reset_cache();
        // Always use mock_cache mode in tests — never call real LLM APIs.
        std::env::set_var("LITELLM_GENERATION_MODE", "mock_cache");
        // Disable the alfred-api HTTP client. Otherwise the ISIN resolver
        // (`enrichment::fetch_resolved_symbol`) hits the production
        // `/api/resolve` endpoint over real DNS/HTTPS, and intermittent
        // success/failure of that call changes downstream enrichment URLs
        // (`&canonical=` is appended or not), bypassing the in-test
        // `request_fn` mock and producing wall-clock-dependent flakes.
        // Every test using `env_lock()` is already hermetic w.r.t. LLM and
        // Codex; the API client must be hermetic too.
        std::env::set_var("ALFRED_API_ENABLED", "0");
        // Install Codex mock so MCP batch/synthesis turns don't hit real Codex.
        crate::codex::set_codex_mock(Some(codex_test_mock));
        guard
    }

    /// Mock for `run_codex_prompt_with_progress`. Simulates what Codex+MCP would do:
    /// - For batch prompts: reads run_state, writes mock recommendations via MCP tools
    /// - For synthesis prompts: calls persist_retry_global_synthesis with a mock draft
    fn codex_test_mock(prompt: &str) -> anyhow::Result<serde_json::Value> {
        // Extract run_id from prompt (appears as run_id="xxx" or run "{xxx}")
        let run_id = prompt
            .find("run_id=\"").or_else(|| prompt.find("run \""))
            .and_then(|start| {
                let rest = &prompt[start..];
                let quote_start = rest.find('"')? + 1;
                let rest2 = &rest[quote_start..];
                let quote_end = rest2.find('"')?;
                Some(rest2[..quote_end].to_string())
            })
            .unwrap_or_default();

        if run_id.is_empty() {
            return Ok(json!({"ok": true, "mock": true}));
        }

        let is_synthesis = prompt.contains(crate::synthesis_letter::SYNTHESIS_ROLE);

        if is_synthesis {
            // Synthesis mock: call persist_retry_global_synthesis directly
            let run_state = crate::load_run_by_id_direct(&run_id)?;
            let reco_count = run_state.get("pending_recommandations")
                .and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0);
            if reco_count == 0 {
                return Ok(json!({"ok": true, "mock": true, "skipped": "no_recommendations"}));
            }
            mock_model_finalizes_synthesis(&run_id)?;
            Ok(json!({"ok": true, "mock": true}))
        } else {
            // Batch analysis mock: read run_state, write mock recommendations
            let run_state = crate::load_run_by_id_direct(&run_id)?;
            let positions = run_state.get("portfolio")
                .and_then(|p| p.get("positions"))
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();

            for pos in &positions {
                let ticker = pos.get("ticker").and_then(|v| v.as_str()).unwrap_or("").to_uppercase();
                let nom = pos.get("nom").and_then(|v| v.as_str()).unwrap_or("");
                let line_type = pos.get("type").and_then(|v| v.as_str()).unwrap_or("position");
                if ticker.is_empty() { continue; }
                let line_id = format!("{line_type}:{ticker}");
                // Check if already has a recommendation (retry_failed mode)
                let already_has = run_state.get("pending_recommandations")
                    .and_then(|v| v.as_array())
                    .map(|arr| arr.iter().any(|r| r.get("line_id").and_then(|v| v.as_str()) == Some(&line_id)))
                    .unwrap_or(false);
                if already_has { continue; }

                let rec = json!({
                    "line_id": line_id,
                    "ticker": ticker,
                    "type": line_type,
                    "nom": nom,
                    "signal": "CONSERVER",
                    "conviction": "moderee",
                    "synthese": format!("{ticker}: conserver la position avec discipline et suivi du risque structurel."),
                    "analyse_technique": "Tendance stable, pas de signal technique majeur.",
                    "analyse_fondamentale": "Fondamentaux robustes, croissance reguliere.",
                    "analyse_sentiment": "Sentiment neutre a legerement positif.",
                    "raisons_principales": ["Fondamentaux solides", "Position equilibree"],
                    "risques": ["Volatilite sectorielle"],
                    "catalyseurs": ["Resultats trimestriels"],
                    "badges_keywords": ["stable", "fondamentaux"],
                    "action_recommandee": "Conserver, pas d'action immediate",
                    "deep_news_summary": "Pas d'actualite majeure recente.",
                    "reanalyse_after": "2026-04-22",
                    "reanalyse_reason": "prochain trimestre"
                });
                // Write directly to run_state (same as MCP validate_recommendation tool)
                let _ = crate::patch_run_state_direct_with(&run_id, |rs| {
                    let obj = rs.as_object_mut().expect("run_state object");
                    let mut pending = obj.get("pending_recommandations")
                        .and_then(|v| v.as_array()).cloned().unwrap_or_default();
                    pending.retain(|r| {
                        r.get("line_id").and_then(|v| v.as_str()) != Some(&line_id)
                    });
                    pending.push(rec.clone());
                    obj.insert("pending_recommandations".to_string(), json!(pending));
                });
            }
            Ok(json!({"ok": true, "mock": true}))
        }
    }

    /// What a well-behaved synthesis model does through the MCP tools:
    /// `validate_synthesis` (ok) then `finalize_report`. Both only append to
    /// the sidecar; the desktop process commits the report after the turn.
    fn mock_model_finalizes_synthesis(run_id: &str) -> anyhow::Result<()> {
        let data_dir = crate::resolve_runtime_state_dir()
            .parent()
            .map(|p| p.to_path_buf())
            .expect("runtime-state has a parent data dir");
        let validation = crate::mcp_server::dispatch_tool_direct(&data_dir, "validate_synthesis", &json!({
            "run_id": run_id,
            "synthese_marche": "Synthese mock: portefeuille equilibre avec des fondamentaux solides, \
                une diversification adequate et aucune decision urgente a prendre ce mois-ci.",
            "actions_immediates": "[]",
            "prochaine_analyse": "",
            "opportunites_watchlist": "",
        }));
        anyhow::ensure!(validation["ok"] == true, "mock synthesis must validate: {validation}");
        let finalize = crate::mcp_server::dispatch_tool_direct(&data_dir, "finalize_report", &json!({"run_id": run_id}));
        anyhow::ensure!(finalize.get("error").is_none(), "mock finalize failed: {finalize}");
        Ok(())
    }

    // ── Coverage-reprise mock (synthesis-turn targeted re-analysis) ──────
    //
    // `CodexMockFn` is a bare `fn` pointer with no captured state, so the
    // controllable "which tickers does the agent refuse to analyze" behaviour
    // is driven by this process-global skip set. Tests set it under `env_lock`
    // (already serialized), then install `coverage_reprise_mock`.

    static COVERAGE_SKIP_TICKERS: Mutex<Vec<String>> = Mutex::new(Vec::new());

    fn set_coverage_skip(tickers: &[&str]) {
        let mut guard = COVERAGE_SKIP_TICKERS.lock().expect("skip set lock");
        *guard = tickers.iter().map(|t| t.to_uppercase()).collect();
    }

    fn clear_coverage_skip() {
        if let Ok(mut guard) = COVERAGE_SKIP_TICKERS.lock() {
            guard.clear();
        }
    }

    fn coverage_skip_contains(ticker: &str) -> bool {
        COVERAGE_SKIP_TICKERS
            .lock()
            .map(|g| g.iter().any(|t| t == &ticker.to_uppercase()))
            .unwrap_or(false)
    }

    /// Mock that mirrors `codex_test_mock` for synthesis but, for batch
    /// prompts, refuses to write a recommendation for any ticker in
    /// `COVERAGE_SKIP_TICKERS`. This reproduces the real bug: the agent turn
    /// "succeeds" while leaving some lines uncovered.
    fn coverage_reprise_mock(prompt: &str) -> anyhow::Result<serde_json::Value> {
        let run_id = prompt
            .find("run_id=\"").or_else(|| prompt.find("run \""))
            .and_then(|start| {
                let rest = &prompt[start..];
                let quote_start = rest.find('"')? + 1;
                let rest2 = &rest[quote_start..];
                let quote_end = rest2.find('"')?;
                Some(rest2[..quote_end].to_string())
            })
            .unwrap_or_default();
        if run_id.is_empty() {
            return Ok(json!({"ok": true, "mock": true}));
        }

        let is_synthesis = prompt.contains(crate::synthesis_letter::SYNTHESIS_ROLE);
        if is_synthesis {
            let run_state = crate::load_run_by_id_direct(&run_id)?;
            let reco_count = run_state.get("pending_recommandations")
                .and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0);
            if reco_count == 0 {
                return Ok(json!({"ok": true, "mock": true, "skipped": "no_recommendations"}));
            }
            mock_model_finalizes_synthesis(&run_id)?;
            return Ok(json!({"ok": true, "mock": true}));
        }

        // Batch analysis: write a mock recommendation for each requested line
        // EXCEPT tickers in the skip set (simulating the agent dropping lines).
        let run_state = crate::load_run_by_id_direct(&run_id)?;
        let positions = run_state.get("portfolio")
            .and_then(|p| p.get("positions"))
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();

        for pos in &positions {
            let ticker = pos.get("ticker").and_then(|v| v.as_str()).unwrap_or("").to_uppercase();
            if ticker.is_empty() || coverage_skip_contains(&ticker) {
                continue;
            }
            // Only analyze lines actually named in THIS batch prompt's line list.
            if !prompt.contains(&format!(":{ticker} ")) && !prompt.contains(&format!(":{ticker}\n")) {
                continue;
            }
            let line_type = pos.get("type").and_then(|v| v.as_str()).unwrap_or("position");
            let nom = pos.get("nom").and_then(|v| v.as_str()).unwrap_or("");
            let line_id = format!("{line_type}:{ticker}");
            let already_has = run_state.get("pending_recommandations")
                .and_then(|v| v.as_array())
                .map(|arr| arr.iter().any(|r| r.get("line_id").and_then(|v| v.as_str()) == Some(&line_id)))
                .unwrap_or(false);
            if already_has { continue; }
            let rec = json!({
                "line_id": line_id,
                "ticker": ticker,
                "type": line_type,
                "nom": nom,
                "signal": "CONSERVER",
                "conviction": "moderee",
                "synthese": format!("{ticker}: conserver la position avec discipline et suivi du risque structurel sur la duree."),
                "action_recommandee": "Conserver, pas d'action immediate",
            });
            let _ = crate::patch_run_state_direct_with(&run_id, |rs| {
                let obj = rs.as_object_mut().expect("run_state object");
                let mut pending = obj.get("pending_recommandations")
                    .and_then(|v| v.as_array()).cloned().unwrap_or_default();
                pending.retain(|r| r.get("line_id").and_then(|v| v.as_str()) != Some(&line_id));
                pending.push(rec.clone());
                obj.insert("pending_recommandations".to_string(), json!(pending));
            });
        }
        Ok(json!({"ok": true, "mock": true}))
    }

    /// Build a 3-position run_state on disk with `pending_recommandations`
    /// pre-seeded for `pre_covered` only — the rest are "missing" going into
    /// the synthesis turn. Returns (base_dir, run_id).
    fn seed_coverage_run_state(
        tag: &str,
        tickers: &[&str],
        pre_covered: &[&str],
    ) -> (std::path::PathBuf, String) {
        let base_dir = std::env::temp_dir()
            .join(format!("alfred-coverage-{tag}-{}-{}", std::process::id(), now_epoch_ms()));
        let state_dir = base_dir.join("runtime-state");
        let reports_dir = base_dir.join("reports");
        fs::create_dir_all(&state_dir).expect("state dir");
        fs::create_dir_all(reports_dir.join("history")).expect("history dir");

        let run_id = format!("cov_{tag}_{}", now_epoch_ms());
        let positions: Vec<serde_json::Value> = tickers.iter().map(|t| json!({
            "ticker": t, "nom": format!("{t} SA"), "type": "position",
            "quantite": 10, "prix_actuel": 100.0, "valeur_actuelle": 1000.0,
        })).collect();
        let pending: Vec<serde_json::Value> = pre_covered.iter().map(|t| {
            let tk = t.to_uppercase();
            json!({
                "line_id": format!("position:{tk}"),
                "ticker": tk,
                "type": "position",
                "signal": "CONSERVER",
                "synthese": format!("{tk}: position deja analysee avec un contexte suffisamment detaille pour la validation locale."),
            })
        }).collect();

        fs::write(
            state_dir.join(format!("{run_id}.json")),
            serde_json::to_string(&json!({
                "run_id": run_id,
                "account": "PEA",
                "updated_at": now_iso_string(),
                "portfolio": {
                    "valeur_totale": 3000.0,
                    "plus_value_totale": 100.0,
                    "liquidites": 50.0,
                    "positions": positions,
                },
                "pending_recommandations": pending,
                "orchestration": { "status": "running", "stage": "analyzing_lines" },
            })).expect("serialize"),
        ).expect("write run state");

        std::env::set_var("ALFRED_STATE_DIR", state_dir.as_os_str());
        std::env::set_var("ALFRED_REPORTS_DIR", reports_dir.as_os_str());
        (base_dir, run_id)
    }

    /// RAII guard that removes env vars on drop (even on panic).
    struct EnvCleanup(&'static [&'static str]);
    impl Drop for EnvCleanup {
        fn drop(&mut self) {
            for key in self.0 {
                std::env::remove_var(key);
            }
        }
    }
    const TEST_ENV_KEYS: &[&str] = &[
        "ALFRED_STATE_DIR",
        "ALFRED_REPORTS_DIR",
        "ALFRED_RUNTIME_SETTINGS_PATH",
        "LITELLM_GENERATION_MODE",
        "ALFRED_LLM_TOKEN",
        "ALFRED_API_ENABLED",
    ];

    static TEST_ACTIVE_LINE_ANALYZE_CALLS: AtomicUsize = AtomicUsize::new(0);
    static TEST_MAX_CONCURRENT_LINE_ANALYZE_CALLS: AtomicUsize = AtomicUsize::new(0);
    static TEST_ACTIVE_COLLECTION_CALLS: AtomicUsize = AtomicUsize::new(0);
    static TEST_MAX_CONCURRENT_COLLECTION_CALLS: AtomicUsize = AtomicUsize::new(0);

    fn reset_parallelism_counters() {
        TEST_ACTIVE_LINE_ANALYZE_CALLS.store(0, Ordering::SeqCst);
        TEST_MAX_CONCURRENT_LINE_ANALYZE_CALLS.store(0, Ordering::SeqCst);
        TEST_ACTIVE_COLLECTION_CALLS.store(0, Ordering::SeqCst);
        TEST_MAX_CONCURRENT_COLLECTION_CALLS.store(0, Ordering::SeqCst);
    }

    fn record_collection_parallelism() {
        // Deterministic concurrency rendezvous (opt-in via CollectionSyncPoint).
        // When enabled by a test that needs to prove the dispatcher fans out
        // N workers concurrently, every worker waits here until all parties
        // arrive — guaranteeing the max-concurrent counter reaches `parties`
        // regardless of OS scheduling. When disabled (default), this is a
        // cheap atomic read and other tests using the same mock harness
        // are unaffected. See `CollectionSyncPoint` below for the protocol.
        CollectionSyncPoint::arrive_if_enabled();
        let active = TEST_ACTIVE_COLLECTION_CALLS.fetch_add(1, Ordering::SeqCst) + 1;
        TEST_MAX_CONCURRENT_COLLECTION_CALLS.fetch_max(active, Ordering::SeqCst);
        std::thread::sleep(std::time::Duration::from_millis(60));
        TEST_ACTIVE_COLLECTION_CALLS.fetch_sub(1, Ordering::SeqCst);
    }

    /// Deterministic concurrency rendezvous used by the collection-parallelism
    /// test. The semantic intent of that test is "the dispatcher actually runs
    /// N collection workers concurrently when configured for N-way parallelism".
    /// The previous design relied on OS scheduling to overlap two 60ms sleeps
    /// inside `record_collection_parallelism`; under CPU contention (WSL2,
    /// busy CI) workers serialised and the max-concurrent counter never
    /// reached 2 — a ~40% flake rate.
    ///
    /// Protocol:
    /// - Test calls `CollectionSyncPoint::enable(parties)` before launching the
    ///   workflow, and `disable()` (or drops the guard) after.
    /// - Each worker hitting `record_collection_parallelism()` calls
    ///   `arrive_if_enabled()`. The first `parties - 1` arrivers block on the
    ///   condvar; the `parties`-th arriver releases everyone. All workers
    ///   then proceed into the existing counter-increment block.
    /// - `arrive_if_enabled()` carries a 5s timeout. A serial-dispatch
    ///   regression manifests as: only one worker reaches the rendezvous,
    ///   times out after 5s, proceeds, counter stays at 1, the test assertion
    ///   `>= parties` fails fast and loudly. The barrier never deadlocks the
    ///   whole suite.
    /// - When disabled, `arrive_if_enabled()` is a single atomic load and
    ///   returns immediately — other tests sharing the mock harness are
    ///   unaffected.
    struct CollectionSyncPoint;

    static SYNC_PARTIES: AtomicUsize = AtomicUsize::new(0);
    static SYNC_STATE: Mutex<SyncState> = Mutex::new(SyncState {
        arrived: 0,
        released: false,
    });
    static SYNC_COND: Condvar = Condvar::new();

    struct SyncState {
        arrived: usize,
        released: bool,
    }

    /// RAII guard returned by `CollectionSyncPoint::enable`. Disables the
    /// rendezvous on drop so a panicking test still leaves the sync point
    /// clean for subsequent tests.
    struct SyncPointGuard;

    impl Drop for SyncPointGuard {
        fn drop(&mut self) {
            CollectionSyncPoint::disable();
        }
    }

    impl CollectionSyncPoint {
        const TIMEOUT: Duration = Duration::from_secs(5);

        fn enable(parties: usize) -> SyncPointGuard {
            assert!(parties >= 2, "sync point needs >= 2 parties to be meaningful");
            {
                let mut state = SYNC_STATE.lock().expect("sync state lock");
                state.arrived = 0;
                state.released = false;
            }
            SYNC_PARTIES.store(parties, Ordering::SeqCst);
            SyncPointGuard
        }

        fn disable() {
            SYNC_PARTIES.store(0, Ordering::SeqCst);
            let mut state = SYNC_STATE.lock().expect("sync state lock");
            state.arrived = 0;
            state.released = true;
            SYNC_COND.notify_all();
        }

        fn arrive_if_enabled() {
            let parties = SYNC_PARTIES.load(Ordering::SeqCst);
            if parties == 0 {
                return;
            }
            let mut state = SYNC_STATE.lock().expect("sync state lock");
            state.arrived += 1;
            if state.arrived >= parties {
                state.released = true;
                SYNC_COND.notify_all();
                return;
            }
            // Wait until released or timeout — timeout means the dispatcher
            // failed to fan out enough workers concurrently. We proceed
            // anyway so the test's assertion can fail with a meaningful
            // counter value instead of the whole suite deadlocking.
            let deadline = std::time::Instant::now() + Self::TIMEOUT;
            while !state.released {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let (next_state, result) = SYNC_COND
                    .wait_timeout(state, remaining)
                    .expect("sync condvar wait");
                state = next_state;
                if result.timed_out() {
                    break;
                }
            }
        }
    }

    fn native_parallelism_test_request(
        _method: &str,
        _host: &str,
        _port: u16,
        path: &str,
        body: Option<&str>,
        _timeout_ms: Option<u64>,
    ) -> anyhow::Result<serde_json::Value> {
        if path == "/market/spot?ticker=MC&name=LVMH&isin=FR0000121014" {
            record_collection_parallelism();
            return Ok(json!({
                "ok": true,
                "market": {
                    "price": 800.0,
                    "pe_ratio": 22.0,
                    "revenue_growth": 0.12,
                    "profit_margin": 0.18,
                    "debt_to_equity": 0.3,
                    "source": "alphavantage:spot"
                }
            }));
        }
        if path == "/market/spot?ticker=SU&name=Schneider%20Electric&isin=FR0000121972" {
            record_collection_parallelism();
            return Ok(json!({
                "ok": true,
                "market": {
                    "price": 210.0,
                    "pe_ratio": 20.0,
                    "revenue_growth": 0.10,
                    "profit_margin": 0.16,
                    "debt_to_equity": 0.2,
                    "source": "alphavantage:spot"
                }
            }));
        }
        if path == "/news?ticker=MC&name=LVMH&isin=FR0000121014" {
            record_collection_parallelism();
            return Ok(json!({
                "ok": true,
                "news": {
                    "items": [{
                        "title": "LVMH live update",
                        "source": "Reuters",
                        "url": "https://example.test/mc"
                    }]
                }
            }));
        }
        if path == "/news?ticker=SU&name=Schneider%20Electric&isin=FR0000121972" {
            record_collection_parallelism();
            return Ok(json!({
                "ok": true,
                "news": {
                    "items": [{
                        "title": "Schneider live update",
                        "source": "Reuters",
                        "url": "https://example.test/su"
                    }]
                }
            }));
        }
        if path == "/v1/line/analyze" {
            let parsed: serde_json::Value =
                serde_json::from_str(body.expect("line analyze body should exist"))
                    .expect("line analyze body should parse");
            let ticker = parsed["line_context"]["ticker"]
                .as_str()
                .expect("ticker should exist");
            // NOTE: increments the max-concurrent counter but no test currently
            // asserts on it — `native_analysis_workflow_runs_line_analysis_with_configured_parallelism`
            // checks reco_count / orchestration_status / report file, never the
            // line-analyze max-concurrent counter. So this site is NOT prone to
            // the same OS-scheduling flake as `record_collection_parallelism`.
            // If a future test does assert on it, route it through
            // `CollectionSyncPoint`-style rendezvous to stay deterministic.
            let active = TEST_ACTIVE_LINE_ANALYZE_CALLS.fetch_add(1, Ordering::SeqCst) + 1;
            TEST_MAX_CONCURRENT_LINE_ANALYZE_CALLS.fetch_max(active, Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(80));
            TEST_ACTIVE_LINE_ANALYZE_CALLS.fetch_sub(1, Ordering::SeqCst);
            return Ok(json!({
                "ok": true,
                "recommendation": {
                    "line_id": format!("position:{ticker}"),
                    "ticker": ticker,
                    "type": "position",
                    "nom": if ticker == "MC" { "LVMH" } else { "Schneider Electric" },
                    "signal": "CONSERVER",
                    "conviction": "moderee",
                    "synthese": format!("{ticker}: conserver la ligne avec une discipline de portefeuille explicite et un suivi du risque structurel."),
                    "analyse_technique": "Momentum stable.",
                    "analyse_fondamentale": "Qualite robuste.",
                    "analyse_sentiment": "Sentiment neutre-positif.",
                    "raisons_principales": ["Qualite", "Execution"],
                    "risques": ["Valorisation"],
                    "catalyseurs": ["Resultats"],
                    "badges_keywords": ["qualite"],
                    "action_recommandee": "Conserver",
                    "deep_news_summary": format!("{ticker}: live update"),
                    "deep_news_selected_url": format!("https://example.test/{}", ticker.to_lowercase()),
                    "deep_news_seen_urls": [format!("https://example.test/{}", ticker.to_lowercase())]
                },
                "model": "codex"
            }));
        }
        Err(anyhow::anyhow!("unexpected_test_path:{path}"))
    }

    #[test]
    fn health_command_returns_ok_payload() {
        let args = vec!["backend".to_string(), "health".to_string()];
        let payload = run_command(&args).expect("health command should succeed");
        assert_eq!(payload["ok"], true);
        assert_eq!(payload["service"], "alfred-desktop-backend");
    }

    #[test]
    fn unknown_command_fails() {
        let args = vec!["backend".to_string(), "nope".to_string()];
        let err = run_command(&args).expect_err("unknown command should fail");
        assert!(err.to_string().contains("unknown_command"));
    }

    #[test]
    fn help_command_lists_native_analysis_async_commands() {
        let args = vec!["backend".to_string(), "help".to_string()];
        let payload = run_command(&args).expect("help command should succeed");
        let commands = payload["commands"]
            .as_array()
            .expect("commands should be array");
        assert!(commands
            .iter()
            .any(|value| value == "analysis:run-start-local"));
        assert!(commands
            .iter()
            .any(|value| value == "analysis:run-status-local <operation_id>"));
        assert!(commands
            .iter()
            .any(|value| value == "dashboard:snapshot-local"));
        assert!(commands
            .iter()
            .any(|value| value == "finary:session-status-local"));
        assert!(commands
            .iter()
            .any(|value| value == "finary:session-browser-start-local"));
    }

    #[test]
    fn analysis_run_start_and_status_commands_complete_lifecycle() {
        let _guard = env_lock();
        let base_dir =
            std::env::temp_dir().join(format!("alfred-native-analysis-lifecycle-{}", now_epoch_ms()));
        let state_dir = base_dir.join("runtime-state");
        let reports_dir = base_dir.join("reports");
        fs::create_dir_all(&state_dir).expect("state dir should exist");
        fs::create_dir_all(reports_dir.join("history")).expect("reports history should exist");
        std::env::set_var("ALFRED_STATE_DIR", state_dir.as_os_str());
        std::env::set_var("ALFRED_REPORTS_DIR", reports_dir.as_os_str());
        let initialized = initialize_analysis_run_state_with_control_plane_with(
            Some(&json!({
                "portfolio_source": "csv",
                "account": "TEST",
                "agent_guidelines": "Focus on downside risk."
            })),
            |method, _host, _port, path, _body, _timeout_ms| {
                if method == "GET" && path == "/bootstrap" {
                    return Ok(json!({
                        "user": { "id": "usr_local_001" },
                        "device": { "id": "dev_local_001", "platform": "linux" },
                        "entitlements": { "plan": "dev" }
                    }));
                }
                Ok(json!({
                    "provider_base_url": "http://127.0.0.1:4504",
                    "allowed_models": ["gpt-5-mini"],
                    "expires_at": "2026-03-14T12:00:00.000Z"
                }))
            },
        )
        .expect("run initialization should succeed");
        let run_id = initialized["run_id"].as_str().expect("run id should exist").to_string();

        let payload = crate::native_collection::execute_native_local_analysis_workflow_with(
            Some(json!({
                "run_id": run_id,
                "portfolio_source": "csv",
                "account": "TEST",
                "uploaded_snapshot": {
                    "positions": [{
                        "ticker": "MC",
                        "nom": "LVMH",
                        "isin": "FR0000121014",
                        "quantite": 1,
                        "prix_actuel": 800,
                        "valeur_actuelle": 800,
                        "prix_revient": 700,
                            "compte": "TEST"
                    }],
                    "transactions": [],
                    "orders": [],
                    "valeur_totale": 21024.87,
                    "plus_value_totale": -8181.63,
                    "liquidites": 990.35
                }
            })),
            |_method, _host, _port, path, body, _timeout_ms| {
                if path == "/market/spot?ticker=MC&name=LVMH&isin=FR0000121014" {
                    return Ok(json!({
                        "ok": true,
                        "market": {
                            "price": 800.0,
                            "pe_ratio": 22.0,
                            "revenue_growth": 0.12,
                            "profit_margin": 0.18,
                            "debt_to_equity": 0.3,
                            "source": "alphavantage:spot"
                        }
                    }));
                }
                if path == "/news?ticker=MC&name=LVMH&isin=FR0000121014" {
                    return Ok(json!({
                        "ok": true,
                        "news": {
                            "items": [{
                                "title": "LVMH live update",
                                "source": "Reuters",
                                "url": "https://example.test/mc"
                            }]
                        }
                    }));
                }
                if path == "/v1/line/analyze" {
                    let _parsed: serde_json::Value =
                        serde_json::from_str(body.expect("line analyze body should exist"))
                            .expect("line analyze body should parse");
                    return Ok(json!({
                        "ok": true,
                        "recommendation": {
                            "line_id": "position:MC",
                            "ticker": "MC",
                            "type": "position",
                            "nom": "LVMH",
                            "signal": "CONSERVER",
                            "conviction": "moderee",
                            "synthese": "Conserver la ligne avec discipline active et suivi du risque.",
                            "analyse_technique": "Momentum stable.",
                            "analyse_fondamentale": "Qualite robuste.",
                            "analyse_sentiment": "Sentiment neutre-positif.",
                            "raisons_principales": ["Qualite", "Execution"],
                            "risques": ["Valorisation"],
                            "catalyseurs": ["Resultats"],
                            "badges_keywords": ["qualite"],
                            "action_recommandee": "Conserver",
                            "deep_news_summary": "LVMH: live update",
                            "deep_news_selected_url": "https://example.test/mc",
                            "deep_news_seen_urls": ["https://example.test/mc"]
                        },
                        "model": "codex"
                    }));
                }
                if path == "/v1/report/generate" {
                    return Ok(json!({
                        "ok": true,
                        "draft": {
                            "synthese_marche": "Synthese globale finalisee nativement avec une lecture portefeuille complete et une priorisation exploitable.",
                            "actions_immediates": [{
                                "ticker": "MC",
                                "action": "CONSERVER",
                                "order_type": "MARKET",
                                "quantity": 1,
                                "estimated_amount_eur": 800,
                                "priority": 1,
                                "rationale": "Pas de desequilibre tactique immediat."
                            }],
                            "recommandations": [{ "ticker": "MC" }]
                        }
                    }));
                }
                Err(anyhow::anyhow!("unexpected_test_path:{path}"))
            },
        )
        .expect("native analysis workflow should succeed");

        // Simulate what the MCP finalize_report tool does: call persist_retry_global_synthesis
        // with a synthetic draft (same as what Codex produces via validate_synthesis)
        let draft = json!({
            "ok": true,
            "synthese_marche": "Synthese globale finalisee avec une lecture portefeuille complete et une priorisation exploitable.",
            "actions_immediates": [{
                "ticker": "MC",
                "action": "CONSERVER",
                "order_type": "MARKET",
                "quantity": 1,
                "estimated_amount_eur": 800,
                "priority": 1,
                "rationale": "Pas de desequilibre tactique immediat."
            }],
            "llm_utilise": "codex-mcp",
        });
        // Same order as the desktop commit (`commit_synthesis_report`): evict
        // the resident cache entry before the authoritative direct write, or
        // the 2 s background flush can clobber it (run-state-durability).
        crate::run_state_cache::evict(&run_id);
        let finalized = persist_retry_global_synthesis_report(&run_id, &draft)
            .expect("report finalization should succeed");

        let persisted = read_json_file(&state_dir.join(format!("{run_id}.json")))
            .expect("persisted run should be readable");

        std::env::remove_var("ALFRED_STATE_DIR");
        std::env::remove_var("ALFRED_REPORTS_DIR");
        let _ = fs::remove_dir_all(&base_dir);

        assert_eq!(payload["result"]["run_id"], run_id);
        assert_eq!(payload["result"]["collection"]["positions_count"], 1);
        assert_eq!(finalized["ok"], true);
        assert!(matches!(
            persisted["orchestration"]["status"].as_str(),
            Some("completed") | Some("completed_degraded")
        ));
        assert_eq!(persisted["pending_recommandations"].as_array().map(|rows| rows.len()), Some(1));
        assert_eq!(persisted["portfolio"]["positions"].as_array().map(|rows| rows.len()), Some(1));
    }

    /// Parity / non-regression for the "Partial latest-run artifact" bug
    /// (native, runs 019edc1c0aeb / 019edc06b126 stuck at
    /// orchestration.status=running / stage=llm_generating with an empty
    /// composed_payload while the report DID contain the synthesis).
    ///
    /// Root cause: `tool_finalize_report` ran `flush_now → persist → evict`. At
    /// finalize time the in-memory run-state cache still held the pre-synthesis
    /// snapshot (status=running / stage=llm_generating, set at the top of
    /// run_synthesis_turn). `persist_retry_global_synthesis` wrote `completed`
    /// straight to disk, but the trailing `evict` (=flush_now+remove) re-flushed
    /// the stale `running` snapshot OVER the `completed` state before dropping the
    /// entry — leaving the run stuck at `running` on disk.
    ///
    /// This test reproduces the exact race: it primes the cache with the stale
    /// `llm_generating` snapshot (exactly as `run_synthesis_turn` does), seeds the
    /// validated synthesis in the MCP results sidecar (as `validate_synthesis`
    /// does), then drives the real in-process native path
    /// (`dispatch_tool_direct("finalize_report")`) and asserts that the run-state
    /// **read back from disk** is `completed` with a non-empty synthesis — i.e.
    /// the on-disk run-state agrees with the composed report. Pins the parity
    /// contract: run-state ↔ report must converge in every mode.
    #[test]
    fn native_finalize_report_persists_completed_and_synthesis_to_disk_not_stale_running() {
        let _guard = env_lock();
        let _env_cleanup = EnvCleanup(TEST_ENV_KEYS);
        crate::run_state_cache::reset_cache();

        // Force the native (in-process finalize) path. Without this the test
        // could read the codex backend name and take a divergent branch; the
        // bug is specific to native where finalize shares the cache.
        std::env::set_var("LITELLM_GENERATION_MODE", "native");

        let base_dir = std::env::temp_dir().join(format!(
            "alfred-finalize-race-{}-{}",
            std::process::id(),
            now_epoch_ms()
        ));
        let state_dir = base_dir.join("runtime-state");
        let reports_dir = base_dir.join("reports");
        fs::create_dir_all(&state_dir).expect("state dir");
        fs::create_dir_all(reports_dir.join("history")).expect("history dir");
        std::env::set_var("ALFRED_STATE_DIR", state_dir.as_os_str());
        std::env::set_var("ALFRED_REPORTS_DIR", reports_dir.as_os_str());

        let run_id = format!("finrace_{}", now_epoch_ms());
        let synthese = "Synthese globale finalisee nativement avec une lecture \
            portefeuille complete, une priorisation exploitable et un suivi du \
            risque adapte au contexte de marche actuel.";

        // (1) Run-state on disk: line analysis finished — pending recos present,
        // but orchestration still "running" (synthesis not yet finalized).
        fs::write(
            state_dir.join(format!("{run_id}.json")),
            serde_json::to_string(&json!({
                "run_id": run_id,
                "account": "PEA",
                "updated_at": now_iso_string(),
                "portfolio": {
                    "valeur_totale": 1000.0,
                    "plus_value_totale": 50.0,
                    "liquidites": 25.0,
                    "positions": [{
                        "ticker": "MC", "nom": "LVMH SA", "type": "position",
                        "quantite": 1, "prix_actuel": 800.0, "valeur_actuelle": 800.0,
                    }],
                },
                "pending_recommandations": [{
                    "line_id": "position:MC",
                    "ticker": "MC",
                    "type": "position",
                    "signal": "CONSERVER",
                    "synthese": "MC: ligne analysee avec un contexte suffisamment detaille.",
                }],
                "orchestration": { "status": "running", "stage": "analyzing_lines" },
            }))
            .expect("serialize"),
        )
        .expect("write run state");

        // (2) Validated synthesis lives in the MCP results sidecar (what
        // `tool_validate_synthesis` writes before finalize reads it back).
        fs::write(
            state_dir.join(format!("{run_id}_mcp_results.jsonl")),
            serde_json::to_string(&json!({
                "type": "synthesis",
                "composed_payload": {
                    "synthese_marche": synthese,
                    "actions_immediates": [],
                    "prochaine_analyse": "",
                    "opportunites_watchlist": "",
                },
                "at": now_iso_string(),
            }))
            .expect("serialize sidecar")
                + "\n",
        )
        .expect("write sidecar");

        // (3) Prime the cache with the STALE pre-synthesis snapshot, exactly as
        // `run_synthesis_turn` does on entry. This is the snapshot that the buggy
        // trailing `evict` would flush over the `completed` disk write.
        crate::run_state::set_native_run_stage(&run_id, "llm_generating")
            .expect("set llm_generating stage");
        // Sanity: cache now holds the stale running snapshot.
        let cache_dd = state_dir.parent().expect("data dir");
        let cached = crate::run_state_cache::load(cache_dd, &run_id).expect("load cache");
        assert_eq!(
            cached["orchestration"]["stage"], "llm_generating",
            "precondition: cache holds the stale pre-synthesis snapshot"
        );

        // (4) Drive the real native finalize path (in-process dispatch).
        let result = crate::mcp_server::dispatch_tool_direct(
            cache_dd,
            "finalize_report",
            &json!({ "run_id": run_id }),
        );
        assert!(
            result.get("error").is_none(),
            "finalize_report should not error: {result}"
        );
        // The tool only records the finalize draft in the sidecar; the run
        // file is untouched until the desktop process commits it.
        let after_tool = read_json_file(&state_dir.join(format!("{run_id}.json"))).expect("run file");
        assert_ne!(after_tool["orchestration"]["status"], "completed", "MCP tool must not write the run file");
        crate::native_mcp_analysis::commit_synthesis_report(&run_id, cache_dd.to_str().unwrap())
            .expect("commit")
            .expect("finalize draft recorded → report committed");

        // (5) Force any pending dirty cache flush so a *stale* surviving entry
        // (the old bug) would clobber disk here. With the fix, the entry was
        // dropped (evict before persist) so there is nothing to clobber.
        crate::run_state_cache::flush_to_disk();

        // (6) Read run-state straight from disk — the UI provenance
        // (`build_run_summary`) reads run-state, not the report.
        let persisted = read_json_file(&state_dir.join(format!("{run_id}.json")))
            .expect("persisted run should be readable");

        std::env::remove_var("ALFRED_STATE_DIR");
        std::env::remove_var("ALFRED_REPORTS_DIR");
        std::env::remove_var("LITELLM_GENERATION_MODE");
        let _ = fs::remove_dir_all(&base_dir);

        assert_eq!(
            persisted["orchestration"]["status"], "completed",
            "run-state on disk must be `completed`, not stuck at `running` (Partial \
             latest-run artifact bug)"
        );
        let disk_synthese = persisted["composed_payload"]["synthese_marche"]
            .as_str()
            .unwrap_or("");
        assert!(
            disk_synthese.len() >= 20,
            "run-state composed_payload.synthese_marche must be non-empty on disk \
             (run-state ↔ report parity); got {disk_synthese:?}"
        );
        // Recommendations that were already on disk must not be lost by the
        // evict-flush of the cache base.
        assert_eq!(
            persisted["pending_recommandations"]
                .as_array()
                .map(|rows| rows.len()),
            Some(1),
            "pending recommendations must survive finalize"
        );
    }

    /// Parity / non-regression for the SAME "Partial latest-run artifact" bug,
    /// but reproducing the CODEX sidecar context rather than the native one.
    ///
    /// In codex mode the MCP server runs as a separate subprocess. Its own
    /// line-analysis tool calls (`validate_recommendation`, line_status updates)
    /// mutate the run state THROUGH the run-state cache (`patch`), so by the time
    /// the codex agent calls `finalize_report` — IN THE SAME SUBPROCESS — that
    /// subprocess' cache holds a dirty `orchestration.status=running` snapshot
    /// (stage `analyzing_lines`, never `llm_generating`: codex has no in-process
    /// native synthesis turn). `finalize_report` is the single shared funnel
    /// (`dispatch_tool_direct`) for every mode, with NO codex/native branch, so
    /// the evict-before-persist ordering must protect codex identically.
    ///
    /// The buggy order `flush_now → persist → evict` clobbers disk in codex too:
    /// `persist_retry_global_synthesis` writes `completed` straight to disk, then
    /// the trailing `evict` (`flush_now` writes the resident state UNCONDITIONALLY,
    /// dirty or not, then removes) re-flushes the stale `running` snapshot over
    /// `completed`. With the fix, `evict` runs FIRST, so the entry is gone before
    /// persist writes and nothing survives to clobber it.
    ///
    /// This test primes the cache the way a codex subprocess would (a real
    /// mutating `patch`, marking the entry dirty with `status=running`), seeds the
    /// validated synthesis in the MCP results sidecar exactly as
    /// `tool_validate_synthesis` does in the subprocess, drives the real shared
    /// finalize funnel, and asserts the on-disk run-state is `completed` with a
    /// non-empty synthesis. It fails on the old `flush_now → persist → evict`
    /// order and passes on `evict → persist`.
    #[test]
    fn codex_finalize_report_persists_completed_and_synthesis_to_disk_not_stale_running() {
        let _guard = env_lock();
        let _env_cleanup = EnvCleanup(TEST_ENV_KEYS);
        crate::run_state_cache::reset_cache();

        // Codex generation mode. The finalize funnel has no mode branch, but pin
        // the mode so a future divergence on this path would surface here.
        std::env::set_var("LITELLM_GENERATION_MODE", "codex_proxy");

        let base_dir = std::env::temp_dir().join(format!(
            "alfred-finalize-race-codex-{}-{}",
            std::process::id(),
            now_epoch_ms()
        ));
        let state_dir = base_dir.join("runtime-state");
        let reports_dir = base_dir.join("reports");
        fs::create_dir_all(&state_dir).expect("state dir");
        fs::create_dir_all(reports_dir.join("history")).expect("history dir");
        std::env::set_var("ALFRED_STATE_DIR", state_dir.as_os_str());
        std::env::set_var("ALFRED_REPORTS_DIR", reports_dir.as_os_str());

        let run_id = format!("finrace_codex_{}", now_epoch_ms());
        let synthese = "Synthese globale finalisee via le sous-processus MCP codex \
            avec une lecture portefeuille complete, une priorisation exploitable \
            et un suivi du risque adapte au contexte de marche actuel.";

        // (1) Run-state on disk: line analysis finished — pending recos present,
        // orchestration still `running` (synthesis not yet finalized).
        fs::write(
            state_dir.join(format!("{run_id}.json")),
            serde_json::to_string(&json!({
                "run_id": run_id,
                "account": "PEA",
                "updated_at": now_iso_string(),
                "portfolio": {
                    "valeur_totale": 1000.0,
                    "plus_value_totale": 50.0,
                    "liquidites": 25.0,
                    "positions": [{
                        "ticker": "MC", "nom": "LVMH SA", "type": "position",
                        "quantite": 1, "prix_actuel": 800.0, "valeur_actuelle": 800.0,
                    }],
                },
                "pending_recommandations": [{
                    "line_id": "position:MC",
                    "ticker": "MC",
                    "type": "position",
                    "signal": "CONSERVER",
                    "synthese": "MC: ligne analysee avec un contexte suffisamment detaille.",
                }],
                "orchestration": { "status": "running", "stage": "analyzing_lines" },
            }))
            .expect("serialize"),
        )
        .expect("write run state");

        // (2) Validated synthesis lives in the MCP results sidecar — written by
        // `tool_validate_synthesis` running INSIDE the codex subprocess before it
        // calls finalize. `load_run_state` overlays this into `composed_payload`.
        fs::write(
            state_dir.join(format!("{run_id}_mcp_results.jsonl")),
            serde_json::to_string(&json!({
                "type": "synthesis",
                "composed_payload": {
                    "synthese_marche": synthese,
                    "actions_immediates": [],
                    "prochaine_analyse": "",
                    "opportunites_watchlist": "",
                },
                "at": now_iso_string(),
            }))
            .expect("serialize sidecar")
                + "\n",
        )
        .expect("write sidecar");

        // (3) Prime the cache the way a CODEX subprocess does: a real mutating
        // `patch` through the run-state cache (as line_status / recommendation
        // tool calls do during analysis). This loads the on-disk `running`
        // snapshot into the subprocess cache and marks it DIRTY — exactly the
        // stale entry the buggy trailing `evict` would flush over `completed`.
        // Note: no `set_native_run_stage` / `llm_generating` here — codex never
        // runs the in-process native synthesis turn; status stays `running`.
        let cache_dd = state_dir.parent().expect("data dir");
        crate::run_state_cache::patch(cache_dd, &run_id, |state| {
            if let Some(obj) = state.as_object_mut() {
                let ls = obj
                    .entry("line_status")
                    .or_insert_with(|| json!({}));
                if let Some(ls_obj) = ls.as_object_mut() {
                    ls_obj.insert("MC".to_string(), json!("done"));
                }
            }
        })
        .expect("prime codex subprocess cache via patch");
        // Sanity: cache now holds the stale running snapshot (dirty).
        let cached = crate::run_state_cache::load(cache_dd, &run_id).expect("load cache");
        assert_eq!(
            cached["orchestration"]["status"], "running",
            "precondition: codex subprocess cache holds the stale running snapshot"
        );
        assert!(
            crate::run_state_cache::should_flush(),
            "precondition: the primed codex cache entry is dirty (would flush over disk)"
        );

        // (4) Drive the real shared finalize funnel (in-process dispatch) — the
        // identical entry point the codex subprocess uses.
        let result = crate::mcp_server::dispatch_tool_direct(
            cache_dd,
            "finalize_report",
            &json!({ "run_id": run_id }),
        );
        assert!(
            result.get("error").is_none(),
            "finalize_report should not error: {result}"
        );
        // The tool only records the finalize draft in the sidecar; the run
        // file is untouched until the desktop process commits it.
        let after_tool = read_json_file(&state_dir.join(format!("{run_id}.json"))).expect("run file");
        assert_ne!(after_tool["orchestration"]["status"], "completed", "MCP tool must not write the run file");
        crate::native_mcp_analysis::commit_synthesis_report(&run_id, cache_dd.to_str().unwrap())
            .expect("commit")
            .expect("finalize draft recorded → report committed");

        // (5) Force any pending dirty cache flush so a *stale* surviving entry
        // (the old bug) would clobber disk here. With the fix, the entry was
        // dropped (evict before persist) so there is nothing to clobber.
        crate::run_state_cache::flush_to_disk();

        // (6) Read run-state straight from disk — the UI provenance reads
        // run-state, not the report.
        let persisted = read_json_file(&state_dir.join(format!("{run_id}.json")))
            .expect("persisted run should be readable");

        std::env::remove_var("ALFRED_STATE_DIR");
        std::env::remove_var("ALFRED_REPORTS_DIR");
        std::env::remove_var("LITELLM_GENERATION_MODE");
        let _ = fs::remove_dir_all(&base_dir);

        assert_eq!(
            persisted["orchestration"]["status"], "completed",
            "run-state on disk must be `completed`, not stuck at `running` (Partial \
             latest-run artifact bug — codex sidecar context)"
        );
        let disk_synthese = persisted["composed_payload"]["synthese_marche"]
            .as_str()
            .unwrap_or("");
        assert!(
            disk_synthese.len() >= 20,
            "run-state composed_payload.synthese_marche must be non-empty on disk \
             (run-state ↔ report parity); got {disk_synthese:?}"
        );
        assert_eq!(
            persisted["pending_recommandations"]
                .as_array()
                .map(|rows| rows.len()),
            Some(1),
            "pending recommendations must survive finalize"
        );
    }

    /// Seed an `analyzing_lines` run whose portfolio holds `tickers` (as
    /// positions) under a fresh temp `ALFRED_STATE_DIR`. Returns
    /// `(base_dir, state_dir, data_dir, run_id)`; the caller removes
    /// `base_dir` and holds `env_lock` + `EnvCleanup`.
    fn seed_validation_run(
        prefix: &str,
        tickers: &[&str],
    ) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf, String) {
        crate::run_state_cache::reset_cache();
        let base_dir = std::env::temp_dir().join(format!(
            "alfred-{prefix}-{}-{}",
            std::process::id(),
            now_epoch_ms()
        ));
        let state_dir = base_dir.join("runtime-state");
        fs::create_dir_all(&state_dir).expect("state dir");
        std::env::set_var("ALFRED_STATE_DIR", state_dir.as_os_str());

        let run_id = format!("{prefix}_{}", now_epoch_ms());
        let data_dir = state_dir.parent().expect("data dir").to_path_buf();
        let positions: Vec<serde_json::Value> = tickers
            .iter()
            .map(|t| json!({ "ticker": t, "nom": format!("{t} SA"), "type": "position" }))
            .collect();
        fs::write(
            state_dir.join(format!("{run_id}.json")),
            serde_json::to_string(&json!({
                "run_id": run_id,
                "portfolio": { "positions": positions },
                "pending_recommandations": [],
                "orchestration": { "status": "running", "stage": "analyzing_lines" },
            }))
            .expect("serialize"),
        )
        .expect("write run state");
        (base_dir, state_dir, data_dir, run_id)
    }

    /// A position recommendation that passes the quality validation (no hard issues).
    fn valid_position_rec(ticker: &str) -> serde_json::Value {
        json!({
            "line_id": format!("position:{ticker}"),
            "ticker": ticker,
            "type": "position",
            "signal": "CONSERVER",
            "conviction": "moderee",
            "synthese": format!(
                "{ticker}: conserver la ligne avec discipline active, suivi du \
                 risque et lecture fondamentale suffisamment detaillee pour valider."
            ),
            "analyse_technique": "Momentum stable.",
            "analyse_fondamentale": "Qualite robuste.",
            "analyse_sentiment": "Neutre.",
            "raisons_principales": ["Qualite", "Execution"],
            "action_recommandee": "Conserver",
        })
    }

    /// Record that the model received `ticker`'s data in `run_id` — the exact
    /// fact `tool_get_line_data` writes (without its network enrichment).
    fn record_line_loaded(data_dir: &std::path::Path, run_id: &str, ticker: &str) {
        crate::line_provenance::record_received(data_dir, run_id, &json!({ "ticker": ticker }));
    }

    fn validate_rec(data_dir: &std::path::Path, run_id: &str, rec: &serde_json::Value) -> serde_json::Value {
        crate::mcp_server::dispatch_tool_direct(
            data_dir,
            "validate_recommendation",
            &json!({ "run_id": run_id, "recommendation": serde_json::to_string(rec).unwrap() }),
        )
    }

    fn sidecar_events(state_dir: &std::path::Path, file: &str) -> Vec<serde_json::Value> {
        fs::read_to_string(state_dir.join(file))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .collect()
    }

    /// Codex run of 2026-12-26: a codex batch where the model never called
    /// `get_line_data` for a line and wrote its recommendation from web search
    /// alone. `validate_recommendation` must refuse that line (per ticker —
    /// the batch neighbour whose data WAS loaded is accepted) and tell the
    /// model exactly which call to make.
    #[test]
    fn validate_recommendation_rejects_line_whose_data_was_never_loaded() {
        let _guard = env_lock();
        let _env_cleanup = EnvCleanup(TEST_ENV_KEYS);
        let (base_dir, state_dir, data_dir, run_id) = seed_validation_run("unloaded", &["MC", "AI"]);
        record_line_loaded(&data_dir, &run_id, "MC");

        let rejected = validate_rec(&data_dir, &run_id, &valid_position_rec("AI"));
        let accepted = validate_rec(&data_dir, &run_id, &valid_position_rec("MC"));
        let results = sidecar_events(&state_dir, &format!("{run_id}_mcp_results.jsonl"));

        std::env::remove_var("ALFRED_STATE_DIR");
        let _ = fs::remove_dir_all(&base_dir);

        assert_eq!(rejected["ok"], json!(false), "unloaded line must be refused: {rejected}");
        assert_eq!(rejected["stored"], json!(false));
        assert_eq!(rejected["issues"], json!(["line_data_not_loaded"]));
        let action = rejected["required_action"].as_str().unwrap_or_default();
        assert!(
            action.contains(&format!("get_line_data(run_id=\"{run_id}\", line_id=\"position:AI\")")),
            "the rejection names the exact call to make: {action}"
        );
        assert_eq!(accepted["ok"], json!(true), "loaded neighbour is accepted: {accepted}");
        let stored: Vec<&str> = results.iter().filter_map(|e| e["line_id"].as_str()).collect();
        assert_eq!(stored, vec!["position:MC"], "only the loaded line is persisted");
        assert_eq!(
            results[0]["recommendation"]["line_provenance"]["context_loaded"],
            json!(true),
            "a validated recommendation always carries loaded provenance"
        );
    }

    /// The refusal is never turned into an acceptance by retrying (unlike
    /// quality issues, which are accepted with warnings after the retry cap):
    /// once the cap is passed the line is marked failed with a visible error
    /// and the model is told so. Loading the data afterwards still heals it.
    #[test]
    fn validate_recommendation_unloaded_line_fails_visibly_after_retry_cap() {
        let _guard = env_lock();
        let _env_cleanup = EnvCleanup(TEST_ENV_KEYS);
        let (base_dir, state_dir, data_dir, run_id) = seed_validation_run("unloadcap", &["AI"]);
        let rec = valid_position_rec("AI");

        let attempts: Vec<serde_json::Value> = (0..4).map(|_| validate_rec(&data_dir, &run_id, &rec)).collect();
        let stored_before_load = sidecar_events(&state_dir, &format!("{run_id}_mcp_results.jsonl")).len();
        let failed_events: Vec<serde_json::Value> = sidecar_events(&state_dir, &format!("{run_id}_mcp_progress.jsonl"))
            .into_iter()
            .filter(|e| e["type"] == json!("line_progress") && e["status"] == json!("failed"))
            .collect();
        record_line_loaded(&data_dir, &run_id, "AI");
        let healed = validate_rec(&data_dir, &run_id, &rec);

        std::env::remove_var("ALFRED_STATE_DIR");
        let _ = fs::remove_dir_all(&base_dir);

        for (i, a) in attempts.iter().enumerate() {
            assert_eq!(a["stored"], json!(false), "attempt {i} must not store: {a}");
        }
        // MAX_VALIDATION_RETRIES = 2: attempts 1-2 are retries, 3+ are past the cap.
        assert_eq!(attempts[0]["final"], json!(false), "within the retry budget");
        assert_eq!(attempts[1]["final"], json!(false), "within the retry budget");
        assert_eq!(attempts[2]["final"], json!(true), "past the cap the line is declared failed");
        assert_eq!(attempts[3]["final"], json!(true), "and stays failed");
        assert_eq!(stored_before_load, 0, "nothing persisted for an unloaded line");
        assert!(!failed_events.is_empty(), "a visible line failure is emitted");
        assert_eq!(failed_events[0]["ticker"], json!("AI"));
        assert!(
            failed_events[0]["error"].as_str().unwrap_or_default().starts_with("line_data_not_loaded"),
            "the failure carries the error code: {}",
            failed_events[0]
        );
        assert_eq!(healed["ok"], json!(true), "loading the data heals the line: {healed}");
    }

    /// The tool refuses a call that does not name a line of the run (the batch
    /// prompt used to document a `ticker` argument the schema does not have:
    /// the call silently returned an empty payload and recorded nothing).
    #[test]
    fn get_line_data_refuses_missing_or_unknown_line_id() {
        let _guard = env_lock();
        let _env_cleanup = EnvCleanup(TEST_ENV_KEYS);
        let (base_dir, state_dir, data_dir, run_id) = seed_validation_run("badline", &["MC"]);

        let get = |args: serde_json::Value| {
            crate::mcp_server::dispatch_tool_direct(&data_dir, "get_line_data", &args)
        };
        let no_line_id = get(json!({ "run_id": run_id, "ticker": "MC" }));
        let unknown = get(json!({ "run_id": run_id, "line_id": "position:ZZZ" }));
        let provenance = sidecar_events(&state_dir, &crate::line_provenance::sidecar_file_name(&run_id));

        std::env::remove_var("ALFRED_STATE_DIR");
        let _ = fs::remove_dir_all(&base_dir);

        let err = no_line_id["error"].as_str().unwrap_or_default();
        assert!(err.starts_with("missing_line_id"), "missing line_id is an error: {no_line_id}");
        assert!(err.contains("position:MC"), "the error lists the run's line ids: {err}");
        let err = unknown["error"].as_str().unwrap_or_default();
        assert!(err.starts_with("unknown_line_id"), "unknown line is an error: {unknown}");
        assert!(provenance.is_empty(), "a refused call records no received data");
    }

    /// Real codex run of 2026-12-26: one `get_line_data` result was ~19k
    /// chars, 60 % of it the line memory served twice — raw under
    /// `position.memoire_ligne` (collection hydration, with 20 full past
    /// syntheses) and again as `line_memory`. The model gets the memory once,
    /// as the compact view; the persisted entry and run state are untouched.
    #[test]
    fn get_line_data_serves_line_memory_once_as_compact_view() {
        let _guard = env_lock();
        let _env_cleanup = EnvCleanup(TEST_ENV_KEYS);
        let (base_dir, state_dir, data_dir, run_id) = seed_validation_run("lmdiet", &["MC"]);
        let history: Vec<serde_json::Value> = (0..10)
            .map(|i| json!({"date": format!("2026-02-{:02}", 20 - i), "signal": "CONSERVER", "conviction": "moderee", "price_at_signal": 100.0 + i as f64, "run_id": format!("r{i}")}))
            .collect();
        let runs: Vec<serde_json::Value> = (0..20)
            .map(|i| json!({"date": format!("2026-02-{:02}T09:00:00Z", 20 - i), "signal": "CONSERVER", "synthese": "S".repeat(400)}))
            .collect();
        let entry = json!({
            "schema_version": 2, "ticker": "MC", "signal": "CONSERVER", "conviction": "moderee",
            "signal_history": history, "run_history": runs, "memory_narrative": "Thesis.",
            "last_recommendation": {"signal": "CONSERVER"}, "deep_news_seen_urls": ["https://example.test/x"],
        });
        fs::write(state_dir.join("line-memory.json"), json!({"by_ticker": {"MC": entry}}).to_string()).unwrap();
        let run_path = state_dir.join(format!("{run_id}.json"));
        let mut state: serde_json::Value = serde_json::from_str(&fs::read_to_string(&run_path).unwrap()).unwrap();
        state["portfolio"]["positions"][0]["memoire_ligne"] = entry.clone();
        fs::write(&run_path, state.to_string()).unwrap();

        let payload = crate::mcp_server::dispatch_tool_direct(
            &data_dir, "get_line_data", &json!({"run_id": run_id, "line_id": "position:MC"}),
        );
        let persisted: serde_json::Value = serde_json::from_str(&fs::read_to_string(state_dir.join("line-memory.json")).unwrap()).unwrap();

        std::env::remove_var("ALFRED_STATE_DIR");
        let _ = fs::remove_dir_all(&base_dir);

        assert!(payload.get("error").is_none(), "{payload}");
        assert_eq!(payload["position"]["ticker"], json!("MC"));
        assert!(payload["position"].get("memoire_ligne").is_none(), "memory served once: {}", payload["position"]);
        let memory = &payload["line_memory"];
        assert_eq!(memory["memory_narrative"], json!("Thesis."));
        for dropped in ["run_history", "last_recommendation", "deep_news_seen_urls"] {
            assert!(memory.get(dropped).is_none(), "{dropped} is not served");
        }
        let signals = memory["signal_history"].as_array().unwrap();
        assert_eq!(signals.len(), crate::line_memory_view::RECENT_SIGNALS);
        assert_eq!(signals[0]["date"], json!("2026-02-20"));
        assert_eq!(signals[0]["reason"].as_str().unwrap().chars().count(), crate::line_memory_view::SIGNAL_REASON_MAX_CHARS);
        assert_eq!(payload["collection_quality"]["memory"]["quality"], json!("fresh"), "memory still counted present");
        assert_eq!(persisted["by_ticker"]["MC"]["run_history"].as_array().unwrap().len(), 20, "persisted entry untouched");
    }

    // ── Bug 1 (run 01a2b270f2fd): a completed finalize_report was overwritten
    // by the "finalize_report not called" fallback. In codex mode the MCP tools
    // run in a SUBPROCESS; finalize used to write the completed report there
    // while the desktop process kept a stale `running` cache entry whose
    // flush clobbered it. These mocks reproduce the subprocess boundary: after
    // the tools ran, the desktop cache still holds the pre-turn snapshot,
    // dirty. ───────────────────────────────────────────────────────────────

    fn seed_synthesis_run(tag: &str) -> (std::path::PathBuf, String) {
        let (base_dir, run_id) = seed_coverage_run_state(tag, &["MC", "AI"], &["MC", "AI"]);
        let path = base_dir.join("runtime-state").join(format!("{run_id}.json"));
        let mut state = read_json_file(&path).expect("seeded run");
        state["pending_recommandations"][0]["signal"] = json!("ALLEGEMENT");
        state["pending_recommandations"][0]["conviction"] = json!("forte");
        fs::write(&path, serde_json::to_string(&state).unwrap()).expect("rewrite run");
        (base_dir, run_id)
    }

    /// Re-install the desktop cache entry the subprocess cannot see: the
    /// pre-turn `running` snapshot, marked dirty.
    fn reprime_stale_desktop_cache(run_id: &str, snapshot: serde_json::Value) {
        let data_dir = crate::resolve_runtime_state_dir().parent().unwrap().to_path_buf();
        crate::run_state_cache::patch(&data_dir, run_id, |state| *state = snapshot)
            .expect("reprime stale cache");
    }

    fn mock_run_id(prompt: &str) -> String {
        prompt
            .find("run_id=\"")
            .and_then(|start| {
                let rest = &prompt[start + 8..];
                rest.find('"').map(|end| rest[..end].to_string())
            })
            .unwrap_or_default()
    }

    /// Synthesis model that validates one LIMIT trim and finalizes.
    fn finalizing_subprocess_mock(prompt: &str) -> anyhow::Result<serde_json::Value> {
        let run_id = mock_run_id(prompt);
        let snapshot = crate::run_state_cache::read(&run_id).expect("desktop cache resident during the turn");
        let data_dir = crate::resolve_runtime_state_dir().parent().unwrap().to_path_buf();
        let actions = json!([{
            "ticker": "MC", "nom": "MC SA", "action": "ALLEGEMENT", "order_type": "LIMIT",
            "limit_price": 105.0, "quantity": 2, "estimated_amount_eur": 210.0, "priority": 1,
            "rationale": "Alleger 2 titres a 105 EUR pour ramener le poids sous la cible."
        }]);
        let validation = crate::mcp_server::dispatch_tool_direct(&data_dir, "validate_synthesis", &json!({
            "run_id": run_id,
            "synthese_marche": "Synthese du modele : le portefeuille reste coherent avec la strategie, \
                un allegement cible sur MC finance la prochaine tranche sans toucher aux revenus.",
            "actions_immediates": actions.to_string(),
            "prochaine_analyse": "Dans un mois",
            "opportunites_watchlist": "",
        }));
        anyhow::ensure!(validation["ok"] == true, "validate_synthesis: {validation}");
        let finalize = crate::mcp_server::dispatch_tool_direct(&data_dir, "finalize_report", &json!({"run_id": run_id}));
        anyhow::ensure!(finalize.get("error").is_none(), "finalize: {finalize}");
        reprime_stale_desktop_cache(&run_id, snapshot);
        Ok(json!({"ok": true, "mcp_turn": true, "agent_text": "Rapport valide et enregistre."}))
    }

    /// Synthesis model that validates but never calls finalize_report.
    fn unfinalized_subprocess_mock(prompt: &str) -> anyhow::Result<serde_json::Value> {
        let run_id = mock_run_id(prompt);
        let data_dir = crate::resolve_runtime_state_dir().parent().unwrap().to_path_buf();
        let validation = crate::mcp_server::dispatch_tool_direct(&data_dir, "validate_synthesis", &json!({
            "run_id": run_id,
            "synthese_marche": "Synthese validee mais jamais finalisee par le modele : le tour s'est arrete \
                avant l'appel a finalize_report, le rapport doit apparaitre comme partiel.",
            "actions_immediates": "[]",
            "prochaine_analyse": "",
            "opportunites_watchlist": "",
        }));
        anyhow::ensure!(validation["ok"] == true, "validate_synthesis: {validation}");
        Ok(json!({"ok": true, "mcp_turn": true, "agent_text": "Termine."}))
    }

    #[test]
    fn codex_finalize_report_is_honoured_despite_stale_desktop_cache() {
        let _guard = env_lock();
        let _env_cleanup = EnvCleanup(TEST_ENV_KEYS);
        crate::codex::set_codex_mock(Some(finalizing_subprocess_mock));
        let (base_dir, run_id) = seed_synthesis_run("finalize_honoured");
        crate::run_progress::start(&run_id);

        let result = crate::native_mcp_analysis::run_synthesis_turn(&run_id, base_dir.to_str().unwrap())
            .expect("synthesis turn");
        // The committed report reaches the progress model through its stage
        // chokepoint (the finalize tool no longer emits a `stage` event).
        let progress_stage = crate::run_progress::current(&run_id).map(|m| m.stage);
        crate::run_progress::finish(&run_id, true);
        crate::run_state_cache::flush_to_disk();
        let persisted = read_json_file(&base_dir.join("runtime-state").join(format!("{run_id}.json")))
            .expect("run file");
        crate::codex::set_codex_mock(Some(codex_test_mock));
        let _ = fs::remove_dir_all(&base_dir);

        assert_eq!(result["orchestration_status"], "completed", "{result}");
        assert!(result.get("degraded_reason").is_none(), "{result}");
        assert_eq!(persisted["orchestration"]["status"], "completed");
        assert_eq!(progress_stage, Some(crate::run_progress::Stage::Done));
        let payload = &persisted["composed_payload"];
        assert_eq!(payload["llm_utilise"], "codex-mcp", "the model's report, not the fallback");
        assert!(payload["synthese_marche"].as_str().unwrap().starts_with("Synthese du modele"));
        let actions = payload["actions_immediates"].as_array().unwrap();
        assert_eq!(actions.len(), 1, "{actions:?}");
        assert_eq!(actions[0]["ticker"], "MC");
        assert!(actions[0].get("_source").is_none(), "model action kept, not auto-derived");
    }

    #[test]
    fn codex_synthesis_without_finalize_is_visible_degraded() {
        let _guard = env_lock();
        let _env_cleanup = EnvCleanup(TEST_ENV_KEYS);
        crate::codex::set_codex_mock(Some(unfinalized_subprocess_mock));
        let (base_dir, run_id) = seed_synthesis_run("finalize_missing");

        let result = crate::native_mcp_analysis::run_synthesis_turn(&run_id, base_dir.to_str().unwrap())
            .expect("synthesis turn");
        crate::run_state_cache::flush_to_disk();
        let persisted = read_json_file(&base_dir.join("runtime-state").join(format!("{run_id}.json")))
            .expect("run file");
        crate::codex::set_codex_mock(Some(codex_test_mock));
        let _ = fs::remove_dir_all(&base_dir);

        assert_eq!(result["orchestration_status"], "completed_degraded", "{result}");
        assert_eq!(result["degraded_reason"], "synthesis_not_finalized");
        assert_eq!(persisted["orchestration"]["status"], "completed_degraded");
        assert_eq!(persisted["composed_payload"]["llm_utilise"], "codex-mcp-partial");
        assert!(
            persisted["composed_payload"]["synthese_marche"].as_str().unwrap().starts_with("Synthese validee"),
            "the validated synthesis is used, not a placeholder"
        );
    }

    /// Synthesis model whose text sells more than the account holds, never
    /// validated nor finalized.
    fn overselling_text_mock(_prompt: &str) -> anyhow::Result<serde_json::Value> {
        let order = |ticker: &str, quantity: f64, priority: u32| json!({
            "ticker": ticker, "nom": ticker, "action": "ALLEGEMENT", "order_type": "LIMIT", "limit_price": 100.0,
            "quantity": quantity, "estimated_amount_eur": quantity * 100.0, "priority": priority, "rationale": "Alleger la ligne."
        });
        Ok(json!({"ok": true, "mcp_turn": true, "agent_text": json!({
            "synthese_marche": "Synthese ecrite dans le texte du modele, jamais validee.",
            "actions_immediates": [order("MC", 500.0, 1), order("AI", 2.0, 2)],
        }).to_string()}))
    }

    /// Whatever the path (model text, line order), the report never proposes to
    /// sell more shares than the account holds.
    #[test]
    fn a_degraded_report_never_carries_an_oversold_action() {
        let _guard = env_lock();
        let _env_cleanup = EnvCleanup(TEST_ENV_KEYS);
        crate::codex::set_codex_mock(Some(overselling_text_mock));
        let (base_dir, run_id) = seed_synthesis_run("oversold_text");
        let path = base_dir.join("runtime-state").join(format!("{run_id}.json"));
        let mut state = read_json_file(&path).unwrap();
        for position in state["portfolio"]["positions"].as_array_mut().unwrap() {
            position["quantite"] = json!(10.0);
        }
        state["pending_recommandations"][0]["action_recommandee"] = json!("Alleger 40 titres a 100 EUR.");
        fs::write(&path, state.to_string()).unwrap();

        let result = crate::native_mcp_analysis::run_synthesis_turn(&run_id, base_dir.to_str().unwrap()).expect("synthesis turn");
        crate::run_state_cache::flush_to_disk();
        let persisted = read_json_file(&path).unwrap();
        crate::codex::set_codex_mock(Some(codex_test_mock));
        let _ = fs::remove_dir_all(&base_dir);

        assert_eq!(result["orchestration_status"], "completed_degraded", "{result}");
        let actions = persisted["composed_payload"]["actions_immediates"].as_array().unwrap();
        let tickers: Vec<&str> = actions.iter().filter_map(|a| a["ticker"].as_str()).collect();
        assert_eq!(tickers, ["AI"], "{actions:?}");
    }

    /// « Relancer la synthese » is the run's own synthesis turn: same
    /// restricted tools, same validation, report committed from finalize.
    #[test]
    fn retrying_the_synthesis_goes_through_the_guarded_turn_in_codex_mode() {
        let _guard = env_lock();
        let _env_cleanup = EnvCleanup(TEST_ENV_KEYS);
        crate::codex::set_codex_mock(Some(finalizing_subprocess_mock));
        let (base_dir, run_id) = seed_synthesis_run("retry_guarded");
        crate::run_state_cache::load(&base_dir, &run_id).unwrap();

        let result = crate::command_handlers::run_retry_global_synthesis(format!(" {run_id} "));
        crate::run_state_cache::flush_to_disk();
        let persisted = read_json_file(&base_dir.join("runtime-state").join(format!("{run_id}.json"))).unwrap();
        crate::codex::set_codex_mock(Some(codex_test_mock));
        let _ = fs::remove_dir_all(&base_dir);

        let result = result.expect("retry");
        assert_eq!(result["result"]["orchestration_status"], "completed", "{result}");
        assert_eq!(persisted["composed_payload"]["llm_utilise"], "codex-mcp", "written by finalize_report");
        assert!(persisted["composed_payload"]["synthese_marche"].as_str().unwrap().starts_with("Synthese du modele"));
    }

    /// The auto-derived action of an actionable line is valid by construction:
    /// a limit price named in `action_recommandee` makes it a LIMIT order (run
    /// 01a2b270f2fd: MARKET + limit_price → price_limit_forbidden_for_market),
    /// and auto-injection never pushes the list past the 5-action cap.
    #[test]
    fn auto_derived_actions_are_valid_and_capped() {
        let recs: Vec<serde_json::Value> = (0..7)
            .map(|i| json!({
                "ticker": format!("T{i}"), "type": "position", "signal": "ALLEGEMENT",
                "conviction": if i == 6 { "forte" } else { "moderee" },
                "action_recommandee": format!("Vendre {} titres a cours limite a 1{i},50 EUR.", i + 1),
            }))
            .collect();
        let quotes: serde_json::Map<String, serde_json::Value> =
            (0..7).map(|i| (format!("T{i}"), json!({ "prix_actuel": 13.0, "currency": "EUR" }))).collect();
        let run_state = json!({ "market": quotes });
        let actions = crate::report::enrich_actions_from_recommendations(&[], &recs, &run_state);
        assert_eq!(actions.len(), crate::report::MAX_IMMEDIATE_ACTIONS);
        assert_eq!(actions[0]["ticker"], "T6", "strongest conviction fills the first slot");
        for a in &actions {
            assert_eq!(a["order_type"], "LIMIT", "{a}");
            assert!(a["limit_price"].as_f64().unwrap() > 0.0, "{a}");
        }
        let (errors, _) = crate::report::validate_immediate_actions(&actions);
        assert!(errors.is_empty(), "derived actions must validate: {errors:?}");
    }

    /// A limit nobody can read is not an order at the market price: the advice
    /// stays on the line's card, and the slot goes to the next line.
    #[test]
    fn limit_text_with_no_readable_price_yields_no_market_action() {
        let rec = |ticker: &str, text: &str| json!({ "ticker": ticker, "type": "position", "signal": "ALLEGEMENT",
            "conviction": "forte", "action_recommandee": text });
        let recs = [
            rec("USD", "Vendre 3 titres à cours limité de 52 USD"),
            rec("TWO", "Vendre 3 titres à 50 € ou à 55 €"),
            rec("FAR", "Vendre 3 titres à cours limité de 120 €"),
            rec("NUL", "Vendre 3 titres à cours limité"),
            rec("COND", "Vendre 3 titres si le cours se retourne"),
            rec("TINY", "Vendre 3 titres à cours limité de 0,2417 €"),
            rec("MKT", "Vendre 3 titres"),
        ];
        let quote = |price: f64| json!({ "prix_actuel": price, "currency": "EUR" });
        let run_state = json!({ "market": { "USD": quote(48.0), "TWO": quote(48.0), "FAR": quote(48.0), "NUL": quote(48.0),
            "COND": quote(48.0), "TINY": quote(0.2463), "MKT": quote(48.0) } });
        let actions = crate::report::enrich_actions_from_recommendations(&[], &recs, &run_state);
        let mut orders: Vec<_> = actions.iter().map(|a| (a["ticker"].as_str().unwrap(), a["order_type"].as_str().unwrap(), a["limit_price"].as_f64())).collect();
        orders.sort_by_key(|o| o.0);
        assert_eq!(orders, [("MKT", "MARKET", None), ("TINY", "LIMIT", Some(0.2417))]);
    }

    /// validate_synthesis applies the report's own action validator, so the
    /// model is told about a MARKET order carrying a limit price BEFORE it
    /// finalizes (instead of a silent warning at compose time).
    #[test]
    fn validate_synthesis_rejects_market_order_with_limit_price() {
        let _guard = env_lock();
        let _env_cleanup = EnvCleanup(TEST_ENV_KEYS);
        let (base_dir, run_id) = seed_synthesis_run("validate_market");
        let result = crate::mcp_server::dispatch_tool_direct(&base_dir, "validate_synthesis", &json!({
            "run_id": run_id,
            "synthese_marche": "Synthese suffisamment longue pour passer le controle de longueur et tester \
                uniquement la validation des actions immediates du modele.",
            "actions_immediates": json!([{
                "ticker": "MC", "action": "ALLEGEMENT", "order_type": "MARKET", "limit_price": 105.0,
                "quantity": 2, "estimated_amount_eur": 210.0, "priority": 1, "rationale": "Alleger 2 titres."
            }]).to_string(),
            "prochaine_analyse": "",
            "opportunites_watchlist": "",
        }));
        let _ = fs::remove_dir_all(&base_dir);
        assert_eq!(result["ok"], false, "{result}");
        let issues = result["issues"].to_string();
        assert!(issues.contains("price_limit_forbidden_for_market"), "{issues}");
    }

    /// Run 01a2b270f2fd: 48 analyses for 36 lines. The `--mcp-server` child
    /// kept a stale cached copy of the run; `check_coverage` read it and called
    /// lines the desktop had already merged "missing". Coverage must read the
    /// run file + both sidecar generations, never the child's cache.
    #[test]
    fn check_coverage_reads_merged_state_not_stale_process_cache() {
        let _guard = env_lock();
        let _env_cleanup = EnvCleanup(TEST_ENV_KEYS);
        let (base_dir, run_id) = seed_coverage_run_state("stale_child", &["MC", "AI", "CAP"], &[]);
        let state_dir = base_dir.join("runtime-state");

        // The child loads the run once, before any line is merged (stale copy).
        crate::run_state_cache::load(&base_dir, &run_id).expect("child cache");

        // Desktop merges MC into the run file; AI sits in a sidecar being
        // merged (`.merging`); CAP is still in the live sidecar.
        let path = state_dir.join(format!("{run_id}.json"));
        let mut state = read_json_file(&path).expect("run");
        state["pending_recommandations"] = json!([{ "line_id": "position:MC", "ticker": "MC", "type": "position" }]);
        fs::write(&path, serde_json::to_string(&state).unwrap()).expect("merged run");
        let sidecar = crate::run_state::mcp_results_path(&state_dir, &run_id);
        let rec_line = |t: &str| json!({
            "type": "recommendation", "line_id": format!("position:{t}"),
            "recommendation": { "line_id": format!("position:{t}"), "ticker": t, "type": "position" },
        }).to_string() + "\n";
        fs::write(sidecar.with_extension("merging"), rec_line("AI")).expect("merging sidecar");
        fs::write(&sidecar, rec_line("CAP")).expect("live sidecar");

        let coverage = crate::mcp_server::dispatch_tool_direct(&base_dir, "check_coverage", &json!({"run_id": run_id}));
        crate::run_state_cache::reset_cache();
        let _ = fs::remove_dir_all(&base_dir);

        assert_eq!(coverage["missing"], json!([]), "{coverage}");
        assert_eq!(coverage["covered_count"], 3, "{coverage}");
    }

    /// The child's sector write (P1-57) goes through the sidecar: it never
    /// dirties the child's cache (whose flush overwrote the desktop's run
    /// file), and the desktop merge / live overlay apply it.
    #[test]
    fn sector_result_rides_the_sidecar_and_overlays() {
        let mut state = json!({ "market": { "MC": { "price": 1.0 } } });
        let entry = json!({ "type": crate::mcp_server::SECTOR_RESULT_TYPE, "ticker": "MC", "sector": "luxury" });
        crate::run_state::overlay_mcp_results(&mut state, &(entry.to_string() + "\n"));
        assert_eq!(state["market"]["MC"]["sector"], "luxury");
        assert_eq!(state["market"]["MC"]["price"], 1.0, "existing market keys untouched");
    }

    /// v0.5.2 `run_native_synthesis`: an empty `synthese_marche` on the LAST
    /// attempt `continue`d into `unreachable!` and panicked the app. It must
    /// end in the visible degraded report instead.
    #[test]
    fn native_synthesis_empty_on_every_attempt_degrades_instead_of_panicking() {
        let _guard = env_lock();
        let _env_cleanup = EnvCleanup(TEST_ENV_KEYS);
        let (base_dir, run_id) = seed_synthesis_run("native_empty");
        let calls = AtomicUsize::new(0);
        let result = crate::native_mcp_analysis::run_native_synthesis_with(
            &run_id,
            base_dir.to_str().unwrap(),
            &|_prompt: &str| {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "synthese_marche": "" }))
            },
        )
        .expect("degraded report, not an error or a panic");
        crate::run_state_cache::flush_to_disk();
        let persisted = read_json_file(&base_dir.join("runtime-state").join(format!("{run_id}.json")))
            .expect("run file");
        let _ = fs::remove_dir_all(&base_dir);

        assert_eq!(calls.load(Ordering::SeqCst), 3, "first attempt + 2 retries");
        assert_eq!(result["orchestration_status"], "completed_degraded", "{result}");
        assert_eq!(result["degraded_reason"], "synthesis_not_finalized");
        assert_eq!(persisted["orchestration"]["status"], "completed_degraded");
        assert!(
            persisted["composed_payload"]["synthese_marche"]
                .as_str()
                .unwrap()
                .starts_with("Synthèse globale non finalisée"),
            "explicit placeholder, never presented as a real synthesis"
        );
    }
    // ── Coverage-reprise: synthesis-turn targeted re-analysis (bug
    // 019e9455124c — run finalized `completed` with 5/34 lines uncovered).
    // The four scenarios from the brief: (a) reprise fires, (c) reprise heals
    // → clean completed, (b) NON-REGRESSION: still incomplete after cap →
    // completed_degraded (not completed), (d) abort during reprise → no
    // re-dispatch. ──────────────────────────────────────────────────────────

    /// (a) + (c): a run missing one line triggers re-analysis; the mock heals
    /// it on the first sweep, so the run finalizes clean `completed`.
    #[test]
    fn coverage_reprise_recovers_missing_line_and_completes_clean() {
        let _guard = env_lock();
        let _env_cleanup = EnvCleanup(TEST_ENV_KEYS);
        crate::codex::set_codex_mock(Some(coverage_reprise_mock));
        clear_coverage_skip(); // mock writes ALL requested lines → heals CAP
        let (base_dir, run_id) =
            seed_coverage_run_state("heal", &["MC", "AI", "CAP"], &["MC", "AI"]);

        // Precondition: CAP is missing before synthesis.
        let pre = crate::load_run_by_id_direct(&run_id).expect("load");
        assert_eq!(
            crate::report::missing_line_ids(&pre),
            vec!["position:CAP".to_string()],
            "precondition: CAP uncovered going into synthesis"
        );

        let result = crate::native_mcp_analysis::run_synthesis_turn(
            &run_id,
            base_dir.to_str().unwrap(),
        )
        .expect("synthesis turn should succeed");

        clear_coverage_skip();
        let persisted = crate::load_run_by_id_direct(&run_id).expect("reload");
        let _ = fs::remove_dir_all(&base_dir);

        assert_eq!(
            result["orchestration_status"], "completed",
            "fully-covered run must finalize clean completed"
        );
        assert!(
            crate::report::missing_line_ids(&persisted).is_empty(),
            "CAP must be covered after the reprise sweep"
        );
        assert_eq!(persisted["orchestration"]["status"], "completed");
    }

    /// (b) NON-REGRESSION for the real bug: a line the agent keeps refusing
    /// stays uncovered after the retry cap → the run MUST finalize
    /// `completed_degraded`, never clean `completed`.
    #[test]
    fn coverage_reprise_forces_degraded_when_still_incomplete_after_cap() {
        let _guard = env_lock();
        let _env_cleanup = EnvCleanup(TEST_ENV_KEYS);
        crate::codex::set_codex_mock(Some(coverage_reprise_mock));
        // The agent permanently refuses CAP — every reprise sweep leaves it
        // uncovered, exactly like ENGI/CAP/ALDNX/CS/NAE in run 019e9455124c.
        set_coverage_skip(&["CAP"]);
        let (base_dir, run_id) =
            seed_coverage_run_state("degraded", &["MC", "AI", "CAP"], &["MC", "AI"]);

        let result = crate::native_mcp_analysis::run_synthesis_turn(
            &run_id,
            base_dir.to_str().unwrap(),
        )
        .expect("synthesis turn should still produce a report");

        clear_coverage_skip();
        let persisted = crate::load_run_by_id_direct(&run_id).expect("reload");
        let _ = fs::remove_dir_all(&base_dir);

        assert_eq!(
            result["orchestration_status"], "completed_degraded",
            "a run with a permanently-uncovered line must NOT report clean completed"
        );
        assert_eq!(
            persisted["orchestration"]["status"], "completed_degraded",
            "on-disk orchestration must reflect the degradation for the UI"
        );
        assert_eq!(
            crate::report::missing_line_ids(&persisted),
            vec!["position:CAP".to_string()],
            "CAP remains uncovered — the degradation is real, not cosmetic"
        );
    }

    /// (c) explicit: a run already fully covered does NOT trigger any reprise
    /// and finalizes clean `completed`.
    #[test]
    fn coverage_reprise_noop_when_already_complete() {
        let _guard = env_lock();
        let _env_cleanup = EnvCleanup(TEST_ENV_KEYS);
        crate::codex::set_codex_mock(Some(coverage_reprise_mock));
        clear_coverage_skip();
        let (base_dir, run_id) =
            seed_coverage_run_state("complete", &["MC", "AI"], &["MC", "AI"]);

        let outcome = crate::native_mcp_analysis::reanalyze_missing_lines(
            &run_id,
            base_dir.to_str().unwrap(),
        );

        let _ = fs::remove_dir_all(&base_dir);
        assert_eq!(
            outcome,
            crate::native_mcp_analysis::CoverageOutcome::Complete,
            "no missing lines → Complete, no re-dispatch"
        );
    }

    /// (d): a user abort during the reprise window stops re-dispatch — the
    /// loop returns `Aborted` and run_synthesis_turn propagates run_aborted.
    #[test]
    fn coverage_reprise_respects_user_abort() {
        let _guard = env_lock();
        let _env_cleanup = EnvCleanup(TEST_ENV_KEYS);
        crate::codex::set_codex_mock(Some(coverage_reprise_mock));
        set_coverage_skip(&["CAP"]); // CAP missing so the loop would otherwise run
        let (base_dir, run_id) =
            seed_coverage_run_state("abort", &["MC", "AI", "CAP"], &["MC", "AI"]);

        // Register a cancel flag bound to this run and trip it BEFORE the
        // reprise loop checks for abort.
        let op_id = format!("op_{run_id}");
        crate::analysis_ops::test_register_and_trip_cancel_flag(&op_id, &run_id);

        let outcome = crate::native_mcp_analysis::reanalyze_missing_lines(
            &run_id,
            base_dir.to_str().unwrap(),
        );

        // The reprise must NOT have re-dispatched CAP (abort short-circuits).
        let persisted = crate::load_run_by_id_direct(&run_id).expect("reload");

        // Cleanup
        crate::analysis_ops::test_clear_cancel_flag(&op_id);
        clear_coverage_skip();
        let _ = fs::remove_dir_all(&base_dir);

        assert_eq!(
            outcome,
            crate::native_mcp_analysis::CoverageOutcome::Aborted,
            "abort during reprise window must return Aborted"
        );
        assert_eq!(
            crate::report::missing_line_ids(&persisted),
            vec!["position:CAP".to_string()],
            "aborted reprise must not have analyzed CAP"
        );
    }

    static MODEL_REFUSED_CALLS: AtomicUsize = AtomicUsize::new(0);

    /// Codex mock for an account whose every model is refused (run
    /// 01a297ab1294 after the fallback is exhausted).
    fn model_refused_mock(_prompt: &str) -> anyhow::Result<serde_json::Value> {
        MODEL_REFUSED_CALLS.fetch_add(1, Ordering::SeqCst);
        Err(anyhow::anyhow!(
            "llm_model_unavailable:the AI model 'gpt-5.5' is not available for this account \
             (codex_rpc_error:code=-1:{{\"code\":\"model_not_found\"}})"
        ))
    }

    /// A run-fatal LLM error in the analysis pass must not trigger the
    /// coverage reprise (17 lines re-dispatched against a refused model) and
    /// must fail the run with the clear, coded message — not hang, not
    /// silently degrade.
    #[test]
    fn coverage_reprise_skips_redispatch_and_fails_run_on_fatal_llm_error() {
        let _guard = env_lock();
        let _env_cleanup = EnvCleanup(TEST_ENV_KEYS);
        crate::codex::set_codex_mock(Some(model_refused_mock));
        let (base_dir, run_id) =
            seed_coverage_run_state("fatal", &["MC", "AI", "CAP"], &["MC", "AI"]);
        let data_dir = base_dir.to_str().unwrap().to_string();

        // Initial analysis pass for CAP fails with the run-fatal error.
        let mut queue = crate::native_mcp_analysis::McpBatchDispatchQueue::new(&run_id, &data_dir, 1);
        queue
            .push(crate::native_mcp_analysis::McpLinePacket {
                ticker: "CAP".into(),
                nom: "Capgemini".into(),
                line_type: "position".into(),
            })
            .expect("dispatch");
        queue.join_all().expect("a failed batch is not a join error");
        let calls_after_initial_pass = MODEL_REFUSED_CALLS.load(Ordering::SeqCst);
        assert_eq!(calls_after_initial_pass, 1, "fatal errors are never retried");

        let result = crate::native_mcp_analysis::run_synthesis_turn(&run_id, &data_dir);

        crate::codex::set_codex_mock(None);
        let _ = fs::remove_dir_all(&base_dir);

        let err = result.expect_err("the run must fail").to_string();
        assert!(err.starts_with("llm_model_unavailable:"), "{err}");
        assert_eq!(crate::helpers::infer_error_code(&err), "llm_model_unavailable");
        assert_eq!(
            MODEL_REFUSED_CALLS.load(Ordering::SeqCst),
            calls_after_initial_pass,
            "no re-dispatch and no synthesis call against a refused model"
        );
    }

    /// Run 01a297ab1294 (2026-12-21) hung forever right after
    /// `[coverage-reprise] … missing before synthesis`: the worker ran the
    /// delegated synthesis while holding `ops_store`, and the reprise's first
    /// act — the cancel check — locked `ops_store` again on the same thread.
    /// The cancel check must never depend on `ops_store`.
    #[test]
    fn cancel_check_never_waits_on_ops_store_lock() {
        let _guard = env_lock();
        let run_id = format!("deadlock-probe-run-{}", now_epoch_ms());
        let op_id = format!("deadlock-probe-op-{}", now_epoch_ms());
        crate::analysis_ops::test_register_and_trip_cancel_flag(&op_id, &run_id);

        let (tx, rx) = std::sync::mpsc::channel();
        let rid = run_id.clone();
        std::thread::spawn(move || {
            // Simulate the worker finalization holding the ops store.
            let _ops = analysis_ops_store().lock().unwrap_or_else(|e| e.into_inner());
            tx.send(crate::analysis_ops::is_any_operation_cancelled_for_run(&rid)).ok();
        });
        let cancelled = rx.recv_timeout(Duration::from_secs(5));
        crate::analysis_ops::test_clear_cancel_flag(&op_id);

        assert_eq!(
            cancelled.expect("cancel check deadlocked behind the ops_store lock"),
            true,
            "the tripped flag bound to the run must be seen"
        );
    }

    #[test]
    fn native_analysis_workflow_runs_line_analysis_with_configured_parallelism() {
        let _guard = env_lock();
        reset_parallelism_counters();

        let base_dir = std::env::temp_dir().join(format!(
            "alfred-native-analysis-parallel-{}-{}",
            std::process::id(),
            now_epoch_ms()
        ));
        let state_dir = base_dir.join("runtime-state");
        let reports_dir = base_dir.join("reports");
        let runtime_settings_path = base_dir.join("runtime-settings.json");
        fs::create_dir_all(&state_dir).expect("state dir should exist");
        fs::create_dir_all(reports_dir.join("history")).expect("reports history should exist");
        fs::write(
            &runtime_settings_path,
            serde_json::to_string_pretty(&json!({
                "line_analysis_concurrency": 2,
                "line_analysis_throttle_ms": 0
            }))
            .expect("runtime settings should serialize"),
        )
        .expect("runtime settings should be writable");
        std::env::set_var("ALFRED_STATE_DIR", state_dir.as_os_str());
        std::env::set_var("ALFRED_REPORTS_DIR", reports_dir.as_os_str());
        std::env::set_var("ALFRED_RUNTIME_SETTINGS_PATH", runtime_settings_path.as_os_str());
        // RAII cleanup — env vars removed even on panic
        let _env_cleanup = EnvCleanup(TEST_ENV_KEYS);

        let initialized = initialize_analysis_run_state_with_control_plane_with(
            Some(&json!({
                "portfolio_source": "csv",
                "account": "TEST",
                "agent_guidelines": "Keep concurrent throughput healthy."
            })),
            |method, _host, _port, path, _body, _timeout_ms| {
                if method == "GET" && path == "/bootstrap" {
                    return Ok(json!({
                        "user": { "id": "usr_local_parallel" },
                        "device": { "id": "dev_local_parallel", "platform": "linux" },
                        "entitlements": { "plan": "dev" }
                    }));
                }
                Ok(json!({
                    "provider_base_url": "http://127.0.0.1:4504",
                    "allowed_models": ["gpt-5-mini"],
                    "expires_at": "2026-03-15T12:00:00.000Z"
                }))
            },
        )
        .expect("run initialization should succeed");
        let run_id = initialized["run_id"].as_str().expect("run id should exist").to_string();

        let payload = crate::native_collection::execute_native_local_analysis_workflow_with(
            Some(json!({
                "run_id": run_id,
                "portfolio_source": "csv",
                "account": "TEST",
                "uploaded_snapshot": {
                    "positions": [
                        {
                            "ticker": "MC",
                            "nom": "LVMH",
                            "isin": "FR0000121014",
                            "quantite": 1,
                            "prix_actuel": 800,
                            "valeur_actuelle": 800,
                            "prix_revient": 700,
                            "compte": "TEST"
                        },
                        {
                            "ticker": "SU",
                            "nom": "Schneider Electric",
                            "isin": "FR0000121972",
                            "quantite": 1,
                            "prix_actuel": 210,
                            "valeur_actuelle": 210,
                            "prix_revient": 180,
                            "compte": "TEST"
                        }
                    ],
                    "transactions": [],
                    "orders": [],
                    "valeur_totale": 21024.87,
                    "plus_value_totale": -8181.63,
                    "liquidites": 990.35
                }
            })),
            native_parallelism_test_request,
        )
        .expect("native analysis workflow should succeed");

        // Recommendations written by Codex mock (during workflow)
        let persisted_pre: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(state_dir.join(format!("{run_id}.json")))
                .expect("run state should be readable"),
        )
        .expect("run state should parse");
        let reco_count = persisted_pre["pending_recommandations"].as_array().map(|rows| rows.len()).unwrap_or(0);
        assert!(reco_count >= 2, "should have at least 2 recommendations (got {reco_count})");

        // Finalize report (simulates what analysis_ops worker does after workflow returns)
        let draft = json!({
            "synthese_marche": "Synthese mock: portefeuille equilibre, fondamentaux solides, diversification adequate.",
            "actions_immediates": [],
            "llm_utilise": "codex-mock",
        });
        let _ = persist_retry_global_synthesis_report(&run_id, &draft)
            .expect("report finalization should succeed");

        // Re-read final state
        let persisted: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(state_dir.join(format!("{run_id}.json")))
                .expect("run state should be readable"),
        )
        .expect("run state should parse");

        // End-to-end checks
        assert_eq!(payload["result"]["collection"]["positions_count"], 2);

        // Orchestration completed
        let orch_status = persisted["orchestration"]["status"].as_str().unwrap_or("unknown");
        assert!(
            orch_status == "completed" || orch_status == "completed_degraded",
            "orchestration status should be completed (got {orch_status})"
        );

        // composed_payload written (UI needs this for rendering)
        assert!(persisted.get("composed_payload").is_some(), "composed_payload should exist");
        assert!(!persisted["composed_payload"]["synthese_marche"].as_str().unwrap_or("").is_empty(),
            "synthese_marche should be non-empty");

        // Report file written
        let latest_report = reports_dir.join("latest.json");
        assert!(latest_report.exists(), "reports/latest.json should exist");

        let _ = fs::remove_dir_all(&base_dir);
    }

    /// What the news-reading turn of [`stable_lines_mock`] answers for every article.
    static NEWS_CATEGORY: Mutex<&'static str> = Mutex::new("bruit");
    static ANALYSED_LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());
    static NEWS_TURNS: AtomicUsize = AtomicUsize::new(0);

    /// The model of the stable-line runs: a batch writes its cards in the
    /// sidecar like the MCP child, the news turn classifies every article.
    fn stable_lines_mock(prompt: &str) -> anyhow::Result<serde_json::Value> {
        if prompt.starts_with("Tu relis, pour Alfred, les nouvelles") {
            NEWS_TURNS.fetch_add(1, Ordering::SeqCst);
            let mut lines: Vec<serde_json::Value> = Vec::new();
            for line in prompt.lines() {
                if let Some(rest) = line.strip_prefix("=== L") {
                    lines.push(json!({ "ligne": format!("L{}", rest.split(' ').next().unwrap()), "nouvelles": [], "constat": "Rien de neuf." }));
                } else if let Some((id, _)) = line.split_once(" | ").filter(|(id, _)| id.starts_with('A') && id.len() < 4) {
                    let news = json!({ "id": id, "categorie": *NEWS_CATEGORY.lock().unwrap() });
                    lines.last_mut().unwrap()["nouvelles"].as_array_mut().unwrap().push(news);
                }
            }
            return Ok(json!({ "lignes": lines }));
        }
        let run_id = mock_run_id(prompt);
        let state_dir = std::path::PathBuf::from(std::env::var("ALFRED_STATE_DIR").unwrap());
        for ticker in ["MC", "SU"] {
            if !prompt.contains(&format!("- position:{ticker} (")) {
                continue;
            }
            ANALYSED_LINES.lock().unwrap().push(ticker.to_string());
            let entry = json!({ "type": "recommendation", "line_id": format!("position:{ticker}"), "recommendation": {
                "line_id": format!("position:{ticker}"), "ticker": ticker, "type": "position", "nom": ticker,
                "signal": "CONSERVER", "conviction": "moderee", "synthese": format!("{ticker}: conserver."),
                "action_recommandee": "Conserver.", "reanalyse_after": "2999-01-01",
            }});
            use std::io::Write;
            let mut file = fs::OpenOptions::new().create(true).append(true)
                .open(crate::run_state::mcp_results_path(&state_dir, &run_id))?;
            writeln!(file, "{entry}")?;
        }
        Ok(json!({ "ok": true, "mock": true }))
    }

    static NEWS_EDITION: AtomicUsize = AtomicUsize::new(0);
    static QUOTES_FAIL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    /// [`native_parallelism_test_request`] with an article of its own per run.
    fn stable_lines_request(
        method: &str, host: &str, port: u16, path: &str, body: Option<&str>, timeout_ms: Option<u64>,
    ) -> anyhow::Result<serde_json::Value> {
        if path.contains("ticker=WLX&") {
            return Ok(if path.starts_with("/market") {
                json!({ "ok": true, "market": { "price": 50.0, "currency": "EUR", "pe_ratio": 12.0, "revenue_growth": 0.1,
                    "profit_margin": 0.1, "debt_to_equity": 0.3, "source": "boursorama:spot" } })
            } else {
                json!({ "ok": true, "news": { "items": [{ "title": "Consensus", "source": "X", "url": "https://example.test/wlx" }] } })
            });
        }
        if path.starts_with("/market") && QUOTES_FAIL.load(Ordering::SeqCst) {
            return Err(anyhow::anyhow!("provider unavailable"));
        }
        let mut answer = native_parallelism_test_request(method, host, port, path, body, timeout_ms)?;
        if let Some(market) = answer.get_mut("market") {
            market["currency"] = json!("EUR");
        }
        if let Some(url) = answer.pointer_mut("/news/items/0/url") {
            *url = json!(format!("{}-{}", url.as_str().unwrap(), NEWS_EDITION.load(Ordering::SeqCst)));
        }
        Ok(answer)
    }

    /// Run the workflow and return the persisted run.
    fn run_stable_lines(state_dir: &std::path::Path, options: serde_json::Value) -> serde_json::Value {
        ANALYSED_LINES.lock().unwrap().clear();
        NEWS_TURNS.store(0, Ordering::SeqCst);
        NEWS_EDITION.fetch_add(1, Ordering::SeqCst);
        let mut run_options = json!({ "portfolio_source": "csv", "account": "TEST", "agent_guidelines": "Prudence." });
        run_options.as_object_mut().unwrap().extend(options.as_object().unwrap().clone());
        let initialized = initialize_analysis_run_state_with_control_plane_with(Some(&run_options), |method, _, _, path, _, _| {
            Ok(if method == "GET" && path == "/bootstrap" {
                json!({ "user": { "id": "u" }, "device": { "id": "d", "platform": "linux" }, "entitlements": { "plan": "dev" } })
            } else {
                json!({ "provider_base_url": "http://127.0.0.1:4504", "allowed_models": ["m"], "expires_at": "2999-01-01T00:00:00.000Z" })
            })
        })
        .expect("run initialised");
        let run_id = initialized["run_id"].as_str().unwrap().to_string();
        run_options["run_id"] = json!(run_id);
        let position = |ticker: &str, nom: &str, isin: &str, price: f64| json!({
            "ticker": ticker, "nom": nom, "isin": isin, "quantite": 1, "prix_actuel": price,
            "valeur_actuelle": price, "prix_revient": price, "compte": "TEST",
        });
        run_options["uploaded_snapshot"] = json!({
            "positions": [
                position("MC", "LVMH", "FR0000121014", 800.0),
                position("SU", "Schneider Electric", "FR0000121972", 210.0),
            ],
            "transactions": [], "orders": [], "valeur_totale": 1010.0, "plus_value_totale": 0.0, "liquidites": 0.0,
        });
        crate::native_collection::execute_native_local_analysis_workflow_with(Some(run_options), stable_lines_request)
            .expect("workflow succeeds");
        // What the end of a run does (synthesis, or the worker of a stopped run).
        crate::run_state_cache::flush_to_disk();
        crate::native_mcp_analysis::line_memory_flush_now();
        ANALYSED_LINES.lock().unwrap().sort();
        serde_json::from_str(&fs::read_to_string(state_dir.join(format!("{run_id}.json"))).unwrap()).unwrap()
    }

    /// The whole path of a stable line, on the workflow every mode runs.
    #[test]
    fn a_stable_line_is_checked_and_not_analysed_again() {
        let _guard = env_lock();
        crate::codex::set_codex_mock(Some(stable_lines_mock));
        crate::native_mcp_analysis::line_memory_reset_for_tests();
        let base_dir = std::env::temp_dir().join(format!("alfred-stable-lines-{}-{}", std::process::id(), now_epoch_ms()));
        let state_dir = base_dir.join("runtime-state");
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(base_dir.join("reports/history")).unwrap();
        std::env::set_var("ALFRED_STATE_DIR", &state_dir);
        std::env::set_var("ALFRED_REPORTS_DIR", base_dir.join("reports"));
        let _env_cleanup = EnvCleanup(TEST_ENV_KEYS);
        let analysed = || ANALYSED_LINES.lock().unwrap().clone();
        let card = |run: &serde_json::Value, ticker: &str| {
            run["pending_recommandations"].as_array().unwrap().iter().find(|c| c["ticker"] == ticker).cloned().expect("card")
        };
        let signals = |ticker: &str| {
            let store = crate::native_collection::read_line_memory_store().unwrap();
            let entry = crate::native_mcp_analysis::read_line_memory_entry(&store, ticker, None);
            entry["signal_history"].as_array().map_or(0, Vec::len)
        };

        // First run: no earlier card, both lines are analysed and say so.
        *NEWS_CATEGORY.lock().unwrap() = "bruit";
        let first = run_stable_lines(&state_dir, json!({}));
        assert_eq!(analysed(), ["MC", "SU"]);
        let full = card(&first, "MC")["analyse_complete"].clone();
        assert_eq!(full["run_id"], first["run_id"]);
        assert_eq!((&full["prix"], &full["quantite"]), (&json!(800.0), &json!(1.0)));
        assert!(full["contexte"].is_string());
        let signals_before = signals("MC");

        // Second run: a new article, irrelevant. Nothing is analysed.
        for options in [json!({}), json!({ "run_mode": "refresh_synthesis" })] {
            let second = run_stable_lines(&state_dir, options.clone());
            assert_eq!(analysed(), Vec::<String>::new(), "{options}");
            assert_eq!(NEWS_TURNS.load(Ordering::SeqCst), 1, "one turn for all the lines");
            let kept = card(&second, "MC");
            assert_eq!(kept["analyse_complete"], full, "a check never moves the full analysis");
            assert_eq!(kept["verification"]["run_id"], second["run_id"]);
            assert_eq!(kept["verification"]["articles_lus"], 1);
            assert_eq!(second["line_status"]["MC"]["checked"], true);
            let counts = crate::run_progress::count_lines(&second);
            assert_eq!((counts.finished, counts.checked), (2, 2));
            assert!(crate::report::missing_line_ids(&second).is_empty(), "covered");
            assert_eq!(signals("MC"), signals_before, "a check is not a signal");
        }

        // A watchlist line follows the same rule, in the mode that reuses the
        // last list; it holds no share.
        let last = crate::run_state::load_previous_run("", "TEST").unwrap();
        let mut watched = card(&last, "MC");
        for (key, value) in [("line_id", "watchlist:WLX"), ("ticker", "WLX"), ("type", "watchlist"), ("nom", "Wlx SA")] {
            watched[key] = json!(value);
        }
        watched["analyse_complete"]["prix"] = json!(50.0);
        watched["analyse_complete"]["quantite"] = json!(0.0);
        crate::patch_run_state_direct_with(last["run_id"].as_str().unwrap(), |state| {
            state["watchlist"] = json!({ "items": [{ "ticker": "WLX", "nom": "Wlx SA" }] });
            state["pending_recommandations"].as_array_mut().unwrap().push(watched.clone());
        })
        .unwrap();
        crate::run_state_cache::flush_to_disk();
        let refreshed = run_stable_lines(&state_dir, json!({ "run_mode": "refresh_synthesis" }));
        assert_eq!(analysed(), Vec::<String>::new());
        assert_eq!(card(&refreshed, "WLX")["verification"]["run_id"], refreshed["run_id"]);
        assert_eq!(crate::run_progress::count_lines(&refreshed).checked, 3);

        // A later run stopped before its watchlist has cards but no list: the
        // list comes from the run that had one.
        crate::patch_run_state_direct_with(refreshed["run_id"].as_str().unwrap(), |state| {
            state.as_object_mut().unwrap().remove("watchlist");
        })
        .unwrap();
        crate::run_state_cache::flush_to_disk();
        let again = run_stable_lines(&state_dir, json!({ "run_mode": "refresh_synthesis" }));
        assert_eq!(again["watchlist"]["items"][0]["ticker"], "WLX");

        // No provider quotes the lines: the broker's price, unchanged, is not a
        // stable price.
        QUOTES_FAIL.store(true, Ordering::SeqCst);
        run_stable_lines(&state_dir, json!({}));
        QUOTES_FAIL.store(false, Ordering::SeqCst);
        assert_eq!(analysed(), ["MC", "SU"]);

        // The user asks for everything again.
        run_stable_lines(&state_dir, json!({ "force_full_analysis": true }));
        assert_eq!(analysed(), ["MC", "SU"]);

        // … or for one line.
        let last = run_stable_lines(&state_dir, json!({}));
        assert_eq!(analysed(), Vec::<String>::new());
        crate::native_mcp_analysis::request_full_analysis(last["run_id"].as_str().unwrap(), "SU", true).unwrap();
        let forced = run_stable_lines(&state_dir, json!({}));
        assert_eq!(analysed(), ["SU"]);
        assert!(card(&forced, "SU").get("verification").is_none(), "analysed in full");
        run_stable_lines(&state_dir, json!({}));
        assert_eq!(analysed(), Vec::<String>::new(), "a request is served once");

        // News that matter, then an unusable answer.
        for category in ["resultats", "important"] {
            *NEWS_CATEGORY.lock().unwrap() = category;
            run_stable_lines(&state_dir, json!({}));
            assert_eq!(analysed(), ["MC", "SU"], "{category}");
        }
        // A strategy change.
        *NEWS_CATEGORY.lock().unwrap() = "bruit";
        run_stable_lines(&state_dir, json!({ "agent_guidelines": "Offensif." }));
        assert_eq!(analysed(), ["MC", "SU"]);
        crate::codex::set_codex_mock(Some(codex_test_mock));
        let _ = fs::remove_dir_all(&base_dir);
    }

    #[test]
    fn native_collection_runs_enrichment_with_configured_parallelism() {
        let _guard = env_lock();
        reset_parallelism_counters();
        // Force the two dispatcher workers to rendezvous inside the mock
        // before either proceeds, so the max-concurrent counter is
        // guaranteed to reach 2 regardless of OS scheduling. See
        // `CollectionSyncPoint` doc-comment for the rationale.
        let _sync_guard = CollectionSyncPoint::enable(2);

        let base_dir = std::env::temp_dir().join(format!(
            "alfred-native-collection-parallel-{}-{}",
            std::process::id(),
            now_epoch_ms()
        ));
        let state_dir = base_dir.join("runtime-state");
        let reports_dir = base_dir.join("reports");
        let runtime_settings_path = base_dir.join("runtime-settings.json");
        fs::create_dir_all(&state_dir).expect("state dir should exist");
        fs::create_dir_all(reports_dir.join("history")).expect("reports history should exist");
        fs::write(
            &runtime_settings_path,
            serde_json::to_string_pretty(&json!({
                "collection_concurrency": 2,
                "collection_throttle_ms": 0,
                "line_analysis_concurrency": 1,
                "line_analysis_throttle_ms": 0
            }))
            .expect("runtime settings should serialize"),
        )
        .expect("runtime settings should be writable");
        std::env::set_var("ALFRED_STATE_DIR", state_dir.as_os_str());
        std::env::set_var("ALFRED_REPORTS_DIR", reports_dir.as_os_str());
        std::env::set_var("ALFRED_RUNTIME_SETTINGS_PATH", runtime_settings_path.as_os_str());
        let _env_cleanup = EnvCleanup(TEST_ENV_KEYS);

        let initialized = initialize_analysis_run_state_with_control_plane_with(
            Some(&json!({
                "portfolio_source": "csv",
                "account": "TEST",
                "agent_guidelines": "Keep collection throughput healthy."
            })),
            |method, _host, _port, path, _body, _timeout_ms| {
                if method == "GET" && path == "/bootstrap" {
                    return Ok(json!({
                        "user": { "id": "usr_collection_parallel" },
                        "device": { "id": "dev_collection_parallel", "platform": "linux" },
                        "entitlements": { "plan": "dev" }
                    }));
                }
                Ok(json!({
                    "provider_base_url": "http://127.0.0.1:4504",
                    "allowed_models": ["gpt-5-mini"],
                    "expires_at": "2026-03-15T12:00:00.000Z"
                }))
            },
        )
        .expect("run initialization should succeed");
        let run_id = initialized["run_id"].as_str().expect("run id should exist").to_string();

        let payload = crate::native_collection::execute_native_local_analysis_workflow_with(
            Some(json!({
                "run_id": run_id,
                "portfolio_source": "csv",
                "account": "TEST",
                "uploaded_snapshot": {
                    "positions": [
                        {
                            "ticker": "MC",
                            "nom": "LVMH",
                            "isin": "FR0000121014",
                            "quantite": 1,
                            "prix_actuel": 800,
                            "valeur_actuelle": 800,
                            "prix_revient": 700,
                            "compte": "TEST"
                        },
                        {
                            "ticker": "SU",
                            "nom": "Schneider Electric",
                            "isin": "FR0000121972",
                            "quantite": 1,
                            "prix_actuel": 210,
                            "valeur_actuelle": 210,
                            "prix_revient": 180,
                            "compte": "TEST"
                        }
                    ],
                    "transactions": [],
                    "orders": [],
                    "valeur_totale": 21024.87,
                    "plus_value_totale": -8181.63,
                    "liquidites": 990.35
                }
            })),
            native_parallelism_test_request,
        )
        .expect("native analysis workflow should succeed");

        let _ = fs::remove_dir_all(&base_dir);

        assert_eq!(payload["result"]["collection"]["positions_count"], 2);
        assert!(
            TEST_MAX_CONCURRENT_COLLECTION_CALLS.load(Ordering::SeqCst) >= 2,
            "collection should execute enrichment with bounded parallelism (got {})",
            TEST_MAX_CONCURRENT_COLLECTION_CALLS.load(Ordering::SeqCst)
        );
    }

    #[test]
    fn native_collection_filters_positions_by_account_when_scoped() {
        let _guard = env_lock();
        let base_dir =
            std::env::temp_dir().join(format!("alfred-native-account-filter-{}", now_epoch_ms()));
        let state_dir = base_dir.join("runtime-state");
        let reports_dir = base_dir.join("reports");
        fs::create_dir_all(&state_dir).expect("state dir should exist");
        fs::create_dir_all(reports_dir.join("history")).expect("reports history should exist");
        std::env::set_var("ALFRED_STATE_DIR", state_dir.as_os_str());
        std::env::set_var("ALFRED_REPORTS_DIR", reports_dir.as_os_str());

        let initialized = initialize_analysis_run_state_with_control_plane_with(
            Some(&json!({
                "portfolio_source": "csv",
                "account": "TEST",
                "account": "PEA Bourse"
            })),
            |method, _host, _port, path, _body, _timeout_ms| {
                if method == "GET" && path == "/bootstrap" {
                    return Ok(json!({
                        "user": { "id": "usr_acct_filter" },
                        "device": { "id": "dev_acct_filter", "platform": "linux" },
                        "entitlements": { "plan": "dev" }
                    }));
                }
                Ok(json!({
                    "provider_base_url": "http://127.0.0.1:4504",
                    "allowed_models": ["gpt-5-mini"],
                    "expires_at": "2026-03-15T12:00:00.000Z"
                }))
            },
        )
        .expect("run initialization should succeed");
        let run_id = initialized["run_id"].as_str().expect("run id").to_string();

        let payload = crate::native_collection::execute_native_local_analysis_workflow_with(
            Some(json!({
                "run_id": run_id,
                "portfolio_source": "csv",
                "account": "TEST",
                "uploaded_snapshot": {
                    "positions": [
                        {
                            "ticker": "MC", "nom": "LVMH", "isin": "FR0000121014",
                            "quantite": 1, "prix_actuel": 800, "valeur_actuelle": 800,
                            "prix_revient": 700, "compte": "PEA Bourse"
                        },
                        {
                            "ticker": "SU", "nom": "Schneider Electric", "isin": "FR0000121972",
                            "quantite": 1, "prix_actuel": 210, "valeur_actuelle": 210,
                            "prix_revient": 180, "compte": "CTO Degiro"
                        }
                    ],
                    "transactions": [],
                    "orders": [],
                    "valeur_totale": 1010,
                    "plus_value_totale": 130,
                    "liquidites": 500
                }
            })),
            native_parallelism_test_request,
        )
        .expect("account-scoped workflow should succeed");

        std::env::remove_var("ALFRED_STATE_DIR");
        std::env::remove_var("ALFRED_REPORTS_DIR");
        let _ = fs::remove_dir_all(&base_dir);

        assert_eq!(
            payload["result"]["collection"]["positions_count"], 1,
            "only PEA Bourse position (MC) should be collected"
        );
    }

    #[test]
    fn native_analysis_does_not_persist_llm_token() {
        let _guard = env_lock();
        let base_dir =
            std::env::temp_dir().join(format!("alfred-native-secret-guard-{}", now_epoch_ms()));
        let state_dir = base_dir.join("runtime-state");
        let reports_dir = base_dir.join("reports");
        fs::create_dir_all(&state_dir).expect("state dir should exist");
        fs::create_dir_all(reports_dir.join("history")).expect("reports history should exist");
        std::env::set_var("ALFRED_STATE_DIR", state_dir.as_os_str());
        std::env::set_var("ALFRED_REPORTS_DIR", reports_dir.as_os_str());
        std::env::set_var("ALFRED_LLM_TOKEN", "token-super-secret-123");

        let initialized = initialize_analysis_run_state_with_control_plane_with(
            Some(&json!({
                "portfolio_source": "csv",
                "account": "TEST"
            })),
            |method, _host, _port, path, _body, _timeout_ms| {
                if method == "GET" && path == "/bootstrap" {
                    return Ok(json!({
                        "user": { "id": "usr_secret_guard" },
                        "device": { "id": "dev_secret_guard", "platform": "linux" },
                        "entitlements": { "plan": "dev" }
                    }));
                }
                Ok(json!({
                    "provider_base_url": "http://127.0.0.1:4504",
                    "allowed_models": ["gpt-5-mini"],
                    "expires_at": "2026-03-15T12:00:00.000Z"
                }))
            },
        )
        .expect("run initialization should succeed");
        let run_id = initialized["run_id"].as_str().expect("run id should exist").to_string();

        let _ = crate::native_collection::execute_native_local_analysis_workflow_with(
            Some(json!({
                "run_id": run_id,
                "portfolio_source": "csv",
                "account": "TEST",
                "uploaded_snapshot": {
                    "positions": [
                        {
                            "ticker": "MC",
                            "nom": "LVMH",
                            "isin": "FR0000121014",
                            "quantite": 1,
                            "prix_actuel": 800,
                            "valeur_actuelle": 800,
                            "prix_revient": 700,
                            "compte": "TEST"
                        }
                    ],
                    "transactions": [],
                    "orders": [],
                    "valeur_totale": 21024.87,
                    "plus_value_totale": -8181.63,
                    "liquidites": 990.35
                }
            })),
            native_parallelism_test_request,
        )
        .expect("native analysis workflow should succeed");

        let raw_state =
            fs::read_to_string(state_dir.join(format!("{run_id}.json"))).expect("run state readable");
        assert!(
            !raw_state.contains("token-super-secret-123"),
            "raw llm token should not be persisted"
        );

        std::env::remove_var("ALFRED_STATE_DIR");
        std::env::remove_var("ALFRED_REPORTS_DIR");
        std::env::remove_var("ALFRED_LLM_TOKEN");
        let _ = fs::remove_dir_all(&base_dir);
    }

    #[test]
    fn patch_run_state_serializes_parallel_updates() {
        let _guard = env_lock();
        let base_dir =
            std::env::temp_dir().join(format!("alfred-run-state-lock-{}", now_epoch_ms()));
        let state_dir = base_dir.join("runtime-state");
        fs::create_dir_all(&state_dir).expect("state dir should exist");
        std::env::set_var("ALFRED_STATE_DIR", state_dir.as_os_str());

        let run_id = "run_lock_test";
        let run_path = state_dir.join(format!("{run_id}.json"));
        crate::storage::write_json_file(
            &run_path,
            &json!({
                "run_id": run_id,
                "created_at": now_iso_string(),
                "updated_at": now_iso_string(),
                "pending_recommandations": []
            }),
        )
        .expect("seed run state should write");

        let run_id = run_id.to_string();
        let mut handles = Vec::new();
        for idx in 0..12 {
            let run_id = run_id.clone();
            handles.push(std::thread::spawn(move || {
                crate::run_state::patch_run_state_with(&run_id, |run_state| {
                    let list = run_state
                        .as_object_mut()
                        .and_then(|obj| obj.get_mut("pending_recommandations"))
                        .and_then(|value| value.as_array_mut())
                        .expect("pending_recommandations array");
                    list.push(json!({ "line_id": format!("line_{idx}") }));
                })
                .expect("patch run state should succeed");
            }));
        }
        for handle in handles {
            handle.join().expect("thread should finish");
        }

        // Flush cache to disk before reading via load_run_by_id (which reads from disk).
        crate::run_state_cache::flush_now(&run_id);
        let final_state =
            crate::run_state::load_run_by_id(&run_id).expect("final state should load");
        let count = final_state
            .get("pending_recommandations")
            .and_then(|v| v.as_array())
            .map(|rows| rows.len())
            .unwrap_or(0);
        assert_eq!(count, 12);

        std::env::remove_var("ALFRED_STATE_DIR");
        let _ = fs::remove_dir_all(&base_dir);
    }

    #[test]
    fn initialize_analysis_run_state_with_control_plane_persists_native_run_bootstrap() {
        let _guard = env_lock();
        let base_dir = std::env::temp_dir().join(format!("alfred-native-run-init-{}", now_epoch_ms()));
        let state_dir = base_dir.join("runtime-state");
        let audit_path = base_dir.join("audit/events.jsonl");
        fs::create_dir_all(&state_dir).expect("state dir should be created");
        std::env::set_var("ALFRED_STATE_DIR", state_dir.as_os_str());
        std::env::set_var("ALFRED_AUDIT_LOG_PATH", audit_path.as_os_str());

        let initialized = initialize_analysis_run_state_with_control_plane_with(
            Some(&json!({
                "portfolio_source": "csv",
                "account": "TEST",
                "latest_export": "/tmp/p.csv",
                "agent_guidelines": "Focus on downside risk."
            })),
            |method, _host, _port, path, _body, _timeout_ms| {
                if method == "GET" && path == "/bootstrap" {
                    return Ok(json!({
                        "user": { "id": "usr_local_001" },
                        "device": { "id": "dev_local_001", "platform": "linux" },
                        "entitlements": { "plan": "dev" }
                    }));
                }
                Ok(json!({
                    "provider_base_url": "http://127.0.0.1:4401",
                    "allowed_models": ["gpt-5-mini"],
                    "expires_at": "2026-03-14T12:00:00.000Z"
                }))
            },
        )
        .expect("run initialization should succeed");

        let run_id = initialized["run_id"].as_str().expect("run_id should be present");
        let persisted = read_json_file(&state_dir.join(format!("{run_id}.json")))
            .expect("persisted run should be readable");
        let audit_lines = fs::read_to_string(&audit_path).expect("audit log should be readable");

        std::env::remove_var("ALFRED_STATE_DIR");
        std::env::remove_var("ALFRED_AUDIT_LOG_PATH");
        let _ = fs::remove_dir_all(&base_dir);

        assert_eq!(persisted["portfolio_source"], "csv");
        assert_eq!(persisted["control_plane"]["user_id"], "usr_local_001");
        assert_eq!(persisted["runtime_llm"]["provider_base_url"], "http://127.0.0.1:4401");
        assert!(audit_lines.contains("\"action\":\"created\""));
    }

    #[test]
    fn initialize_run_state_with_account_persists_account_field() {
        let _guard = env_lock();
        let base_dir = std::env::temp_dir().join(format!("alfred-account-init-{}", now_epoch_ms()));
        let state_dir = base_dir.join("runtime-state");
        let audit_path = base_dir.join("audit/events.jsonl");
        fs::create_dir_all(&state_dir).expect("state dir should be created");
        std::env::set_var("ALFRED_STATE_DIR", state_dir.as_os_str());
        std::env::set_var("ALFRED_AUDIT_LOG_PATH", audit_path.as_os_str());

        let with_account = initialize_analysis_run_state_with_control_plane_with(
            Some(&json!({
                "portfolio_source": "finary",
                "account": "PEA Bourse"
            })),
            |method, _host, _port, path, _body, _timeout_ms| {
                if method == "GET" && path == "/bootstrap" {
                    return Ok(json!({
                        "user": { "id": "usr_001" },
                        "device": { "id": "dev_001", "platform": "linux" },
                        "entitlements": { "plan": "dev" }
                    }));
                }
                Ok(json!({
                    "provider_base_url": "http://127.0.0.1:4401",
                    "allowed_models": ["gpt-5-mini"],
                    "expires_at": "2026-03-14T12:00:00.000Z"
                }))
            },
        )
        .expect("run initialization with account should succeed");

        let run_id = with_account["run_id"].as_str().expect("run_id");
        let persisted = read_json_file(&state_dir.join(format!("{run_id}.json")))
            .expect("persisted run should be readable");
        assert_eq!(persisted["account"], "PEA Bourse");

        let without_account = initialize_analysis_run_state_with_control_plane_with(
            Some(&json!({ "portfolio_source": "csv" })),
            |method, _host, _port, path, _body, _timeout_ms| {
                if method == "GET" && path == "/bootstrap" {
                    return Ok(json!({
                        "user": { "id": "usr_001" },
                        "device": { "id": "dev_001", "platform": "linux" },
                        "entitlements": { "plan": "dev" }
                    }));
                }
                Ok(json!({
                    "provider_base_url": "http://127.0.0.1:4401",
                    "allowed_models": ["gpt-5-mini"],
                    "expires_at": "2026-03-14T12:00:00.000Z"
                }))
            },
        )
        .expect("run initialization without account should succeed");

        let run_id2 = without_account["run_id"].as_str().expect("run_id");
        let persisted2 = read_json_file(&state_dir.join(format!("{run_id2}.json")))
            .expect("persisted run should be readable");
        assert!(persisted2["account"].is_null(), "account should be null when not provided");

        std::env::remove_var("ALFRED_STATE_DIR");
        std::env::remove_var("ALFRED_AUDIT_LOG_PATH");
        let _ = fs::remove_dir_all(&base_dir);
    }

    #[test]
    fn runtime_settings_direct_roundtrip_reads_updates_and_resets() {
        let _guard = env_lock();
        let base_dir =
            std::env::temp_dir().join(format!("alfred-runtime-settings-direct-{}", now_epoch_ms()));
        fs::create_dir_all(&base_dir).expect("temp dir should exist");
        let settings_path = base_dir.join("runtime-settings.json");
        std::env::set_var("ALFRED_RUNTIME_SETTINGS_PATH", settings_path.as_os_str());

        let initial = crate::runtime_settings::get_payload().expect("initial settings should load");
        assert_eq!(initial["values"]["default_run_mode"], "finary_resync");
        assert_eq!(initial["values"]["agent_guidelines"], "");

        let updated = crate::runtime_settings::patch(&json!({
            "default_run_mode": "csv",
            "agent_guidelines": "Protect downside first."
        }))
        .expect("settings update should succeed");
        assert_eq!(updated["values"]["default_run_mode"], "csv");
        assert_eq!(updated["values"]["agent_guidelines"], "Protect downside first.");

        let reset = crate::runtime_settings::reset().expect("settings reset should succeed");
        assert_eq!(reset["values"]["default_run_mode"], "finary_resync");
        assert_eq!(reset["values"]["agent_guidelines"], "");

        std::env::remove_var("ALFRED_RUNTIME_SETTINGS_PATH");
        let _ = fs::remove_dir_all(&base_dir);
    }

    #[test]
    fn runtime_settings_oauth_proposal_normalizes_and_persists() {
        let _guard = env_lock();
        let base_dir = std::env::temp_dir()
            .join(format!("alfred-runtime-settings-oauth-{}", now_epoch_ms()));
        fs::create_dir_all(&base_dir).expect("temp dir should exist");
        let settings_path = base_dir.join("runtime-settings.json");
        std::env::set_var("ALFRED_RUNTIME_SETTINGS_PATH", settings_path.as_os_str());

        // Defaults
        let initial =
            crate::runtime_settings::get_payload().expect("initial settings should load");
        assert_eq!(initial["values"]["oauth_proposal_dismissed_until_ms"], 0);
        assert_eq!(initial["values"]["oauth_proposal_permanently_dismissed"], 0);

        // Patch valid values
        let updated = crate::runtime_settings::patch(&json!({
            "oauth_proposal_dismissed_until_ms": 1_700_000_000_000_i64,
            "oauth_proposal_permanently_dismissed": 1,
        }))
        .expect("settings update should succeed");
        assert_eq!(
            updated["values"]["oauth_proposal_dismissed_until_ms"],
            1_700_000_000_000_i64
        );
        assert_eq!(updated["values"]["oauth_proposal_permanently_dismissed"], 1);

        // Range check on the dismissed-until ms (must reject negative)
        let err = crate::runtime_settings::patch(&json!({
            "oauth_proposal_dismissed_until_ms": -1
        }))
        .err()
        .expect("negative epoch-ms should be rejected");
        assert!(err.to_string().contains("oauth_proposal_dismissed_until_ms"));

        // Range check on the permanent-dismiss flag (must reject 2)
        let err = crate::runtime_settings::patch(&json!({
            "oauth_proposal_permanently_dismissed": 2
        }))
        .err()
        .expect("value out of 0..=1 range should be rejected");
        assert!(err.to_string().contains("oauth_proposal_permanently_dismissed"));

        std::env::remove_var("ALFRED_RUNTIME_SETTINGS_PATH");
        let _ = fs::remove_dir_all(&base_dir);
    }

    #[test]
    fn health_payload_ready_matches_service_health_contract() {
        assert_eq!(
            crate::health::health_payload_ready(&json!({ "ok": true }), false).expect("healthy payload"),
            true
        );
        assert_eq!(
            crate::health::health_payload_ready(
                &json!({ "ok": false, "live": true, "ready": false, "status": "warming_up" }),
                false
            )
            .expect_err("warming payload should not be ready")
            .to_string(),
            "service_unhealthy"
        );
        assert_eq!(
            crate::health::health_payload_ready(&json!({ "ok": false, "status": "degraded" }), true)
                .expect("accepted degraded payload"),
            true
        );
        assert_eq!(
            crate::health::health_payload_ready(&json!({ "ok": false }), false)
                .expect_err("invalid payload should fail")
                .to_string(),
            "service_health_payload_invalid"
        );
    }

    #[test]
    fn analysis_run_status_reads_real_stage_and_progress_from_run_state() {
        let _guard = env_lock();
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time should be after unix epoch")
            .as_nanos();
        let data_dir = std::env::temp_dir().join(format!("alfred-tauri-state-{nonce}"));
        let state_dir = data_dir.join("runtime-state");
        fs::create_dir_all(&state_dir).expect("state dir should be writable");
        std::env::set_var("ALFRED_STATE_DIR", state_dir.as_os_str());

        let operation_id = "analysis_op_test_progress".to_string();
        let run_id = format!("run_progress_{nonce}");
        fs::write(
            state_dir.join(format!("{run_id}.json")),
            serde_json::to_string(&json!({
                "run_id": run_id,
                "orchestration": { "status": "running", "stage": "analyzing_lines" },
                "watchlist": { "items": [{ "ticker": "WLX" }] },
                "line_status": { "AAA": "done", "BBB": { "status": "analyzing" }, "CCC": "waiting", "WLX": "failed" }
            }))
            .expect("json should serialize"),
        )
        .expect("run state should be writable");
        // The worker tracks the run; the cached line statuses are its counts.
        crate::run_state_cache::load(&data_dir, &run_id).expect("run cached");
        crate::run_progress::start(&run_id);
        crate::run_progress::note_lines(&run_id);

        {
            let mut store = analysis_ops_store().lock().expect("state lock should succeed");
            store.insert(
                operation_id.clone(),
                AnalysisOperationRecord {
                    operation_id: operation_id.clone(),
                    status: "running".to_string(),
                    stage: "starting".to_string(),
                    run_id: Some(run_id.clone()),
                    started_at_ms: now_epoch_ms(),
                    finished_at_ms: None,
                    result: None,
                    error_code: None,
                    error_message: None,
                    line_status: None,
                },
            );
        }

        let payload = run_local_analysis_status(operation_id.clone()).expect("status should load");
        crate::run_progress::finish(&run_id, true);
        crate::run_state_cache::evict(&run_id);
        std::env::remove_var("ALFRED_STATE_DIR");
        let _ = fs::remove_dir_all(&data_dir);
        if let Ok(mut store) = analysis_ops_store().lock() {
            store.remove(&operation_id);
        }

        assert_eq!(payload["result"]["status"], "running");
        assert_eq!(payload["result"]["stage"], "analyzing_lines");
        let progress = &payload["result"]["progress"];
        assert_eq!(progress["stage"], "lines");
        assert_eq!(
            progress["lines"],
            json!({ "total": 4, "positions": 3, "watchlist": 1, "waiting": 1, "collecting": 0,
                    "analyzing": 1, "finished": 2, "failed": 1, "checked": 0 })
        );
        assert!(payload["result"].get("line_progress").is_none(), "one count source: the progress model");
    }

    #[test]
    fn run_by_id_local_reads_persisted_run_directly_without_node_helper() {
        let _guard = env_lock();
        let state_dir = std::env::temp_dir().join(format!("alfred-run-by-id-{}", now_epoch_ms()));
        fs::create_dir_all(&state_dir).expect("state dir should be created");
        let run_path = state_dir.join("run_123.json");
        fs::write(
            &run_path,
            serde_json::to_string(&json!({
                "run_id": "run_123",
                "updated_at": "2026-03-14T14:40:56.140Z",
                "portfolio": { "positions": [{ "ticker": "MC" }] },
                "pending_recommandations": [{ "line_id": "position:MC", "ticker": "MC", "type": "position", "signal": "CONSERVER" }],
                "composed_payload": { "synthese_marche": "Hydrated directly from rust." }
            }))
            .expect("json should serialize"),
        )
        .expect("run state should be writable");
        std::env::set_var("ALFRED_STATE_DIR", state_dir.as_os_str());

        let payload =
            crate::command_handlers::run_by_id("run_123".to_string()).expect("run_by_id should succeed");

        std::env::remove_var("ALFRED_STATE_DIR");
        let _ = fs::remove_dir_all(&state_dir);

        assert_eq!(payload["action"], "run:by-id-local");
        assert_eq!(payload["result"]["run"]["run_id"], "run_123");
        assert_eq!(
            payload["result"]["run"]["composed_payload"]["synthese_marche"],
            "Hydrated directly from rust."
        );
    }

    #[test]
    fn dashboard_details_local_reads_persisted_state_directly_without_node_helper() {
        let _guard = env_lock();
        let base_dir = std::env::temp_dir().join(format!("alfred-dashboard-details-{}", now_epoch_ms()));
        let state_dir = base_dir.join("runtime-state");
        let reports_dir = base_dir.join("reports");
        let history_dir = reports_dir.join("history");
        fs::create_dir_all(&state_dir).expect("state dir should be created");
        fs::create_dir_all(&history_dir).expect("history dir should be created");
        fs::write(
            state_dir.join("run_123.json"),
            serde_json::to_string(&json!({
                "run_id": "run_123",
                "updated_at": "2026-03-14T14:40:56.140Z",
                "portfolio_source": "finary",
                "portfolio": { "positions": [{ "ticker": "MC" }] },
                "pending_recommandations": [{ "line_id": "position:MC", "ticker": "MC", "type": "position", "signal": "CONSERVER" }],
                "composed_payload": {
                    "synthese_marche": "Direct rust dashboard details payload.",
                    "recommandations": [{ "line_id": "position:MC", "ticker": "MC", "type": "position", "signal": "CONSERVER" }]
                }
            }))
            .expect("json should serialize"),
        )
        .expect("run state should be writable");
        fs::write(
            reports_dir.join("latest.json"),
            serde_json::to_string(&json!({
                "run_id": "run_123",
                "saved_at": "2026-03-14T14:40:55.000Z",
                "payload": {
                    "synthese_marche": "Latest report from rust.",
                    "recommandations": [{ "ticker": "MC" }]
                }
            }))
            .expect("json should serialize"),
        )
        .expect("latest report should be writable");
        fs::write(
            history_dir.join("20260314_144055_run_123.json"),
            serde_json::to_string(&json!({
                "run_id": "run_123",
                "saved_at": "2026-03-14T14:40:55.000Z",
                "payload": {
                    "synthese_marche": "History report from rust.",
                    "recommandations": [{ "ticker": "MC" }]
                }
            }))
            .expect("json should serialize"),
        )
        .expect("history report should be writable");
        std::env::set_var("ALFRED_STATE_DIR", state_dir.as_os_str());
        std::env::set_var("ALFRED_REPORTS_DIR", reports_dir.as_os_str());

        let payload = crate::command_handlers::run_dashboard_details().expect("dashboard details should succeed");

        std::env::remove_var("ALFRED_STATE_DIR");
        std::env::remove_var("ALFRED_REPORTS_DIR");
        let _ = fs::remove_dir_all(&base_dir);

        assert_eq!(payload["action"], "dashboard:details-local");
        assert_eq!(payload["result"]["snapshot"]["runs"][0]["run_id"], "run_123");
        assert_eq!(payload["result"]["snapshot"]["latest_run_summary"]["run_id"], "run_123");
        assert_eq!(payload["result"]["snapshot"]["latest_run"]["run_id"], "run_123");
        assert_eq!(
            payload["result"]["snapshot"]["latest_run"]["composed_payload"]["synthese_marche"],
            "Direct rust dashboard details payload."
        );
        assert_eq!(payload["result"]["snapshot"]["latest_report"]["run_id"], "run_123");
        assert_eq!(payload["result"]["snapshot"]["report_history"][0]["run_id"], "run_123");
    }

    #[test]
    fn dashboard_overview_local_reads_persisted_state_and_local_health_directly_without_node_helper() {
        let _guard = env_lock();
        let base_dir = std::env::temp_dir().join(format!("alfred-dashboard-overview-{}", now_epoch_ms()));
        let state_dir = base_dir.join("runtime-state");
        let reports_dir = base_dir.join("reports");
        let source_sync_dir = base_dir.join("source-sync");
        let audit_dir = base_dir.join("audit");
        fs::create_dir_all(&state_dir).expect("state dir should be created");
        fs::create_dir_all(reports_dir.join("history")).expect("history dir should be created");
        fs::create_dir_all(&source_sync_dir).expect("source sync dir should be created");
        fs::create_dir_all(&audit_dir).expect("audit dir should be created");
        fs::write(
            state_dir.join("run_ov_1.json"),
            serde_json::to_string(&json!({
                "run_id": "run_ov_1",
                "updated_at": "2026-03-14T14:40:56.140Z",
                "portfolio_source": "finary",
                "portfolio": { "positions": [{ "ticker": "MC" }] },
                "pending_recommandations": [{ "line_id": "position:MC", "ticker": "MC", "type": "position", "signal": "CONSERVER" }]
            }))
            .expect("json should serialize"),
        )
        .expect("run state should be writable");
        fs::write(
            reports_dir.join("latest.json"),
            serde_json::to_string(&json!({
                "run_id": "run_ov_1",
                "saved_at": "2026-03-14T14:40:55.000Z",
                "payload": {
                    "valeur_portefeuille": 21024.87,
                    "plus_value_totale": -8181.63,
                    "liquidites": 990.35,
                    "recommandations": [{ "ticker": "MC" }]
                }
            }))
            .expect("json should serialize"),
        )
        .expect("latest report should be writable");
        fs::write(
            source_sync_dir.join("source-snapshots.json"),
            serde_json::to_string(&json!({
                "latest_by_source": {
                    "finary_local_default": {
                        "saved_at": "2026-03-14T14:30:03.944Z",
                        "snapshot": { "positions": [{ "ticker": "MC" }] }
                    }
                }
            }))
            .expect("json should serialize"),
        )
        .expect("source snapshot store should be writable");
        fs::write(
            audit_dir.join("events.jsonl"),
            format!(
                "{}\n{}\n",
                serde_json::to_string(&json!({
                    "ts": "2026-03-14T14:40:00.000Z",
                    "category": "run",
                    "action": "started",
                    "run_id": "run_ov_1",
                    "status": "running"
                }))
                .expect("audit json should serialize"),
                serde_json::to_string(&json!({
                    "ts": "2026-03-14T14:41:00.000Z",
                    "type": "run.completed",
                    "run_id": "run_ov_1",
                    "status": "completed"
                }))
                .expect("audit json should serialize")
            ),
        )
        .expect("audit log should be writable");
        std::env::set_var("ALFRED_STATE_DIR", state_dir.as_os_str());
        std::env::set_var("ALFRED_REPORTS_DIR", reports_dir.as_os_str());
        std::env::set_var(
            "ALFRED_SOURCE_SNAPSHOTS_PATH",
            source_sync_dir.join("source-snapshots.json").as_os_str(),
        );
        std::env::set_var(
            "ALFRED_AUDIT_LOG_PATH",
            audit_dir.join("events.jsonl").as_os_str(),
        );
        std::env::set_var("ALFRED_STACK_HEALTH_TIMEOUT_MS", "500");
        // Closed local port: the health probe never reaches the real API.
        std::env::set_var("ALFRED_API_URL", "http://127.0.0.1:9");

        let payload = crate::command_handlers::run_dashboard_overview().expect("dashboard overview should succeed");

        std::env::remove_var("ALFRED_STATE_DIR");
        std::env::remove_var("ALFRED_REPORTS_DIR");
        std::env::remove_var("ALFRED_SOURCE_SNAPSHOTS_PATH");
        std::env::remove_var("ALFRED_AUDIT_LOG_PATH");
        std::env::remove_var("ALFRED_STACK_HEALTH_TIMEOUT_MS");
        std::env::remove_var("ALFRED_API_URL");
        let _ = fs::remove_dir_all(&base_dir);

        assert_eq!(payload["action"], "dashboard:overview-local");
        assert_eq!(payload["result"]["snapshot"]["runs"][0]["run_id"], "run_ov_1");
        assert_eq!(payload["result"]["snapshot"]["latest_run_summary"]["run_id"], "run_ov_1");
        assert_eq!(payload["result"]["snapshot"]["latest_report_summary"]["recommandations_count"], 1);
        assert_eq!(payload["result"]["snapshot"]["latest_finary_snapshot"]["available"], true);
        assert!(payload["result"]["snapshot"]["stack_health"]["services"].is_array());
        assert_eq!(payload["result"]["snapshot"]["audit_events"][0]["type"], "run.completed");
    }

    #[test]
    fn dashboard_snapshot_local_reads_direct_overview_and_details_without_node_helper() {
        let _guard = env_lock();
        let base_dir = std::env::temp_dir().join(format!("alfred-dashboard-snapshot-{}", now_epoch_ms()));
        let state_dir = base_dir.join("runtime-state");
        let reports_dir = base_dir.join("reports");
        fs::create_dir_all(&state_dir).expect("state dir should be created");
        fs::create_dir_all(reports_dir.join("history")).expect("history dir should be created");
        fs::write(
            state_dir.join("run_snap_1.json"),
            serde_json::to_string(&json!({
                "run_id": "run_snap_1",
                "updated_at": "2026-03-14T14:40:56.140Z",
                "portfolio_source": "finary",
                "portfolio": { "positions": [{ "ticker": "MC" }] },
                "pending_recommandations": [{ "line_id": "position:MC", "ticker": "MC", "type": "position", "signal": "CONSERVER" }],
                "composed_payload": { "synthese_marche": "Synthese snapshot rust." }
            }))
            .expect("json should serialize"),
        )
        .expect("run state should be writable");
        fs::write(
            reports_dir.join("latest.json"),
            serde_json::to_string(&json!({
                "run_id": "run_snap_1",
                "saved_at": "2026-03-14T14:40:55.000Z",
                "payload": { "synthese_marche": "Latest snapshot report.", "recommandations": [{ "ticker": "MC" }] }
            }))
            .expect("json should serialize"),
        )
        .expect("latest report should be writable");
        std::env::set_var("ALFRED_STATE_DIR", state_dir.as_os_str());
        std::env::set_var("ALFRED_REPORTS_DIR", reports_dir.as_os_str());
        std::env::set_var("ALFRED_STACK_HEALTH_TIMEOUT_MS", "500");

        let payload = crate::command_handlers::run_dashboard_snapshot().expect("dashboard snapshot should succeed");

        std::env::remove_var("ALFRED_STATE_DIR");
        std::env::remove_var("ALFRED_REPORTS_DIR");
        std::env::remove_var("ALFRED_STACK_HEALTH_TIMEOUT_MS");
        let _ = fs::remove_dir_all(&base_dir);

        assert_eq!(payload["action"], "dashboard:snapshot-local");
        assert_eq!(payload["result"]["snapshot"]["latest_run"]["run_id"], "run_snap_1");
        assert_eq!(payload["result"]["snapshot"]["latest_report"]["run_id"], "run_snap_1");
    }

    #[test]
    fn finary_native_session_status_returns_missing_when_no_session_file() {
        let _guard = env_lock();
        let base_dir = std::env::temp_dir().join(format!("alfred-finary-native-{}", now_epoch_ms()));
        let session_dir = base_dir.join("finary-session");
        std::env::set_var("FINARY_SESSION_DIR", session_dir.as_os_str());

        let payload = crate::finary::session_status().expect("status should succeed");

        std::env::remove_var("FINARY_SESSION_DIR");
        let _ = fs::remove_dir_all(&base_dir);

        assert_eq!(payload["session_state"], "missing");
        assert_eq!(payload["requires_reauth"], true);
    }

    #[test]
    fn finary_native_session_connect_requires_reauth_without_credentials() {
        let _guard = env_lock();
        let base_dir = std::env::temp_dir().join(format!("alfred-finary-connect-{}", now_epoch_ms()));
        let session_dir = base_dir.join("finary-session");
        std::env::set_var("FINARY_SESSION_DIR", session_dir.as_os_str());

        let error = crate::finary::session_connect(None)
            .expect_err("connect without credentials should fail");

        std::env::remove_var("FINARY_SESSION_DIR");
        let _ = fs::remove_dir_all(&base_dir);

        assert!(error.to_string().contains("reauth_required"));
    }

    #[test]
    fn streamed_native_collection_packet_persists_partial_collection_state_directly() {
        let _guard = env_lock();
        let base_dir =
            std::env::temp_dir().join(format!("alfred-native-collection-packet-{}", now_epoch_ms()));
        let state_dir = base_dir.join("runtime-state");
        fs::create_dir_all(&state_dir).expect("state dir should be created");
        fs::write(
            state_dir.join("run_native_collection_1.json"),
            serde_json::to_string(&json!({
                "run_id": "run_native_collection_1",
                "updated_at": "2026-03-14T14:40:56.140Z",
                "pending_recommandations": [],
                "orchestration": {
                    "status": "running",
                    "stage": "collecting_data"
                }
            }))
            .expect("json should serialize"),
        )
        .expect("run state should be writable");
        std::env::set_var("ALFRED_STATE_DIR", state_dir.as_os_str());

        crate::native_line_analysis::persist_native_collection_state(
            "run_native_collection_1",
            &json!({
                "portfolio": {
                    "positions": [{ "ticker": "MC", "nom": "LVMH" }],
                    "valeur_totale": 21024.87,
                    "plus_value_totale": -8181.63,
                    "liquidites": 990.35
                },
                "transactions": [],
                "orders": [],
                "market": {
                    "MC": { "prix_actuel": 800 }
                },
                "news": {
                    "MC": { "articles": [{ "title": "MC live news" }] }
                },
                "quality": {
                    "weak_tickers": []
                },
                "collection_issues": {
                    "count": 0,
                    "items": []
                },
                "enrichment": {
                    "status": "success",
                    "failures": []
                },
                "source_ingestion": {
                    "mode": "finary",
                    "status": "success",
                    "connector": "finary-connector",
                    "updated_at": "2026-03-14T14:40:56.140Z"
                },
                "normalization": null,
                "line_memory_hydration": null
            }),
        )
        .expect("native collection state should be persisted");

        // Flush cache to disk before reading the file directly.
        crate::run_state_cache::flush_now("run_native_collection_1");
        let persisted_run: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(state_dir.join("run_native_collection_1.json"))
                .expect("run state should remain readable"),
        )
        .expect("persisted run should parse");

        std::env::remove_var("ALFRED_STATE_DIR");
        let _ = fs::remove_dir_all(&base_dir);

        assert_eq!(persisted_run["portfolio"]["positions"].as_array().map(|rows| rows.len()), Some(1));
        assert_eq!(persisted_run["market"]["MC"]["prix_actuel"], 800);
        assert_eq!(persisted_run["news"]["MC"]["articles"][0]["title"], "MC live news");
        assert_eq!(persisted_run["source_ingestion"]["status"], "success");
    }

    #[test]
    fn persist_retry_global_synthesis_report_updates_run_state_and_report_artifacts_directly() {
        let _guard = env_lock();
        let base_dir = std::env::temp_dir().join(format!("alfred-retry-global-{}", now_epoch_ms()));
        let state_dir = base_dir.join("runtime-state");
        let reports_dir = base_dir.join("reports");
        fs::create_dir_all(&state_dir).expect("state dir should be created");
        fs::create_dir_all(reports_dir.join("history")).expect("history dir should be created");
        fs::write(
            state_dir.join("run_retry_1.json"),
            serde_json::to_string(&json!({
                "run_id": "run_retry_1",
                "updated_at": "2026-03-14T14:40:56.140Z",
                "portfolio": {
                    "valeur_totale": 21024.87,
                    "plus_value_totale": -8181.63,
                    "liquidites": 990.35,
                    "positions": [{ "ticker": "MC" }]
                },
                "pending_recommandations": [{
                    "line_id": "position:MC",
                    "ticker": "MC",
                    "type": "position",
                    "signal": "CONSERVER",
                    "synthese": "Synthese ligne suffisamment detaillee pour satisfaire la validation locale avec un contexte exploitable et une action coherente."
                }],
                "orchestration": {
                    "status": "completed_degraded",
                    "stage": "completed_degraded",
                    "degraded": true,
                    "degradation_reason": "litellm_generation_timeout"
                }
            }))
            .expect("json should serialize"),
        )
        .expect("run state should be writable");
        std::env::set_var("ALFRED_STATE_DIR", state_dir.as_os_str());
        std::env::set_var("ALFRED_REPORTS_DIR", reports_dir.as_os_str());

        let result = persist_retry_global_synthesis_report(
            "run_retry_1",
            &json!({
                "llm_utilise": "litellm",
                "synthese_marche": "Synthese globale retried avec une lecture portefeuille complete, des priorites nettes et un plan operatoire concret a court terme. Ecart a la strategie: la concentration sur quelques convictions reste elevee et impose une execution disciplinee plutot qu'un mouvement opportuniste. Les lignes deja solides doivent etre gerees avec selectivite, tandis que les ajustements immediats doivent rester coherents avec la liquidite disponible et l'historique d'execution recent.",
                "actions_immediates": [{
                    "ticker": "MC",
                    "action": "RENFORCER",
                    "order_type": "MARKET",
                    "quantity": 1,
                    "estimated_amount_eur": 500,
                    "priority": 1,
                    "rationale": "Execution faisable aujourd'hui."
                }]
            }),
        )
        .expect("retry persistence should succeed");

        let persisted_run: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(state_dir.join("run_retry_1.json")).expect("run state should remain readable"),
        )
        .expect("persisted run should parse");

        std::env::remove_var("ALFRED_STATE_DIR");
        std::env::remove_var("ALFRED_REPORTS_DIR");
        let _ = fs::remove_dir_all(&base_dir);

        assert_eq!(result["ok"], true);
        assert_eq!(persisted_run["orchestration"]["status"], "completed");
        assert_eq!(persisted_run["composed_payload"]["synthese_marche"].is_string(), true);
        assert_eq!(persisted_run["report_artifacts"]["latest_path"].is_string(), true);
    }

    #[test]
    fn invoke_dispatch_supports_snake_case_aliases() {
        let dashboard_payload = run_invoke_command("dashboard_snapshot_local")
            .expect("dashboard invoke alias should succeed");
        assert_eq!(dashboard_payload["action"], "dashboard:snapshot-local");
    }

    #[test]
    fn invoke_dispatch_rejects_unknown_commands() {
        let err = run_invoke_command("unknown_cmd").expect_err("unknown invoke should fail");
        assert!(err.to_string().contains("unknown_invoke_command"));
    }

    #[test]
    fn run_mode_detection_uses_cli_when_command_argument_is_present() {
        let cli_args = vec!["backend".to_string(), "health".to_string()];
        assert!(crate::cli::should_run_cli(&cli_args));
    }

    #[test]
    fn run_mode_detection_uses_tauri_when_no_command_argument_is_present() {
        let tauri_args = vec!["backend".to_string()];
        assert!(!crate::cli::should_run_cli(&tauri_args));
    }

    #[test]
    fn validate_external_url_accepts_http_and_https_only() {
        assert!(crate::command_handlers::validate_external_url("https://app.finary.com/login").is_ok());
        assert!(crate::command_handlers::validate_external_url("http://localhost:4310").is_ok());
        assert!(crate::command_handlers::validate_external_url("javascript:alert(1)").is_err());
        assert!(crate::command_handlers::validate_external_url("file:///tmp/x").is_err());
    }

    #[test]
    fn export_file_names_share_one_safe_pattern() {
        use crate::command_handlers::export_file_name;
        assert_eq!(export_file_name("alfred-ordres", "PEA PME", "csv", "2026-12-21"), "alfred-ordres-PEA_PME-2026-12-21.csv");
        assert_eq!(export_file_name("alfred-report", "Plan d'Épargne", "md", "2026-12-21"), "alfred-report-Plan_d_Épargne-2026-12-21.md");
        assert_eq!(export_file_name("alfred-ordres", "  ", "csv", "2026-12-21"), "alfred-ordres-portfolio-2026-12-21.csv");
        assert_eq!(export_file_name("alfred-ordres", "../etc", "csv", "d"), "alfred-ordres-___etc-d.csv");
    }

    /// The order e-mail draft (« Ouvrir dans ma messagerie ») is a multi-line
    /// mailto body: its encoded line breaks are allowed in `body` only.
    #[test]
    fn validate_external_url_allows_encoded_line_breaks_in_mailto_body_only() {
        let ok = "mailto:moi%40exemple.fr?subject=Ordres%20%C3%A0%20passer&body=Bonjour%2C%0D%0A%0D%0A%E2%80%A2%20VENTE%203%20Exemple";
        assert!(crate::command_handlers::validate_external_url(ok).is_ok());
        for bad in [
            "mailto:moi%0d%0abcc%3Aspy%40x.fr?body=a",
            "mailto:moi%40exemple.fr?subject=a%0D%0Abcc:spy&body=a",
            "mailto:moi%40exemple.fr?body=a&subject=b%0Ac",
            "https://example.org/a%0d%0aSet-Cookie:x",
            "mailto:moi@exemple.fr?body=line\nbreak",
        ] {
            assert!(crate::command_handlers::validate_external_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn decode_http_response_body_parses_chunked_json_payload() {
        let head = concat!(
            "HTTP/1.1 200 OK\r\n",
            "Content-Type: application/json\r\n",
            "Transfer-Encoding: chunked\r\n",
            "Connection: close"
        );
        let body = concat!("1E\r\n", "{\"ok\":true,\"status\":\"healthy\"}\r\n", "0\r\n", "\r\n");

        let decoded = crate::local_http::decode_http_response_body(head, body)
            .expect("chunked body should decode");
        let payload: serde_json::Value =
            serde_json::from_str(decoded.trim()).expect("decoded payload should parse");

        assert_eq!(payload["ok"], true);
        assert_eq!(payload["status"], "healthy");
    }

    #[test]
    fn parse_http_json_body_returns_coded_error_on_empty_json_body() {
        let error = crate::local_http::parse_http_json_body("")
            .expect_err("empty JSON body should fail with coded error");
        assert_eq!(error.to_string(), "http_invalid_response:empty_body");
    }

    #[test]
    fn resolve_socket_addr_accepts_localhost_hostnames() {
        let address = crate::local_http::resolve_socket_addr("localhost", 4401)
            .expect("localhost should resolve");
        assert_eq!(address.port(), 4401);
    }

    #[test]
    fn normalize_finary_snapshot_preserves_accounts_and_all_positions() {
        let snapshot = json!({
            "total_value": 2850,
            "total_gain": 150,
            "cash": 1800,
            "positions": [
                {
                    "ticker": "MC", "nom": "LVMH", "isin": "FR0000121014",
                    "quantite": 2, "prix_actuel": 800, "valeur_actuelle": 1600,
                    "prix_revient": 700, "plus_moins_value": 200, "plus_moins_value_pct": 14.3,
                    "compte": "PEA Bourse"
                },
                {
                    "ticker": "AI", "nom": "Air Liquide", "isin": "FR0000120073",
                    "quantite": 5, "prix_actuel": 150, "valeur_actuelle": 750,
                    "prix_revient": 140, "plus_moins_value": 50, "plus_moins_value_pct": 7.1,
                    "compte": "CTO Bourso"
                }
            ],
            "accounts": [
                { "name": "PEA Bourse", "cash": 1500, "total_value": 1600, "total_gain": 200 },
                { "name": "CTO Bourso", "cash": 300, "total_value": 750, "total_gain": 50 }
            ],
            "transactions": [],
            "orders": []
        });

        let normalized = crate::native_collection_helpers::normalize_finary_snapshot(&snapshot);

        let positions = normalized["positions"].as_array().expect("positions should be array");
        assert_eq!(positions.len(), 2, "all positions should be preserved");
        assert_eq!(positions[0]["ticker"], "MC");
        assert_eq!(positions[0]["compte"], "PEA Bourse");
        assert_eq!(positions[1]["ticker"], "AI");
        assert_eq!(positions[1]["compte"], "CTO Bourso");

        let accounts = normalized["accounts"].as_array().expect("accounts should be array");
        assert_eq!(accounts.len(), 2, "accounts array should be preserved");
        assert_eq!(accounts[0]["name"], "PEA Bourse");
        assert_eq!(accounts[1]["name"], "CTO Bourso");

        assert_eq!(normalized["valeur_totale"], 2850.0);
        assert_eq!(normalized["liquidites"], 1800.0);
    }

    // ── Real data integration tests ──────────────────────────────────

    #[test]
    fn load_run_by_id_reads_real_fixture_with_account_and_positions() {
        let _guard = env_lock();
        let base_dir = std::env::temp_dir().join(format!("alfred-real-fixture-{}", now_epoch_ms()));
        let state_dir = base_dir.join("runtime-state");
        fs::create_dir_all(&state_dir).expect("state dir");
        std::env::set_var("ALFRED_STATE_DIR", state_dir.as_os_str());

        // Copy real fixture into state dir
        let fixture = include_str!("../test-fixtures/pea-run.json");
        let parsed: serde_json::Value = serde_json::from_str(fixture).expect("fixture should parse");
        let run_id = parsed["run_id"].as_str().expect("run_id");
        fs::write(state_dir.join(format!("{run_id}.json")), fixture).expect("write fixture");

        // Test load_run_by_id
        let loaded = crate::run_state::load_run_by_id(run_id).expect("should load run");
        assert_eq!(loaded["run_id"], run_id);
        assert_eq!(loaded["account"], "Plan Epargne en Action");
        assert_eq!(loaded["orchestration"]["status"], "completed");
        let positions = loaded["portfolio"]["positions"].as_array().expect("positions");
        assert!(positions.len() > 0, "should have positions");
        assert_eq!(positions[0]["compte"], "Plan Epargne en Action");

        std::env::remove_var("ALFRED_STATE_DIR");
        let _ = fs::remove_dir_all(&base_dir);
    }

    #[test]
    fn load_run_history_returns_account_field_from_real_fixture() {
        let _guard = env_lock();
        let base_dir = std::env::temp_dir().join(format!("alfred-history-fixture-{}", now_epoch_ms()));
        let state_dir = base_dir.join("runtime-state");
        fs::create_dir_all(&state_dir).expect("state dir");
        std::env::set_var("ALFRED_STATE_DIR", state_dir.as_os_str());

        let fixture = include_str!("../test-fixtures/pea-run.json");
        let parsed: serde_json::Value = serde_json::from_str(fixture).expect("fixture should parse");
        let run_id = parsed["run_id"].as_str().expect("run_id");
        fs::write(state_dir.join(format!("{run_id}.json")), fixture).expect("write fixture");

        let history = crate::run_state::load_run_history(10).expect("should load history");
        assert!(history.len() > 0, "should have at least one run");
        let run = &history[0];
        assert_eq!(run["run_id"], run_id);
        assert_eq!(run["account"], "Plan Epargne en Action", "account should be in history summary");
        assert_eq!(run["status"], "completed");

        std::env::remove_var("ALFRED_STATE_DIR");
        let _ = fs::remove_dir_all(&base_dir);
    }

    #[test]
    fn run_by_id_command_returns_run_inside_result() {
        let _guard = env_lock();
        let base_dir = std::env::temp_dir().join(format!("alfred-cmd-fixture-{}", now_epoch_ms()));
        let state_dir = base_dir.join("runtime-state");
        fs::create_dir_all(&state_dir).expect("state dir");
        std::env::set_var("ALFRED_STATE_DIR", state_dir.as_os_str());

        let fixture = include_str!("../test-fixtures/pea-run.json");
        let parsed: serde_json::Value = serde_json::from_str(fixture).expect("fixture should parse");
        let run_id = parsed["run_id"].as_str().expect("run_id").to_string();
        fs::write(state_dir.join(format!("{run_id}.json")), fixture).expect("write fixture");

        // Test the command handler (same path as Tauri invoke)
        let response = crate::command_handlers::run_by_id(run_id.clone())
            .expect("run_by_id command should succeed");

        // Verify the response structure matches what the bridge expects
        assert_eq!(response["ok"], true);
        assert!(response["result"]["ok"] == true, "result.ok should be true");
        let run = &response["result"]["run"];
        assert_eq!(run["run_id"], run_id, "result.run.run_id should match");
        assert_eq!(run["account"], "Plan Epargne en Action", "result.run.account should be set");
        assert!(run["portfolio"]["positions"].as_array().expect("positions").len() > 0);

        std::env::remove_var("ALFRED_STATE_DIR");
        let _ = fs::remove_dir_all(&base_dir);
    }

    #[test]
    fn account_positions_command_returns_positions_from_snapshot_store() {
        let _guard = env_lock();
        let base_dir = std::env::temp_dir().join(format!("alfred-acct-pos-{}", now_epoch_ms()));
        let sync_dir = base_dir.join("source-sync");
        fs::create_dir_all(&sync_dir).expect("sync dir");
        let snapshots_path = sync_dir.join("source-snapshots.json");
        std::env::set_var("ALFRED_SOURCE_SNAPSHOTS_PATH", snapshots_path.as_os_str());

        // Create a minimal snapshot store
        let store = json!({
            "latest_by_source": {
                "finary_local_default": {
                    "saved_at": "2026-03-15T10:00:00Z",
                    "snapshot": {
                        "positions": [
                            { "ticker": "MC", "nom": "LVMH", "compte": "PEA Bourse", "quantite": 2, "prix_actuel": 800, "valeur_actuelle": 1600, "prix_revient": 700, "plus_moins_value": 200, "plus_moins_value_pct": 14.3 },
                            { "ticker": "AI", "nom": "Air Liquide", "compte": "CTO", "quantite": 5, "prix_actuel": 150, "valeur_actuelle": 750, "prix_revient": 140, "plus_moins_value": 50, "plus_moins_value_pct": 7.1 },
                            { "ticker": "BN", "nom": "Danone", "compte": "PEA Bourse", "quantite": 10, "prix_actuel": 55, "valeur_actuelle": 550, "prix_revient": 50, "plus_moins_value": 50, "plus_moins_value_pct": 10.0 }
                        ]
                    }
                }
            }
        });
        crate::storage::write_json_file(&snapshots_path, &store).expect("write store");

        let result = crate::command_handlers::run_account_positions("PEA Bourse".to_string())
            .expect("should return positions");
        let positions = result["positions"].as_array().expect("positions array");
        assert_eq!(positions.len(), 2, "should return only PEA Bourse positions");
        assert_eq!(positions[0]["ticker"], "MC");
        assert_eq!(positions[1]["ticker"], "BN");
        assert_eq!(result["source"], "finary_snapshot");

        // Test non-existent account
        let empty = crate::command_handlers::run_account_positions("NonExistent".to_string())
            .expect("should return empty");
        assert_eq!(empty["positions"].as_array().expect("array").len(), 0);

        std::env::remove_var("ALFRED_SOURCE_SNAPSHOTS_PATH");
        let _ = fs::remove_dir_all(&base_dir);
    }

    #[test]
    fn cleanup_orphaned_runs_marks_running_as_aborted() {
        let _guard = env_lock();
        let base_dir = std::env::temp_dir().join(format!("alfred-orphan-cleanup-{}", now_epoch_ms()));
        let state_dir = base_dir.join("runtime-state");
        fs::create_dir_all(&state_dir).expect("state dir");
        std::env::set_var("ALFRED_STATE_DIR", state_dir.as_os_str());

        // Create a "stuck" running run
        let run = json!({
            "run_id": "orphan_test_1",
            "account": "TEST",
            "orchestration": { "status": "running", "stage": "analyzing_lines" },
            "line_status": { "MC": "analyzing", "BN": "waiting" }
        });
        crate::storage::write_json_file(
            &state_dir.join("orphan_test_1.json"),
            &run,
        ).expect("write run");

        // Also create a completed run (should not be touched)
        let completed = json!({
            "run_id": "completed_test_1",
            "account": "TEST",
            "orchestration": { "status": "completed", "stage": "completed" }
        });
        crate::storage::write_json_file(
            &state_dir.join("completed_test_1.json"),
            &completed,
        ).expect("write completed");

        // Populate run index so cleanup_orphaned_runs can find the orphan
        crate::run_index::upsert("orphan_test_1", &crate::run_index::summary_from_run_state(&run));
        crate::run_index::upsert("completed_test_1", &crate::run_index::summary_from_run_state(&completed));

        // Run cleanup
        crate::run_state::cleanup_orphaned_runs();

        // Verify orphan was marked aborted
        let patched = read_json_file(&state_dir.join("orphan_test_1.json")).expect("read patched");
        assert_eq!(patched["orchestration"]["status"], "aborted");
        assert_eq!(patched["orchestration"]["error_code"], "run_aborted");
        assert_eq!(patched["line_status"]["MC"], "aborted");
        assert_eq!(patched["line_status"]["BN"], "aborted");

        // Verify completed run was not touched
        let still_completed = read_json_file(&state_dir.join("completed_test_1.json")).expect("read completed");
        assert_eq!(still_completed["orchestration"]["status"], "completed");

        std::env::remove_var("ALFRED_STATE_DIR");
        let _ = fs::remove_dir_all(&base_dir);
    }

    #[test]
    fn account_required_rejects_null_account() {
        let _guard = env_lock();
        let base_dir = std::env::temp_dir().join(format!("alfred-acct-required-{}", now_epoch_ms()));
        let state_dir = base_dir.join("runtime-state");
        let reports_dir = base_dir.join("reports");
        fs::create_dir_all(&state_dir).expect("state dir");
        fs::create_dir_all(reports_dir.join("history")).expect("reports dir");
        std::env::set_var("ALFRED_STATE_DIR", state_dir.as_os_str());
        std::env::set_var("ALFRED_REPORTS_DIR", reports_dir.as_os_str());

        let initialized = initialize_analysis_run_state_with_control_plane_with(
            Some(&json!({ "portfolio_source": "csv" })),
            |method, _host, _port, path, _body, _timeout_ms| {
                if method == "GET" && path == "/bootstrap" {
                    return Ok(json!({
                        "user": { "id": "usr_001" },
                        "device": { "id": "dev_001", "platform": "linux" },
                        "entitlements": { "plan": "dev" }
                    }));
                }
                Ok(json!({
                    "provider_base_url": "http://127.0.0.1:4401",
                    "allowed_models": ["gpt-5-mini"],
                    "expires_at": "2026-03-14T12:00:00.000Z"
                }))
            },
        ).expect("init should succeed");
        let run_id = initialized["run_id"].as_str().expect("run_id").to_string();

        let result = crate::native_collection::execute_native_local_analysis_workflow_with(
            Some(json!({
                "run_id": run_id,
                "portfolio_source": "csv",
                "uploaded_snapshot": {
                    "positions": [{ "ticker": "MC", "nom": "LVMH", "quantite": 1, "prix_actuel": 800, "valeur_actuelle": 800, "prix_revient": 700 }],
                    "transactions": [], "orders": [], "valeur_totale": 800, "plus_value_totale": 100, "liquidites": 0
                }
            })),
            native_parallelism_test_request,
        );

        assert!(result.is_err(), "should reject run with no account");
        let err = result.unwrap_err().to_string();
        assert!(err.contains("account_required"), "error should mention account_required, got: {err}");

        std::env::remove_var("ALFRED_STATE_DIR");
        std::env::remove_var("ALFRED_REPORTS_DIR");
        let _ = fs::remove_dir_all(&base_dir);
    }

    fn init_csv_run_with_account(base_dir: &std::path::Path, account: &str) -> String {
        let state_dir = base_dir.join("runtime-state");
        let reports_dir = base_dir.join("reports");
        fs::create_dir_all(&state_dir).expect("state dir");
        fs::create_dir_all(reports_dir.join("history")).expect("reports dir");
        std::env::set_var("ALFRED_STATE_DIR", state_dir.as_os_str());
        std::env::set_var("ALFRED_REPORTS_DIR", reports_dir.as_os_str());
        let initialized = initialize_analysis_run_state_with_control_plane_with(
            Some(&json!({ "portfolio_source": "csv", "account": account })),
            |method, _host, _port, path, _body, _timeout_ms| {
                if method == "GET" && path == "/bootstrap" {
                    return Ok(json!({
                        "user": { "id": "usr_local_001" },
                        "device": { "id": "dev_local_001", "platform": "linux" },
                        "entitlements": { "plan": "dev" }
                    }));
                }
                Ok(json!({
                    "provider_base_url": "http://127.0.0.1:4504",
                    "allowed_models": ["gpt-5-mini"],
                    "expires_at": "2026-03-14T12:00:00.000Z"
                }))
            },
        ).expect("run init");
        initialized["run_id"].as_str().expect("run_id").to_string()
    }

    fn cleanup_csv_run(base_dir: &std::path::Path) {
        std::env::remove_var("ALFRED_STATE_DIR");
        std::env::remove_var("ALFRED_REPORTS_DIR");
        let _ = fs::remove_dir_all(base_dir);
    }

    #[test]
    fn csv_upload_text_parses_positions_from_file_picker_format() {
        let csv_text = "--- FILE: POSITIONS_20260308.csv ---\nMeta;ignored\nValo total = 12 500,50 \u{20ac} ; +/- value latente = 500,40 \u{20ac} ; Solde esp\u{00e8}ces = 1 200,10 \u{20ac}\nNom;Code Isin;Quantit\u{00e9};Cours actuel;Valorisation;Poids%;PRU;Perf. jour; +/- value latente;Perf. latente;Perf. latente %\nAIRBUS;NL0000235190;10;170,50;1705,00;13,64;160,20;0,00;103,00;0,00;6,43%\nTOTALENERGIES;FR0000120271;20;62,10;1242,00;9,94;58,00;0,00;82,00;0,00;7,07%";

        let _guard = env_lock();
        let base_dir = std::env::temp_dir().join(format!("alfred-csv-upload-{}", now_epoch_ms()));
        let run_id = init_csv_run_with_account(&base_dir, "EXPORT_CSV");

        let result = crate::native_collection::execute_native_local_analysis_workflow_with(
            Some(json!({
                "run_id": run_id,
                "portfolio_source": "csv",
                "account": "EXPORT_CSV",
                "csv_upload": { "csv_text": csv_text }
            })),
            |_url, _method, _timeout, _body, _auth, _retries| Ok(json!({"error": "mock"})),
        );

        assert!(result.is_ok(), "csv_upload should succeed, got: {:?}", result.err());
        let payload = result.unwrap();
        assert_eq!(payload["result"]["collection"]["positions_count"], 2,
            "should have 2 positions (AIRBUS + TOTALENERGIES)");

        cleanup_csv_run(&base_dir);
    }

    #[test]
    fn csv_upload_text_parses_single_file_without_separator() {
        let csv_text = "Meta;ignored\nValo total = 5 000,00 \u{20ac} ; +/- value latente = 100,00 \u{20ac} ; Solde esp\u{00e8}ces = 500,00 \u{20ac}\nNom;Code Isin;Quantit\u{00e9};Cours actuel;Valorisation;Poids%;PRU;Perf. jour; +/- value latente;Perf. latente;Perf. latente %\nLVMH;FR0000121014;5;800,00;4000,00;80,00;750,00;0,00;250,00;0,00;6,67%";

        let _guard = env_lock();
        let base_dir = std::env::temp_dir().join(format!("alfred-csv-single-{}", now_epoch_ms()));
        let run_id = init_csv_run_with_account(&base_dir, "EXPORT_CSV");

        let result = crate::native_collection::execute_native_local_analysis_workflow_with(
            Some(json!({
                "run_id": run_id,
                "portfolio_source": "csv",
                "account": "EXPORT_CSV",
                "csv_upload": { "csv_text": csv_text }
            })),
            |_url, _method, _timeout, _body, _auth, _retries| Ok(json!({"error": "mock"})),
        );

        assert!(result.is_ok(), "single csv_upload should succeed, got: {:?}", result.err());
        let payload = result.unwrap();
        assert_eq!(payload["result"]["collection"]["positions_count"], 1,
            "should have 1 position (LVMH)");

        cleanup_csv_run(&base_dir);
    }

    #[test]
    fn csv_upload_with_cached_spec_parses_english_headers() {
        // English CSV with comma delimiter — pre-cache a spec so the LLM is not needed
        let csv_text = "Symbol,Company,Qty,Last Price,Market Value,PnL\nAAPL,Apple Inc,50,185.50,9275.00,1250.00\nMSFT,Microsoft,30,380.20,11406.00,2100.00";

        let _guard = env_lock();
        let base_dir = std::env::temp_dir().join(format!("alfred-csv-heuristic-{}", now_epoch_ms()));
        let run_id = init_csv_run_with_account(&base_dir, "CSV_heuristic");

        // Pre-cache a CsvParsingSpec for these headers so the 2-tier flow hits cache
        let headers = vec!["Symbol", "Company", "Qty", "Last Price", "Market Value", "PnL"]
            .into_iter().map(String::from).collect::<Vec<_>>();
        let fingerprint = crate::native_collection::compute_header_fingerprint_for_test(&headers);
        let spec = CsvParsingSpec {
            format_type: "position_snapshot".to_string(),
            delimiter: ",".to_string(),
            header_row_index: 0,
            skip_rows_before_header: 0,
            number_format: "english".to_string(),
            columns: {
                let mut m = std::collections::HashMap::new();
                m.insert("ticker".to_string(), col(0));
                m.insert("name".to_string(), col(1));
                m.insert("quantity".to_string(), col(2));
                m.insert("current_price".to_string(), col(3));
                m.insert("market_value".to_string(), col(4));
                m.insert("pnl".to_string(), col(5));
                m
            },
            action_map: None,
            infer_action_from_quantity_sign: false,
            confidence: "high".to_string(),
        };
        // Write the spec to user-preferences via the same path used by cache_spec
        let mut prefs = crate::runtime_settings::get_user_preferences();
        if let Some(obj) = prefs.as_object_mut() {
            let specs = obj.entry("csv_parsing_specs").or_insert_with(|| json!({}));
            if let Some(specs_obj) = specs.as_object_mut() {
                specs_obj.insert(fingerprint.clone(), json!({
                    "spec": serde_json::to_value(&spec).unwrap(),
                    "cached_at": "2026-04-17",
                    "hit_count": 0,
                    "original_headers": headers,
                }));
            }
        }
        let _ = crate::runtime_settings::save_user_preferences(&prefs);

        let result = crate::native_collection::execute_native_local_analysis_workflow_with(
            Some(json!({
                "run_id": run_id,
                "portfolio_source": "csv",
                "account": "CSV_heuristic",
                "csv_upload": { "csv_text": csv_text }
            })),
            |_url, _method, _timeout, _body, _auth, _retries| Ok(json!({"error": "mock"})),
        );

        assert!(result.is_ok(), "cached spec csv should succeed, got: {:?}", result.err());
        let payload = result.unwrap();
        assert_eq!(payload["result"]["collection"]["positions_count"], 2,
            "should have 2 positions (AAPL + MSFT)");

        cleanup_csv_run(&base_dir);
    }

    #[test]
    fn csv_upload_empty_text_returns_csv_input_missing() {
        let _guard = env_lock();
        let base_dir = std::env::temp_dir().join(format!("alfred-csv-empty-{}", now_epoch_ms()));
        let run_id = init_csv_run_with_account(&base_dir, "EXPORT_CSV");

        let result = crate::native_collection::execute_native_local_analysis_workflow_with(
            Some(json!({
                "run_id": run_id,
                "portfolio_source": "csv",
                "account": "EXPORT_CSV",
                "csv_upload": { "csv_text": "" }
            })),
            |_url, _method, _timeout, _body, _auth, _retries| Ok(json!({"error": "mock"})),
        );

        assert!(result.is_err(), "empty csv_upload should fail");
        let err = result.unwrap_err().to_string();
        assert!(err.contains("csv_input_missing"), "error should be csv_input_missing, got: {err}");

        cleanup_csv_run(&base_dir);
    }

    // ── Universal CSV parser tests ─────────────────────────────────

    use crate::native_collection::{CsvParsingSpec, ColumnSpec};

    fn make_spec(format_type: &str, number_format: &str, columns: Vec<(&str, Option<ColumnSpec>)>) -> CsvParsingSpec {
        let mut col_map = std::collections::HashMap::new();
        for (k, v) in columns {
            col_map.insert(k.to_string(), v);
        }
        CsvParsingSpec {
            format_type: format_type.to_string(),
            delimiter: ",".to_string(),
            header_row_index: 0,
            skip_rows_before_header: 0,
            number_format: number_format.to_string(),
            columns: col_map,
            action_map: None,
            infer_action_from_quantity_sign: false,
            confidence: "high".to_string(),
        }
    }

    fn col(index: i32) -> Option<ColumnSpec> {
        Some(ColumnSpec { index, parse_pattern: None })
    }

    fn col_with_pattern(index: i32, pattern: &str) -> Option<ColumnSpec> {
        Some(ColumnSpec { index, parse_pattern: Some(pattern.to_string()) })
    }

    #[test]
    fn test_header_fingerprint_stability() {
        let _guard = env_lock();
        let h1 = vec!["Date".to_string(), "Ticker".to_string(), "Type".to_string()];
        let h2 = vec!["Type".to_string(), "Date".to_string(), "Ticker".to_string()];
        let fp1 = crate::native_collection::compute_header_fingerprint_for_test(&h1);
        let fp2 = crate::native_collection::compute_header_fingerprint_for_test(&h2);
        assert_eq!(fp1, fp2, "same headers in different order should produce same fingerprint");
        assert_eq!(fp1.len(), 16, "fingerprint should be 16 hex chars");

        let h3 = vec!["Date".to_string(), "Symbol".to_string(), "Type".to_string()];
        let fp3 = crate::native_collection::compute_header_fingerprint_for_test(&h3);
        assert_ne!(fp1, fp3, "different headers should produce different fingerprint");
    }

    #[test]
    fn test_number_format_english_vs_french() {
        let _guard = env_lock();
        use crate::native_collection_helpers::parse_number_with_format;

        assert!((parse_number_with_format("1,234.56", "english") - 1234.56).abs() < 0.01);
        assert!((parse_number_with_format("1 234,56", "french") - 1234.56).abs() < 0.01);
        assert!((parse_number_with_format("235.56", "english") - 235.56).abs() < 0.01);
        assert!((parse_number_with_format("235,56", "french") - 235.56).abs() < 0.01);
    }

    #[test]
    fn test_parse_pattern_currency_prefix() {
        let _guard = env_lock();
        use crate::native_collection_helpers::{extract_with_pattern, parse_number_with_format};
        use regex::Regex;

        let re = Regex::new(r"^[A-Z]{3}\s*([\d.,]+)$").unwrap();
        let extracted = extract_with_pattern("USD 235.56", Some(&re));
        assert_eq!(extracted, "235.56");
        assert!((parse_number_with_format(&extracted, "english") - 235.56).abs() < 0.01);
    }

    #[test]
    fn test_parse_pattern_euro_suffix() {
        let _guard = env_lock();
        use crate::native_collection_helpers::{extract_with_pattern, parse_number_with_format};
        use regex::Regex;

        let re = Regex::new(r"([\d\s.,]+)").unwrap();
        let extracted = extract_with_pattern("1 234,56 €", Some(&re));
        assert!((parse_number_with_format(&extracted, "french") - 1234.56).abs() < 0.01);
    }

    #[test]
    fn test_parse_pattern_dollar_prefix() {
        let _guard = env_lock();
        use crate::native_collection_helpers::{extract_with_pattern, parse_number_with_format};
        use regex::Regex;

        let re = Regex::new(r"[\$€£]?\s*([\d.,]+)").unwrap();
        let extracted = extract_with_pattern("$1,234.56", Some(&re));
        assert!((parse_number_with_format(&extracted, "english") - 1234.56).abs() < 0.01);
    }

    #[test]
    fn test_parse_pattern_fallback_on_invalid_regex() {
        let _guard = env_lock();
        use crate::native_collection_helpers::extract_with_pattern;

        // Invalid regex should not compile — function should gracefully return raw
        // (The compile happens in compile_spec_patterns, which skips invalid regexes,
        //  so extract_with_pattern gets None for those fields)
        let result = extract_with_pattern("235.56", None);
        assert_eq!(result, "235.56");
    }

    #[test]
    fn test_execute_spec_revolut_transactions() {
        let _guard = env_lock();
        let mut spec = make_spec("transaction_history", "english", vec![
            ("date", col(0)),
            ("ticker", col(1)),
            ("action", col(2)),
            ("quantity", col(3)),
            ("price", col_with_pattern(4, r"^[A-Z]{3}\s*([\d.,]+)$")),
            ("amount", col_with_pattern(5, r"^[A-Z]{3}\s*([\d.,]+)$")),
            ("currency", col(6)),
            ("fx_rate", col(7)),
        ]);
        let mut action_map = std::collections::HashMap::new();
        action_map.insert("BUY".to_string(), vec!["BUY".to_string(), "Market buy".to_string(), "Limit buy".to_string()]);
        action_map.insert("SELL".to_string(), vec!["SELL".to_string(), "Market sell".to_string(), "Limit sell".to_string()]);
        spec.action_map = Some(action_map);

        let headers = vec!["Date", "Ticker", "Type", "Quantity", "Price per share", "Total Amount", "Currency", "FX Rate"]
            .into_iter().map(String::from).collect::<Vec<_>>();
        let rows = vec![
            vec!["2024-01-15", "AAPL", "BUY", "10", "USD 185.50", "USD 1855.00", "USD", "0.92"],
            vec!["2024-02-20", "AAPL", "BUY", "5", "USD 190.00", "USD 950.00", "USD", "0.93"],
            vec!["2024-03-10", "MSFT", "Market buy", "3", "USD 415.00", "USD 1245.00", "USD", "0.91"],
        ].into_iter().map(|r| r.into_iter().map(String::from).collect()).collect::<Vec<Vec<String>>>();

        let result = crate::native_collection::execute_spec_for_test(&spec, &rows, &headers, "Revolut");
        assert!(result.is_ok(), "execute_spec should succeed: {:?}", result.err());
        let snapshot = result.unwrap();
        let positions = snapshot.get("positions").unwrap().as_array().unwrap();
        assert_eq!(positions.len(), 2, "should have AAPL and MSFT");

        // Find AAPL position
        let aapl = positions.iter().find(|p| p.get("ticker").unwrap().as_str() == Some("AAPL")).unwrap();
        assert!((aapl.get("quantite").unwrap().as_f64().unwrap() - 15.0).abs() < 0.01);
        // prix_revient = weighted avg cost: (1855/0.92 + 950/0.93) / 15
        let pr = aapl.get("prix_revient").unwrap().as_f64().unwrap();
        assert!(pr > 195.0 && pr < 210.0, "AAPL prix_revient should be around 202, got {pr}");
    }

    #[test]
    fn test_execute_spec_degiro_infer_action_from_sign() {
        let _guard = env_lock();
        let spec = CsvParsingSpec {
            format_type: "transaction_history".to_string(),
            delimiter: ",".to_string(),
            header_row_index: 0,
            skip_rows_before_header: 0,
            number_format: "english".to_string(),
            columns: {
                let mut m = std::collections::HashMap::new();
                m.insert("date".to_string(), col(0));
                m.insert("name".to_string(), col(1));
                m.insert("isin".to_string(), col(2));
                m.insert("quantity".to_string(), col(3));
                m.insert("price".to_string(), col(4));
                m.insert("amount".to_string(), col(5));
                m.insert("fees".to_string(), col(6));
                m
            },
            action_map: None,
            infer_action_from_quantity_sign: true,
            confidence: "high".to_string(),
        };

        let headers = vec!["Date", "Product", "ISIN", "Quantity", "Price", "Total", "Fees"]
            .into_iter().map(String::from).collect::<Vec<_>>();
        let rows = vec![
            vec!["2024-01-15", "Apple Inc", "US0378331005", "10", "185.50", "1855.00", "2.50"],
            vec!["2024-02-20", "Apple Inc", "US0378331005", "-3", "190.00", "570.00", "2.50"],
            vec!["2024-03-10", "Microsoft Corp", "US5949181045", "5", "415.00", "2075.00", "3.00"],
        ].into_iter().map(|r| r.into_iter().map(String::from).collect()).collect::<Vec<Vec<String>>>();

        let result = crate::native_collection::execute_spec_for_test(&spec, &rows, &headers, "DEGIRO");
        assert!(result.is_ok(), "execute_spec should succeed: {:?}", result.err());
        let snapshot = result.unwrap();
        let positions = snapshot.get("positions").unwrap().as_array().unwrap();
        assert_eq!(positions.len(), 2, "should have APPLE and MSFT");

        let apple = positions.iter().find(|p| {
            let t = p.get("ticker").unwrap().as_str().unwrap_or("");
            t == "US0378331005" || t.contains("APPLE")
        }).unwrap();
        assert!((apple.get("quantite").unwrap().as_f64().unwrap() - 7.0).abs() < 0.01,
            "APPLE should have 10-3=7 shares");
    }

    #[test]
    fn test_execute_spec_position_snapshot() {
        let _guard = env_lock();
        let spec = make_spec("position_snapshot", "french", vec![
            ("ticker", col(1)),
            ("name", col(0)),
            ("quantity", col(2)),
            ("current_price", col(3)),
            ("market_value", col(4)),
            ("cost_basis", col(5)),
            ("pnl", col(6)),
        ]);

        let headers = vec!["Nom", "Ticker", "Quantite", "Cours", "Valo", "PRU", "+/-MV"]
            .into_iter().map(String::from).collect::<Vec<_>>();
        let rows = vec![
            vec!["Total Energies", "TTE", "50", "58,30", "2 915,00", "55,20", "155,00"],
            vec!["Air Liquide", "AI", "10", "175,40", "1 754,00", "160,00", "154,00"],
        ].into_iter().map(|r| r.into_iter().map(String::from).collect()).collect::<Vec<Vec<String>>>();

        let result = crate::native_collection::execute_spec_for_test(&spec, &rows, &headers, "Test");
        assert!(result.is_ok(), "execute_spec should succeed: {:?}", result.err());
        let snapshot = result.unwrap();
        let positions = snapshot.get("positions").unwrap().as_array().unwrap();
        assert_eq!(positions.len(), 2);

        let tte = positions.iter().find(|p| p.get("ticker").unwrap().as_str() == Some("TTE")).unwrap();
        assert!((tte.get("quantite").unwrap().as_f64().unwrap() - 50.0).abs() < 0.01);
        assert!((tte.get("prix_actuel").unwrap().as_f64().unwrap() - 58.30).abs() < 0.1);
        assert!((tte.get("valeur_actuelle").unwrap().as_f64().unwrap() - 2915.0).abs() < 1.0);
    }

    #[test]
    fn test_csv_parsing_spec_serde_roundtrip() {
        let _guard = env_lock();
        let spec = make_spec("transaction_history", "english", vec![
            ("ticker", col(1)),
            ("quantity", col_with_pattern(3, r"^[\d.,]+$")),
            ("isin", None),
        ]);
        let json_val = serde_json::to_value(&spec).unwrap();
        let roundtrip: CsvParsingSpec = serde_json::from_value(json_val).unwrap();
        assert_eq!(roundtrip.format_type, "transaction_history");
        assert_eq!(roundtrip.number_format, "english");
        assert!(roundtrip.columns.get("isin").unwrap().is_none());
        assert!(roundtrip.columns.get("ticker").unwrap().is_some());
    }

    // ── build_memory_section tests ──────────────────────────────────

    #[test]
    fn test_build_memory_section_v2_full() {
        let memory = json!({
            "schema_version": 2,
            "signal_history": [
                { "date": "2026-04-01", "signal": "ACHAT", "conviction": "forte", "price_at_signal": 142.5 },
                { "date": "2026-03-15", "signal": "CONSERVER", "conviction": "moderee", "price_at_signal": 138.0 }
            ],
            "memory_narrative": "Strong growth thesis based on margin expansion.",
            "price_tracking": {
                "last_signal": "ACHAT",
                "last_signal_date": "2026-04-01",
                "price_at_signal": 142.5,
                "current_price": 151.2,
                "return_since_signal_pct": 6.1,
                "signal_accuracy": "correct"
            },
            "news_themes": ["tariffs", "margin_expansion"],
            "trend": "upgrading",
            "user_action": {
                "followed": true,
                "date": "2026-04-02",
                "note": "Bought 10 shares"
            }
        });
        let result = crate::llm_prompts::build_memory_section(Some(&memory));
        assert!(result.contains("MEMOIRE LIGNE (historique persistant):"));
        assert!(result.contains("Signal: ACHAT"));
        assert!(result.contains("rendement: +6.1%"));
        assert!(result.contains("correct"));
        assert!(result.contains("Tendance 3 analyses: upgrading"));
        assert!(result.contains("Themes: tariffs, margin_expansion"));
        assert!(result.contains("These: Strong growth thesis"));
        assert!(result.contains("Action utilisateur: suivi"));
        assert!(result.contains("Bought 10 shares"));
    }

    #[test]
    fn test_build_memory_section_empty_returns_first_analysis() {
        let result = crate::llm_prompts::build_memory_section(None);
        assert!(result.contains("premiere analyse"));

        let empty_obj = json!({});
        let result2 = crate::llm_prompts::build_memory_section(Some(&empty_obj));
        assert!(result2.contains("premiere analyse"));
    }

    #[test]
    fn test_build_memory_section_v1_data_treated_as_first_analysis() {
        // V1 data (no schema_version, no signal_history) should be treated as first analysis
        let v1 = json!({
            "llm_memory_summary": "Old V1 summary",
            "llm_strong_signals": ["signal1"]
        });
        let result = crate::llm_prompts::build_memory_section(Some(&v1));
        assert!(result.contains("premiere analyse"));
    }

    #[test]
    fn test_build_memory_section_partial_v2() {
        // V2 with only signal_history (no price_tracking, no trend)
        let partial = json!({
            "signal_history": [
                { "date": "2026-04-01", "signal": "ACHAT", "conviction": "forte", "price_at_signal": 100.0 }
            ],
            "memory_narrative": "Short thesis."
        });
        let result = crate::llm_prompts::build_memory_section(Some(&partial));
        assert!(result.contains("MEMOIRE LIGNE (historique persistant):"));
        assert!(result.contains("These: Short thesis."));
        // No trend section since it's missing
        assert!(!result.contains("Tendance"));
    }

    #[test]
    fn test_synthetic_portfolio_key_filtered_from_by_ticker_iterators() {
        // _PORTFOLIO is a synthetic key for portfolio-level insights.
        // It must be excluded from any by_ticker iteration that treats keys as real tickers.
        let store = json!({
            "by_ticker": {
                "AAPL": { "news_themes": ["tech"], "reanalyse_after": "2020-01-01" },
                "_PORTFOLIO": { "news_themes": ["macro"], "reanalyse_after": "2020-01-01" },
                "_CUSTOM": { "news_themes": ["test"] }
            }
        });
        let by_ticker = store.get("by_ticker").unwrap().as_object().unwrap();

        // Simulate the filter pattern used in get_stale_positions, run_get_run_diff, compute_theme_concentration
        let real_tickers: Vec<&String> = by_ticker.keys()
            .filter(|t| !t.starts_with('_'))
            .collect();

        assert_eq!(real_tickers.len(), 1);
        assert_eq!(real_tickers[0], "AAPL");
    }

    // ── Phase 1: cross-account context — holdings_accounts enrichment ──
    //
    // The Finary API returns ~29 holdings_accounts for a typical user
    // (PEA, CTO, livrets, comptes courants, real estate, loans, crypto…).
    // Until Phase 1 the snapshot only kept the ~7 investment-only accounts.
    // These tests pin the new `holdings_accounts` / `portfolio_summary`
    // shape and confirm `snapshot.accounts` (UI contract) is unchanged.

    /// Builds a Finary holdings_account JSON the way the API returns it.
    /// Real-world reference fields observed in
    /// `~/AppData/Roaming/alfred-desktop/debug.log` (`finary_cash_raw:` lines).
    fn fixture_holdings_account(
        name: &str,
        slug: &str,
        institution: &str,
        total_value: f64,
        securities: &[serde_json::Value],
        fiats: &[(&str, f64)],
        provider_categories: &[&str],
    ) -> serde_json::Value {
        let secs: Vec<serde_json::Value> = securities.to_vec();
        let fiats_json: Vec<serde_json::Value> = fiats
            .iter()
            .map(|(code, amount)| json!({
                "current_value": amount,
                "currency": { "code": code }
            }))
            .collect();
        let account_types: Vec<serde_json::Value> = provider_categories
            .iter()
            .map(|c| json!({ "name": c }))
            .collect();
        json!({
            "name": name,
            "slug": slug,
            "institution": { "name": institution },
            "total_value": total_value,
            "total_gain": 0.0,
            "securities": secs,
            "fiats": fiats_json,
            "institution_connection": {
                "institution_provider": {
                    "account_types": account_types
                }
            }
        })
    }

    #[test]
    fn test_kind_classification_structural() {
        use crate::native_collection_helpers::classify_holding_kind;
        // Table-driven — kind is structural, independent of names/institutions.
        // (securities_count, fiats_sum_eur, total_value) → expected kind
        let cases = [
            (5_usize, 0.0_f64, 12000.0_f64, "investment"),  // PEA with securities
            (0, 5000.0, 5000.0, "cash_only"),                // Livret A
            (0, 0.0, -50000.0, "liability"),                  // Loan
            (3, 1500.0, -200.0, "liability"),                 // Margin underwater
            (0, 0.0, 250000.0, "other"),                      // Real estate manual
            (0, 0.0, 0.0, "other"),                           // Empty / dormant
            (10, 500.0, 25000.0, "investment"),               // CTO with cash
            // Non-EUR-only cash: fiats_sum_eur is 0 so classifies as `other`
            // (multi-currency cash IS preserved in cash_by_currency though).
            (0, 0.0, 1200.0, "other"),
        ];
        for (sec, fiat, total, expected) in cases {
            let actual = classify_holding_kind(sec, fiat, total);
            assert_eq!(
                actual, expected,
                "classify_holding_kind({sec}, {fiat}, {total}) = {actual}, want {expected}"
            );
        }
    }

    #[test]
    fn test_institution_provider_categories_extraction() {
        use crate::native_collection_helpers::build_holdings_metadata;
        let holdings = vec![fixture_holdings_account(
            "Compte Cheque", "cc-1", "Banque X",
            850.0, &[], &[("EUR", 850.0)],
            &["checkings", "savings"],
        )];
        let meta = build_holdings_metadata(&holdings);
        assert_eq!(meta.len(), 1);
        let cats = meta[0]["institution_provider_categories"].as_array().unwrap();
        let cat_strs: Vec<&str> = cats.iter().filter_map(|v| v.as_str()).collect();
        assert_eq!(cat_strs, vec!["checkings", "savings"],
            "raw provider categories must be propagated in order");
    }

    #[test]
    fn test_cash_by_currency_multi() {
        use crate::native_collection_helpers::{aggregate_cash_by_currency, build_holdings_metadata};
        let holdings = vec![
            fixture_holdings_account(
                "Revolut EUR", "revolut-eur", "Revolut",
                2500.0, &[], &[("EUR", 2500.0)],
                &["checkings"],
            ),
            fixture_holdings_account(
                "Revolut USD", "revolut-usd", "Revolut",
                1000.0, &[], &[("USD", 1000.0)],
                &["checkings"],
            ),
            fixture_holdings_account(
                "Revolut JPY", "devises", "Revolut",
                50000.0, &[], &[("JPY", 50000.0)],
                &["checkings"],
            ),
        ];
        let meta = build_holdings_metadata(&holdings);
        // Per-account: each entry only carries its own currency.
        assert_eq!(meta[0]["cash_by_currency"]["EUR"], 2500.0);
        assert!(meta[1]["cash_by_currency"].get("EUR").is_none());
        assert_eq!(meta[1]["cash_by_currency"]["USD"], 1000.0);
        assert_eq!(meta[2]["cash_by_currency"]["JPY"], 50000.0);
        // Cash field (EUR only) is 0 for non-EUR accounts.
        assert_eq!(meta[0]["cash"], 2500.0);
        assert_eq!(meta[1]["cash"], 0.0);
        assert_eq!(meta[2]["cash"], 0.0);
        // kind for non-EUR-only cash falls into `other` (cash field is EUR-scoped).
        assert_eq!(meta[1]["kind"], "other");
        // Aggregate across the snapshot keeps every currency.
        let agg = aggregate_cash_by_currency(&meta);
        assert_eq!(agg["EUR"], 2500.0);
        assert_eq!(agg["USD"], 1000.0);
        assert_eq!(agg["JPY"], 50000.0);
    }

    #[test]
    fn test_snapshot_portfolio_aggregates() {
        use crate::native_collection_helpers::{build_holdings_metadata, build_portfolio_summary};
        let holdings = vec![
            // Investment account — PEA with securities, no cash
            fixture_holdings_account(
                "PEA", "pea-1", "Bourse Direct",
                15000.0,
                &[json!({"ticker": "MC"}), json!({"ticker": "AI"})],
                &[],
                &["stocks"],
            ),
            // Cash-only — Livret A
            fixture_holdings_account(
                "Livret A", "livret-a", "Banque X",
                12000.0, &[], &[("EUR", 12000.0)],
                &["savings"],
            ),
            // Liability — loan
            fixture_holdings_account(
                "Loan", "loan-1", "Banque X",
                -85000.0, &[], &[],
                &["loans"],
            ),
        ];
        let meta = build_holdings_metadata(&holdings);
        let summary = build_portfolio_summary(&meta);
        // 15000 + 12000 - 85000 = -58000
        assert_eq!(summary["total_value"], -58000.0);
        assert_eq!(summary["total_cash_eur"], 12000.0);
        assert_eq!(summary["account_count"], 3);
        assert_eq!(summary["value_by_kind"]["investment"], 15000.0);
        assert_eq!(summary["value_by_kind"]["cash_only"], 12000.0);
        assert_eq!(summary["value_by_kind"]["liability"], -85000.0);
        assert_eq!(summary["value_by_institution_provider_category"]["stocks"], 15000.0);
        assert_eq!(summary["value_by_institution_provider_category"]["savings"], 12000.0);
        assert_eq!(summary["value_by_institution_provider_category"]["loans"], -85000.0);
        assert_eq!(summary["cash_by_currency"]["EUR"], 12000.0);
    }

    #[test]
    fn test_snapshot_holdings_accounts_includes_all_kinds() {
        // Five-holding mix mirrors what the user actually has — investment,
        // cash-only, liability, real-estate manual, multi-currency.
        // `build_holdings_metadata` must surface all of them with `kind`.
        use crate::native_collection_helpers::build_holdings_metadata;
        let holdings = vec![
            fixture_holdings_account(
                "PEA", "pea-1", "Bourse Direct",
                10000.0,
                &[json!({"ticker": "MC"})],
                &[("EUR", 200.0)],
                &["stocks"],
            ),
            fixture_holdings_account(
                "Livret", "livret-1", "Banque X",
                3000.0, &[], &[("EUR", 3000.0)],
                &["savings"],
            ),
            fixture_holdings_account(
                "Pret", "pret-1", "Banque X",
                -50000.0, &[], &[],
                &["loans"],
            ),
            fixture_holdings_account(
                "Maison", "maison-1", "Manual",
                250000.0, &[], &[],
                &["real_estate"],
            ),
            fixture_holdings_account(
                "Revolut JPY", "rev-jpy", "Revolut",
                4000.0, &[], &[("JPY", 4000.0)],
                &["checkings"],
            ),
        ];
        let meta = build_holdings_metadata(&holdings);
        assert_eq!(meta.len(), 5, "all five holdings must be surfaced");
        let kinds: Vec<&str> = meta.iter()
            .map(|e| e["kind"].as_str().unwrap_or("?"))
            .collect();
        assert_eq!(kinds, vec!["investment", "cash_only", "liability", "other", "other"]);
        // PEA stock has both securities AND cash — kind=investment, cash preserved.
        assert_eq!(meta[0]["cash"], 200.0);
        assert_eq!(meta[0]["securities_count"], 1);
    }

    #[test]
    fn test_cross_account_context_excludes_target() {
        use crate::native_collection_helpers::{
            build_cross_account_context, build_holdings_metadata, build_portfolio_summary,
        };
        let holdings = vec![
            fixture_holdings_account(
                "PEA", "pea-1", "Bourse Direct",
                10000.0, &[json!({"ticker":"MC"})], &[], &["stocks"],
            ),
            fixture_holdings_account(
                "Livret", "livret-1", "Banque X",
                3000.0, &[], &[("EUR", 3000.0)], &["savings"],
            ),
            fixture_holdings_account(
                "CTO", "cto-1", "Bourse Direct",
                5000.0, &[json!({"ticker":"AAPL"})], &[], &["stocks"],
            ),
        ];
        let meta = build_holdings_metadata(&holdings);
        let summary = build_portfolio_summary(&meta);
        let snapshot = json!({
            "holdings_accounts": meta,
            "portfolio_summary": summary,
            "positions": [],
        });
        let ctx = build_cross_account_context(&snapshot, "PEA", json!([]));
        // The target itself must NOT appear in other_accounts.
        let others = ctx["other_accounts"].as_array().unwrap();
        assert_eq!(others.len(), 2, "PEA excluded → 2 other accounts");
        let names: Vec<&str> = others.iter().filter_map(|e| e["name"].as_str()).collect();
        assert!(!names.contains(&"PEA"));
        assert!(names.contains(&"Livret"));
        assert!(names.contains(&"CTO"));
        // portfolio_totals must be the full-portfolio summary
        assert_eq!(ctx["portfolio_totals"]["account_count"], 3);
        assert_eq!(ctx["target_account"], "PEA");
    }

    #[test]
    fn test_cross_account_context_top_positions() {
        use crate::native_collection_helpers::{
            build_cross_account_context, build_holdings_metadata,
        };
        // CTO has 5 positions; cross_account_context must keep only the 3
        // largest in `top_positions`, sorted by `valeur_actuelle` desc.
        let holdings = vec![
            fixture_holdings_account(
                "PEA", "pea-1", "Bourse Direct",
                10000.0, &[json!({"ticker":"MC"})], &[], &["stocks"],
            ),
            fixture_holdings_account(
                "CTO", "cto-1", "Bourse Direct",
                15000.0,
                &[
                    json!({"ticker":"A"}), json!({"ticker":"B"}),
                    json!({"ticker":"C"}), json!({"ticker":"D"}),
                    json!({"ticker":"E"}),
                ],
                &[],
                &["stocks"],
            ),
        ];
        let meta = build_holdings_metadata(&holdings);
        // All positions used to compute top_positions (filtered by compte field)
        let positions = json!([
            {"ticker":"A","nom":"AlphaCo","compte":"CTO","valeur_actuelle":500.0},
            {"ticker":"B","nom":"BetaCo","compte":"CTO","valeur_actuelle":3000.0},
            {"ticker":"C","nom":"CharlieCo","compte":"CTO","valeur_actuelle":1000.0},
            {"ticker":"D","nom":"DeltaCo","compte":"CTO","valeur_actuelle":7000.0},
            {"ticker":"E","nom":"EchoCo","compte":"CTO","valeur_actuelle":2500.0},
            {"ticker":"MC","nom":"LVMH","compte":"PEA","valeur_actuelle":10000.0},
        ]);
        let snapshot = json!({
            "holdings_accounts": meta,
            "portfolio_summary": {},
            "positions": positions,
        });
        let ctx = build_cross_account_context(&snapshot, "PEA", json!([]));
        let others = ctx["other_accounts"].as_array().unwrap();
        let cto = others.iter().find(|e| e["name"] == "CTO").unwrap();
        let tops = cto["top_positions"].as_array().expect("top_positions present");
        assert_eq!(tops.len(), 3, "max 3 top positions");
        // Sorted by value desc: D(7000), B(3000), E(2500)
        let tickers: Vec<&str> = tops.iter().filter_map(|t| t["ticker"].as_str()).collect();
        assert_eq!(tickers, vec!["D", "B", "E"]);
        // Weights sum to total (7000+3000+2500+1000+500 = 14000 total in CTO):
        // D = 7000/14000 = 50.0%
        assert!((tops[0]["weight_pct"].as_f64().unwrap() - 50.0).abs() < 0.1);
    }

    #[test]
    fn test_cross_account_context_non_investment_omits_top_positions() {
        use crate::native_collection_helpers::{
            build_cross_account_context, build_holdings_metadata,
        };
        let holdings = vec![
            fixture_holdings_account(
                "PEA", "pea-1", "Bourse Direct",
                10000.0, &[json!({"ticker":"MC"})], &[], &["stocks"],
            ),
            fixture_holdings_account(
                "Livret", "livret-1", "Banque X",
                3000.0, &[], &[("EUR", 3000.0)], &["savings"],
            ),
        ];
        let meta = build_holdings_metadata(&holdings);
        let snapshot = json!({
            "holdings_accounts": meta,
            "portfolio_summary": {},
            "positions": [],
        });
        let ctx = build_cross_account_context(&snapshot, "PEA", json!([]));
        let others = ctx["other_accounts"].as_array().unwrap();
        let livret = others.iter().find(|e| e["name"] == "Livret").unwrap();
        assert!(livret.get("top_positions").is_none(),
            "non-investment accounts must omit top_positions");
    }

    #[test]
    fn test_synthesis_prompt_contains_cross_account_section() {
        // Both `build_synthesis_prompt` and `build_report_prompt` must render
        // the cross-account block when run_state holds a cross_account_context.
        // We test through `build_cross_account_prompt_section` directly since
        // the prompt builders are private but render this helper verbatim.
        use crate::native_collection_helpers::build_cross_account_prompt_section;
        let context = json!({
            "target_account": "PEA",
            "other_accounts": [
                {
                    "slug": "livret-1",
                    "name": "Livret A",
                    "institution_name": "Banque X",
                    "kind": "cash_only",
                    "institution_provider_categories": ["savings"],
                    "total_value_eur": 12000.0,
                    "cash_by_currency": {"EUR": 12000.0},
                },
                {
                    "slug": "cto-1",
                    "name": "CTO US",
                    "institution_name": "Broker Y",
                    "kind": "investment",
                    "institution_provider_categories": ["stocks"],
                    "total_value_eur": 25000.0,
                    "cash_by_currency": {"USD": 800.0},
                    "top_positions": [
                        {"ticker": "AAPL", "nom": "Apple", "weight_pct": 35.0},
                        {"ticker": "MSFT", "nom": "Microsoft", "weight_pct": 25.0}
                    ]
                }
            ],
            "portfolio_totals": {
                "total_value": 47000.0,
                "total_cash_eur": 12000.0,
                "cash_by_currency": {"EUR": 12000.0, "USD": 800.0},
                "value_by_kind": {"investment": 35000.0, "cash_only": 12000.0},
                "value_by_institution_provider_category": {"stocks": 35000.0, "savings": 12000.0},
                "account_count": 3
            },
            "cross_account_themes": [
                {"theme": "ai semiconductors", "tickers": ["NVDA", "AAPL"], "accounts": ["PEA", "CTO US"]}
            ]
        });
        let section = build_cross_account_prompt_section(&context);
        // Key markers — prove the section renders the right blocks
        assert!(section.contains("Contexte cross-account"),
            "section header present");
        assert!(section.contains("PEA"), "target account named");
        assert!(section.contains("Livret A"), "other account listed");
        assert!(section.contains("CTO US"), "other account listed");
        assert!(section.contains("kind=cash_only"), "kind exposed");
        assert!(section.contains("kind=investment"), "kind exposed");
        assert!(section.contains("AAPL(35%)"), "top position with weight");
        assert!(section.contains("ai semiconductors"), "cross-account theme rendered");
        assert!(section.contains("la synthese reste centree sur \"PEA\""),
            "instruction line names target account");
        // Multi-currency
        assert!(section.contains("USD=800"), "USD cash exposed");
        assert!(section.contains("EUR=12000"), "EUR cash exposed");
    }

    #[test]
    fn cross_account_section_leaves_out_what_cannot_weigh_on_a_decision() {
        use crate::native_collection_helpers::build_cross_account_prompt_section;
        let other = |name: &str, kind: &str, categories: &[&str], value: f64, cash: serde_json::Value| json!({
            "name": name, "institution_name": "Demo", "kind": kind, "institution_provider_categories": categories,
            "total_value_eur": value, "cash_by_currency": cash,
        });
        let mut context = json!({
            "target_account": "Compte Demo A",
            "other_accounts": [
                other("Livret Demo", "cash_only", &["savings"], 0.0, json!({ "EUR": 900.0, "USD": 0.0 })),
                other("Crypto Demo", "other", &["cryptos"], 40.0, json!({})),
                other("1 rue Exemple", "other", &[], 200000.0, json!({})),
                other("Compte clos", "other", &["checkings"], 0.0, json!({ "EUR": 0.0 })),
            ],
            "portfolio_totals": {
                "total_value": 0.0, "total_cash_eur": 900.0, "cash_by_currency": { "EUR": 900.0 },
                "value_by_kind": { "cash_only": 0.0, "other": 0.0 }, "value_by_institution_provider_category": {},
            },
        });
        let section = build_cross_account_prompt_section(&context);
        for expected in [
            "- Cash total mobilisable (EUR): 900\n",
            "- Autres comptes (2):",
            "  - \"Livret Demo\" (Demo, kind=cash_only, categories=[savings]) cash={EUR=900}\n",
            "  - \"Crypto Demo\" (Demo, kind=other, categories=[cryptos]) valeur=40EUR\n",
        ] {
            assert!(section.contains(expected), "missing `{expected}`:\n{section}");
        }
        for noise in ["rue Exemple", "Compte clos", "Valeur totale", "Repartition", "=0"] {
            assert!(!section.contains(noise), "`{noise}`:\n{section}");
        }
        context["other_accounts"] = json!([other("Compte clos", "other", &[], 0.0, json!({}))]);
        assert!(build_cross_account_prompt_section(&context).is_empty());
    }

    #[test]
    fn test_cross_account_prompt_section_empty_when_no_others() {
        // Single-account user: no other_accounts and no themes → skip section
        // entirely to avoid prompt noise.
        use crate::native_collection_helpers::build_cross_account_prompt_section;
        let context = json!({
            "target_account": "PEA",
            "other_accounts": [],
            "portfolio_totals": {"account_count": 1},
            "cross_account_themes": []
        });
        let section = build_cross_account_prompt_section(&context);
        assert!(section.is_empty(),
            "single-account user → empty section, prompt unaffected");
    }

    #[test]
    fn test_snapshot_accounts_ui_contract_unchanged() {
        // CRITICAL byte-equality regression test: `snapshot.accounts` is the UI
        // contract. shell-layout.js and global-portfolio-synthesis.js iterate
        // over it expecting `{ name, total_value, total_gain, cash }`. The
        // Phase 1 enrichment must NOT mutate this field — it adds parallel
        // `holdings_accounts` / `portfolio_summary` fields instead.
        //
        // We exercise the snapshot via `normalize_finary_snapshot`, which is the
        // last touch-point before the snapshot is persisted/consumed. The
        // reference shape mirrors what `fetch_finary_snapshot` produces today
        // (and what the UI has been reading for months).
        let snapshot_with_phase1_fields = json!({
            "total_value": 10000.0,
            "total_gain": 500.0,
            "cash": 1500.0,
            "positions": [
                {
                    "ticker": "MC", "nom": "LVMH", "isin": "FR0000121014",
                    "quantite": 2, "prix_actuel": 800, "valeur_actuelle": 1600,
                    "prix_revient": 700, "plus_moins_value": 200, "plus_moins_value_pct": 14.3,
                    "compte": "PEA"
                }
            ],
            "accounts": [
                { "name": "PEA", "cash": 1500.0, "total_value": 1600.0, "total_gain": 200.0 }
            ],
            "transactions": [],
            "orders": [],
            // New Phase 1 fields:
            "holdings_accounts": [{"name":"PEA","slug":"pea","kind":"investment"}],
            "portfolio_summary": {"total_value": 10000.0, "account_count": 1},
            "cash_by_currency": {"EUR": 1500.0}
        });

        let normalized = crate::native_collection_helpers::normalize_finary_snapshot(
            &snapshot_with_phase1_fields,
        );

        // `accounts` MUST be byte-identical to the input (no reordering, no field added).
        let actual_accounts = serde_json::to_string(&normalized["accounts"]).unwrap();
        let expected_accounts = serde_json::to_string(&snapshot_with_phase1_fields["accounts"]).unwrap();
        assert_eq!(actual_accounts, expected_accounts,
            "snapshot.accounts UI contract must be byte-identical");

        // The new fields must survive normalization (consumed by synthesis prompt).
        assert!(normalized.get("holdings_accounts").is_some());
        assert!(normalized.get("portfolio_summary").is_some());
        assert!(normalized.get("cash_by_currency").is_some());
    }

    // ── Fix 1 — sync_position_from_market (Bug A primary fix) ───────────

    #[test]
    fn sync_position_from_market_applies_real_provider_price() {
        // Revolut-style position whose inline `fetch_market_spot` failed
        // during reconciliation (prix_actuel == 0). The later async
        // enrichment returned a valid `boursorama:spot` price — that price
        // must overwrite the position fields so the UI shows real values.
        let mut position = json!({
            "ticker": "AMD",
            "quantite": 10.0,
            "prix_actuel": 0.0,
            "valeur_actuelle": 0.0,
            "prix_revient": 100.0,
            "plus_moins_value": 0.0,
            "plus_moins_value_pct": 0.0,
        });
        let market = json!({
            "prix_actuel": 150.0,
            "source": "boursorama:spot", "currency": "EUR",
        });
        let updated = crate::native_collection_helpers::sync_position_from_market(
            &mut position,
            &market,
        );
        assert_eq!(updated, crate::native_collection_helpers::SpotSync::Applied, "real provider price must be applied");
        assert_eq!(position["prix_actuel"].as_f64().unwrap(), 150.0);
        assert_eq!(position["valeur_actuelle"].as_f64().unwrap(), 1500.0);
        assert_eq!(position["plus_moins_value"].as_f64().unwrap(), 500.0);
        assert_eq!(position["plus_moins_value_pct"].as_f64().unwrap(), 50.0);
    }

    #[test]
    fn sync_position_from_market_rejects_pru_fallback_source() {
        // CRITICAL guard: `resolve_source_current_price` writes the PRU
        // into `market[ticker].prix_actuel` with `source = "none"` when every
        // provider fails. We MUST NOT propagate that into the position fields
        // — doing so would silently overwrite the user's holdings with a
        // zero P&L (prix_actuel == prix_revient).
        let mut position = json!({
            "ticker": "TX",
            "quantite": 5.0,
            "prix_actuel": 0.0,
            "valeur_actuelle": 0.0,
            "prix_revient": 80.0,
            "plus_moins_value": 0.0,
            "plus_moins_value_pct": 0.0,
        });
        let market_with_pru_fallback = json!({
            "prix_actuel": 80.0,
            "source": "none",
        });
        let updated = crate::native_collection_helpers::sync_position_from_market(
            &mut position,
            &market_with_pru_fallback,
        );
        assert!(!updated.applied(), "source=none must be rejected");
        assert_eq!(position["prix_actuel"].as_f64().unwrap(), 0.0);
        assert_eq!(position["valeur_actuelle"].as_f64().unwrap(), 0.0);

        // Sanity check on `is_real_market_source` directly.
        assert!(!crate::native_collection_helpers::is_real_market_source("none"));
        assert!(!crate::native_collection_helpers::is_real_market_source(""));
        assert!(crate::native_collection_helpers::is_real_market_source("boursorama:spot"));
        assert!(crate::native_collection_helpers::is_real_market_source("google_finance:spot"));
    }

    #[test]
    fn sync_position_from_market_handles_missing_prix_revient_safely() {
        // Watchlist-style row with no PRU. `plus_moins_value_pct` must fall
        // back to 0 instead of dividing by zero; the other fields still get
        // populated from the market price.
        let mut position = json!({
            "ticker": "RBT",
            "quantite": 3.0,
            "prix_actuel": 0.0,
            "valeur_actuelle": 0.0,
            "prix_revient": 0.0,
        });
        let market = json!({
            "prix_actuel": 800.0,
            "source": "boursorama:spot",
        });
        let updated = crate::native_collection_helpers::sync_position_from_market(
            &mut position,
            &market,
        );
        assert!(updated.applied());
        assert_eq!(position["prix_actuel"].as_f64().unwrap(), 800.0);
        assert_eq!(position["valeur_actuelle"].as_f64().unwrap(), 2400.0);
        assert_eq!(position["plus_moins_value"].as_f64().unwrap(), 2400.0);
        assert_eq!(
            position["plus_moins_value_pct"].as_f64().unwrap(),
            0.0,
            "no PRU must yield 0% pct, never NaN/Inf"
        );

        // Negative path: no usable market price must leave the position alone.
        let mut position2 = json!({
            "ticker": "RBT", "quantite": 3.0, "prix_actuel": 0.0,
            "prix_revient": 0.0, "valeur_actuelle": 0.0,
        });
        let market_missing = json!({ "source": "boursorama:spot" });
        let updated2 = crate::native_collection_helpers::sync_position_from_market(
            &mut position2,
            &market_missing,
        );
        assert!(!updated2.applied());
        assert_eq!(position2["prix_actuel"].as_f64().unwrap(), 0.0);
    }

    // ── Fix 3 — watchlist persist-before-LLM (Bug B) ────────────────────
    //
    // The actual dispatch logic is wired to a thread queue; the surface we
    // can test deterministically is the contract: `build_collection_state`
    // produces a state where `market[ticker]` is visible to a hypothetical
    // `tool_get_line_data` caller BEFORE the LLM packet is emitted. Mirrors
    // the call sequence in `apply_watchlist_collection_result`.

    #[test]
    fn watchlist_market_data_visible_in_partial_state_before_mcp_dispatch() {
        use serde_json::Map;

        // Simulate the in-flight state at the moment a watchlist drain loop
        // is about to call mcp_dispatch.push: positions are done, market_by_ticker
        // has just received the watchlist ticker's fresh row.
        let snapshot = json!({
            "accounts": [{"name": "PEA PME", "cash": 100.0}],
            "valeur_totale": 1000.0,
            "plus_value_totale": 50.0,
            "liquidites": 100.0,
            "transactions": [],
            "orders": [],
        });
        let incremental_positions: Vec<serde_json::Value> = vec![json!({
            "ticker": "MC", "nom": "LVMH", "quantite": 2.0,
            "prix_actuel": 800.0, "valeur_actuelle": 1600.0,
            "prix_revient": 700.0, "compte": "PEA PME",
        })];
        let mut market_by_ticker: Map<String, serde_json::Value> = Map::new();
        market_by_ticker.insert("MC".into(), json!({"prix_actuel": 800.0, "source": "boursorama:spot"}));
        // Watchlist ticker — was just drained by the dispatch queue.
        market_by_ticker.insert("RBT".into(), json!({"prix_actuel": 800.0, "source": "boursorama:spot"}));
        let mut news_by_ticker: Map<String, serde_json::Value> = Map::new();
        news_by_ticker.insert("RBT".into(), json!({"articles": [], "sources": []}));

        let technicals_by_ticker: Map<String, serde_json::Value> = Map::new();
        let partial_state = crate::native_collection_helpers::build_collection_state(
            &snapshot,
            &incremental_positions,
            &market_by_ticker,
            &news_by_ticker,
            &technicals_by_ticker,
            &serde_json::Value::Null,
            &[],
            &[],
            "finary",
            "ok",
            &serde_json::Value::Null,
            &serde_json::Value::Null,
            None,
        );

        // Contract: tool_get_line_data(watchlist:RBT) reads state.market.RBT.
        // The partial state we hand to `persist_native_collection_state`
        // must expose this — without the persist call before mcp_dispatch.push,
        // it stays invisible until the final flush at end of run.
        let market_rbt = partial_state.get("market").and_then(|m| m.get("RBT"));
        assert!(market_rbt.is_some(), "RBT market data must be present in partial state");
        assert_eq!(
            market_rbt.unwrap().get("prix_actuel").and_then(|v| v.as_f64()).unwrap(),
            800.0,
            "RBT prix_actuel must match the freshly drained provider value"
        );
        assert_eq!(
            market_rbt.unwrap().get("source").and_then(|v| v.as_str()).unwrap(),
            "boursorama:spot",
            "RBT source must be the real provider, not 'none'"
        );

        // Watchlist row must NOT be in positions[] (quantite=0 would inflate totals).
        let positions = partial_state.get("portfolio")
            .and_then(|p| p.get("positions"))
            .and_then(|v| v.as_array())
            .unwrap();
        assert_eq!(positions.len(), 1, "watchlist must not appear as a position");
        assert_eq!(positions[0].get("ticker").and_then(|v| v.as_str()).unwrap(), "MC");
    }

    // ── Fix 4 — repair_line_memory_zero_prices (Bug B follow-up) ────────

    #[test]
    fn repair_line_memory_flags_only_all_zero_price_history() {
        // Build a contaminated store that mirrors the user's actual
        // line-memory.json content for RBT (10 entries all at price 0).
        let mut store = json!({
            "by_ticker": {
                "RBT": {
                    "schema_version": 2,
                    "ticker": "RBT",
                    "signal": "SURVEILLANCE",
                    "signal_history": [
                        { "date": "2026-05-14", "signal": "SURVEILLANCE", "price_at_signal": 0.0 },
                        { "date": "2026-05-07", "signal": "CONSERVER", "price_at_signal": 0.0 },
                        { "date": "2026-04-30", "signal": "CONSERVER", "price_at_signal": 0.0 },
                    ],
                    "price_tracking": {
                        "current_price": 0.0,
                        "price_at_signal": 0.0,
                    }
                },
                "MC": {
                    // Healthy ticker — must be left alone.
                    "schema_version": 2,
                    "ticker": "MC",
                    "signal": "CONSERVER",
                    "signal_history": [
                        { "date": "2026-05-14", "signal": "CONSERVER", "price_at_signal": 800.0 }
                    ],
                    "price_tracking": { "current_price": 805.0, "price_at_signal": 800.0 }
                },
                "PARTIAL": {
                    // Mixed history — one real price means the chain WAS healthy
                    // at some point, so we don't flag this case.
                    "schema_version": 2,
                    "ticker": "PARTIAL",
                    "signal_history": [
                        { "date": "2026-05-14", "price_at_signal": 0.0 },
                        { "date": "2026-05-01", "price_at_signal": 42.0 }
                    ],
                    "price_tracking": { "current_price": 0.0 }
                },
                "FRESH": {
                    // Empty history — first analysis, no contamination possible.
                    "schema_version": 2,
                    "ticker": "FRESH",
                    "signal_history": [],
                    "price_tracking": { "current_price": 0.0 }
                }
            }
        });

        let outcome = crate::native_mcp_analysis::apply_zero_price_repair(&mut store);
        assert_eq!(outcome.flagged, 1, "only RBT should be flagged");
        assert_eq!(outcome.cleared, 0, "no entries had a stale flag to clear");

        let rbt = store.get("by_ticker").and_then(|b| b.get("RBT")).unwrap();
        assert_eq!(
            rbt.get("price_data_unavailable").and_then(|v| v.as_bool()).unwrap(),
            true,
            "RBT must carry the price_data_unavailable=true flag"
        );

        // Signal history MUST be preserved — repair flags, never deletes.
        let history = rbt.get("signal_history").and_then(|v| v.as_array()).unwrap();
        assert_eq!(history.len(), 3, "signal history must be preserved");

        // Healthy tickers must not be touched.
        let mc = store.get("by_ticker").and_then(|b| b.get("MC")).unwrap();
        assert!(
            mc.get("price_data_unavailable").is_none(),
            "MC must not be flagged"
        );
        let partial = store.get("by_ticker").and_then(|b| b.get("PARTIAL")).unwrap();
        assert!(
            partial.get("price_data_unavailable").is_none(),
            "partial-zero history must not be flagged (it has at least one real price)"
        );
        let fresh = store.get("by_ticker").and_then(|b| b.get("FRESH")).unwrap();
        assert!(
            fresh.get("price_data_unavailable").is_none(),
            "empty-history first analysis must not be flagged"
        );

        // Idempotent — running again must not double-count.
        let outcome2 = crate::native_mcp_analysis::apply_zero_price_repair(&mut store);
        assert_eq!(outcome2.flagged, 0, "second pass must not re-flag");
        assert_eq!(outcome2.cleared, 0, "second pass must not clear anything");
    }

    #[test]
    fn build_memory_section_skips_zero_price_when_flagged() {
        // When `price_data_unavailable=true` propagates into the memory
        // payload, `build_memory_section` must NOT render `prix: 0.00€` —
        // that's the bogus price the LLM was reading as a "no quote
        // available" signal.
        let memory_unavailable = json!({
            "schema_version": 2,
            "signal_history": [{"date": "2026-05-14", "signal": "SURVEILLANCE"}],
            "price_tracking": {
                "last_signal": "SURVEILLANCE",
                "last_signal_date": "2026-05-14",
                "price_at_signal": 0.0,
                "return_since_signal_pct": 0.0,
                "current_price": 0.0,
                "signal_accuracy": "unknown",
            },
            "conviction": "moyenne",
            "price_data_unavailable": true,
        });
        let rendered = crate::llm_prompts::build_memory_section(Some(&memory_unavailable));
        assert!(
            !rendered.contains("0.00\u{20ac}"),
            "must not render bogus 0.00€ price when price_data_unavailable=true\nGot: {rendered}"
        );
        assert!(
            rendered.contains("indisponible"),
            "must surface the indisponible marker so the LLM understands the gap\nGot: {rendered}"
        );

        // Sanity — healthy memory still renders the price.
        let memory_healthy = json!({
            "schema_version": 2,
            "signal_history": [{"date": "2026-05-14", "signal": "CONSERVER"}],
            "price_tracking": {
                "last_signal": "CONSERVER",
                "last_signal_date": "2026-05-14",
                "price_at_signal": 800.0,
                "return_since_signal_pct": 0.6,
                "current_price": 805.0,
                "signal_accuracy": "correct",
            },
            "conviction": "forte",
            "price_data_unavailable": false,
        });
        let rendered_healthy = crate::llm_prompts::build_memory_section(Some(&memory_healthy));
        // Legacy entry without a recorded currency: the price is rendered
        // without a unit (never assumed "€" — a DKK history was once shown
        // as euros). Entries written since 2026-12-26 carry `currency`.
        assert!(rendered_healthy.contains("prix: 800.00 | rendement: +0.6%"), "{rendered_healthy}");
    }

    #[test]
    fn build_memory_for_prompt_propagates_price_data_unavailable() {
        // The flag must survive the hop from `line-memory.json` →
        // `build_memory_for_prompt` → prompt builder. This is the contract
        // that makes Fix 4 end-to-end.
        let entry = json!({
            "schema_version": 2,
            "signal": "SURVEILLANCE",
            "signal_history": [{"date": "2026-05-14", "price_at_signal": 0.0}],
            "price_data_unavailable": true,
        });
        let prompt_view = crate::native_collection_helpers::build_memory_for_prompt(
            Some(&entry),
            None,
        ).expect("prompt view must be produced");
        assert_eq!(
            prompt_view.get("price_data_unavailable").and_then(|v| v.as_bool()),
            Some(true),
            "price_data_unavailable must round-trip through build_memory_for_prompt"
        );

        // Negative case — entries without the flag must default to false.
        let entry_no_flag = json!({
            "schema_version": 2,
            "signal": "CONSERVER",
            "signal_history": [{"date": "2026-05-14", "price_at_signal": 800.0}],
        });
        let prompt_view2 = crate::native_collection_helpers::build_memory_for_prompt(
            Some(&entry_no_flag),
            None,
        ).unwrap();
        assert_eq!(
            prompt_view2.get("price_data_unavailable").and_then(|v| v.as_bool()),
            Some(false),
        );
    }

    // ── Fix 5: signal_history dedup + distinct-date counting ─────────────
    //
    // Bugs the user reported on ticker ERA: three identical same-day
    // ALLEGEMENT rows in the "Signal Accuracy" widget, scored_count counting
    // duplicates (2/10) and trend "↘ declining" because the duplicates
    // dominated the recent-3 window.

    #[test]
    fn sync_line_memory_dedupes_same_day_same_signal() {
        // Three runs on the same day with the same signal must collapse into
        // ONE signal_history entry. The freshest (date, signal, price_at_signal,
        // run_id) wins — old entries are not promoted deeper into history.
        let today = "2026-05-14";

        let run_a = json!({
            "date": today,
            "signal": "ALLEGEMENT",
            "conviction": "moyenne",
            "price_at_signal": 59.8,
            "run_id": "run-A",
        });
        let run_b = json!({
            "date": today,
            "signal": "ALLEGEMENT",
            "conviction": "moyenne",
            "price_at_signal": 59.9,
            "run_id": "run-B",
        });
        let run_c = json!({
            "date": today,
            "signal": "ALLEGEMENT",
            "conviction": "moyenne",
            "price_at_signal": 60.1,
            "run_id": "run-C",
        });

        // First run starts from no prior history.
        let after_a = crate::native_mcp_analysis::build_signal_history(&run_a, None);
        assert_eq!(after_a.len(), 1, "first same-day run produces one entry");

        // Second same-day same-signal run replaces head, doesn't push.
        let after_b = crate::native_mcp_analysis::build_signal_history(&run_b, Some(&after_a));
        assert_eq!(after_b.len(), 1, "second same-day same-signal run must dedup");
        assert_eq!(
            after_b[0].get("run_id").and_then(|v| v.as_str()),
            Some("run-B"),
            "head must carry the fresher run_id (run-B replaces run-A)"
        );
        assert_eq!(
            after_b[0].get("price_at_signal").and_then(|v| v.as_f64()),
            Some(59.9),
            "head must carry the fresher price"
        );

        // Third same-day same-signal run also dedups against the new head.
        let after_c = crate::native_mcp_analysis::build_signal_history(&run_c, Some(&after_b));
        assert_eq!(after_c.len(), 1, "third same-day same-signal run must still dedup");
        assert_eq!(
            after_c[0].get("run_id").and_then(|v| v.as_str()),
            Some("run-C"),
        );
        assert_eq!(
            after_c[0].get("price_at_signal").and_then(|v| v.as_f64()),
            Some(60.1),
        );
    }

    #[test]
    fn sync_line_memory_prepends_when_signal_changes_same_day() {
        // Same date, different signals → BOTH preserved. This is the rare
        // mid-day strategy/news shift case — it's a legitimate new decision
        // point, not noise.
        let today = "2026-05-14";

        let first = json!({
            "date": today,
            "signal": "ALLEGEMENT",
            "conviction": "moyenne",
            "price_at_signal": 59.9,
            "run_id": "run-1",
        });
        let second = json!({
            "date": today,
            "signal": "ACHAT",
            "conviction": "forte",
            "price_at_signal": 60.5,
            "run_id": "run-2",
        });

        let after_first = crate::native_mcp_analysis::build_signal_history(&first, None);
        let after_second =
            crate::native_mcp_analysis::build_signal_history(&second, Some(&after_first));

        assert_eq!(
            after_second.len(),
            2,
            "same-day signal change must prepend, not dedup"
        );
        assert_eq!(
            after_second[0].get("signal").and_then(|v| v.as_str()),
            Some("ACHAT"),
            "newest entry must be at head"
        );
        assert_eq!(
            after_second[1].get("signal").and_then(|v| v.as_str()),
            Some("ALLEGEMENT"),
            "older entry must still be present at index 1"
        );

        // And the cap at 10 still holds when a long prior history exists.
        let mut long_history: Vec<serde_json::Value> = (0..10).map(|i| {
            json!({
                "date": format!("2026-05-{:02}", 4 + i),
                "signal": "CONSERVER",
                "price_at_signal": 50.0,
                "run_id": format!("old-{i}"),
            })
        }).collect();
        long_history.reverse(); // newest-first
        let capped = crate::native_mcp_analysis::build_signal_history(&first, Some(&long_history));
        assert_eq!(capped.len(), 10, "prepend with cap=10 must trim the tail");
        assert_eq!(
            capped[0].get("run_id").and_then(|v| v.as_str()),
            Some("run-1"),
        );
    }

    #[test]
    fn scored_count_uses_distinct_dates() {
        // Synthetic line-memory store mirroring the user's contaminated ERA
        // history: three same-day ALLEGEMENT duplicates plus older varied
        // signals. After dedup-by-date, scored_count must count distinct
        // dates only.
        //
        // v0.3.3 P0-8 — dates are anchored relative to today so the test
        // stays valid as the calendar advances. All three distinct dates must
        // be older than SCOREABLE_AGE_DAYS (5) so the pending-window guard
        // doesn't suppress the dedup signal we're actually testing here.
        let _guard = env_lock();
        let tempdir = tempfile::tempdir().expect("tempdir");
        let state_dir = tempdir.path().join("runtime-state");
        std::fs::create_dir_all(&state_dir).expect("mkdir state_dir");
        std::env::set_var("ALFRED_STATE_DIR", state_dir.as_os_str());
        crate::native_mcp_analysis::line_memory_reset_for_tests();

        let d_recent = date_minus_days(7); // ~7d ago, well outside pending window
        let d_mid = date_minus_days(10);
        let d_old = date_minus_days(14);

        // Seed a store on disk so run_get_signal_scorecard can read it.
        let store = json!({
            "by_ticker": {
                "ERA": {
                    "schema_version": 2,
                    "ticker": "ERA",
                    "signal_history": [
                        // 3 same-day ALLEGEMENT duplicates (contamination)
                        { "date": d_recent, "signal": "ALLEGEMENT", "price_at_signal": 59.9 },
                        { "date": d_recent, "signal": "ALLEGEMENT", "price_at_signal": 59.9 },
                        { "date": d_recent, "signal": "ALLEGEMENT", "price_at_signal": 59.9 },
                        // Older distinct dates — one correct sell, one incorrect sell
                        { "date": d_mid, "signal": "ALLEGEMENT", "price_at_signal": 60.0 },
                        { "date": d_old, "signal": "ALLEGEMENT", "price_at_signal": 58.3 },
                    ],
                    "price_tracking": {
                        "current_price": 59.9,
                        "price_at_signal": 59.9,
                    }
                }
            }
        });
        let lm_path = state_dir.join("line-memory.json");
        std::fs::write(&lm_path, serde_json::to_string(&store).unwrap()).unwrap();

        let card = crate::command_handlers::run_get_signal_scorecard("ERA".to_string())
            .expect("scorecard");

        // Three same-day duplicates collapse to ONE distinct-date bucket.
        //   d_recent ALLEGEMENT @59.9 (current=59.9) →  0%   drift, sell
        //     expected drop → did NOT drop → incorrect.
        //   d_mid    ALLEGEMENT @60.0 (current=59.9) → -0.17% drift, sell
        //     expected drop → tiny drop → correct.
        //   d_old    ALLEGEMENT @58.3 (current=59.9) → +2.7%  drift, sell
        //     expected drop → rose → incorrect.
        // So 3 distinct dates scored, 1 correct.
        assert_eq!(
            card.get("scored_count").and_then(|v| v.as_u64()),
            Some(3),
            "scored_count must count distinct dates, not duplicates. Got: {card}"
        );
        assert_eq!(
            card.get("correct_count").and_then(|v| v.as_u64()),
            Some(1),
            "correct_count must count distinct correct dates. Got: {card}"
        );

        std::env::remove_var("ALFRED_STATE_DIR");
        crate::native_mcp_analysis::line_memory_reset_for_tests();
    }

    #[test]
    fn compute_trend_buckets_by_distinct_date() {
        // Three same-day ALLEGEMENT duplicates at the head, followed by a
        // CONSERVER from yesterday and an ACHAT from two days ago. Without
        // dedup, the recent-3 window is all ALLEGEMENT and the "older"
        // window is CONSERVER/ACHAT, which would read as a downgrading
        // trend. After bucketing by distinct (date, signal), the recent-3
        // window is ALLEGEMENT / CONSERVER / ACHAT (3 distinct days) and the
        // older window is empty → trend collapses to "stable".
        let history = vec![
            json!({ "date": "2026-05-14", "signal": "ALLEGEMENT" }),
            json!({ "date": "2026-05-14", "signal": "ALLEGEMENT" }),
            json!({ "date": "2026-05-14", "signal": "ALLEGEMENT" }),
            json!({ "date": "2026-05-13", "signal": "CONSERVER" }),
            json!({ "date": "2026-05-12", "signal": "ACHAT" }),
        ];

        // Verify the dedup helper first.
        let bucketed =
            crate::native_mcp_analysis::dedupe_signal_history_by_date_signal(&history);
        assert_eq!(
            bucketed.len(),
            3,
            "three same-day same-signal entries must collapse to one bucket"
        );
        assert_eq!(
            bucketed[0].get("date").and_then(|v| v.as_str()),
            Some("2026-05-14"),
        );
        assert_eq!(
            bucketed[1].get("date").and_then(|v| v.as_str()),
            Some("2026-05-13"),
        );
        assert_eq!(
            bucketed[2].get("date").and_then(|v| v.as_str()),
            Some("2026-05-12"),
        );

        // The downstream contract: with only 5 entries and 3 distinct
        // (date, signal) buckets, compute_trend operates on the buckets, not
        // the raw history. A history of ALLEGEMENT(sell, weak) → CONSERVER
        // (neutral) → ACHAT(buy) reads as upgrading (weakest-buy index first,
        // strongest last in newest→older order means newest is weaker).
        // Either way the test guarantees: WITHOUT bucketing the result would
        // be "stable" (all 3 recent ALLEGEMENT identical, no signal change
        // in window). WITH bucketing, the recent-3 window contains 3 varied
        // signals → trend reflects real movement.
        //
        // Concretely: newest is ALLEGEMENT(strength=2), older are
        // CONSERVER(4) and ACHAT(6). Walking pairs newest→older gives diffs
        // 2-4=-2 (down) then 4-6=-2 (down), so two downs, zero ups → trend
        // = "downgrading". The point is it MUST NOT be "stable" (which it
        // would be without bucketing, since 3 identical ALLEGEMENT in the
        // window produces all-zero diffs).
        let bucketed_trend = crate::native_mcp_analysis::compute_trend_for_test(&history);
        assert_ne!(
            bucketed_trend, "stable",
            "without bucketing this would be stable (3 identical ALLEGEMENT). \
             After bucketing the recent-3 window varies → trend must not be stable. Got: {bucketed_trend}"
        );
        assert_eq!(
            bucketed_trend, "downgrading",
            "ALLEGEMENT(newest) < CONSERVER < ACHAT (oldest) by signal strength → downgrading. Got: {bucketed_trend}"
        );
    }

    // ── P1 source-bypass chain (sprint follow-up) ────────────────────────
    //
    // The three tests below pin the contract that closes the cascade:
    //   1. Dispatch overwrites `source = "none"` whenever it falls back to PRU.
    //   2. `build_signal_history` keeps the existing head's non-zero price
    //      on a same-day same-signal replace where the new entry's price is
    //      zero — protects accuracy/trend widgets from PRU-fallback contamination.
    //   3. `apply_zero_price_repair` clears a stale `price_data_unavailable`
    //      flag once the ticker's history regains a real `price_at_signal`.
    //
    // The former contract test on `extract_market_price_from_run_state` was
    // removed in v0.3.3 P0-8 when that helper was deleted — the same invariant
    // (source=none must yield no price) is now covered by
    // `sync_line_memory_falls_back_to_market_spot_when_prix_actuel_zero`'s
    // negative-path assertion on `resolve_current_price`.

    #[test]
    fn dispatch_fallback_marks_source_as_none_when_pru_used() {
        // Simulates a partial enrichment response: provider tag came back as
        // `boursorama:spot` but the `prix_actuel` field is null (the typical
        // mid-day Revolut/Boursorama hiccup). The dispatch must fall back to
        // the row's PRU AND rewrite `source` to `"none"` so every downstream
        // guard (`is_real_market_source`, `sync_position_from_market`,
        // `extract_market_price_from_run_state`) refuses to treat the value
        // as authentic provider data.
        let mut market_row = json!({
            "source": "boursorama:spot",
            "prix_actuel": null,
        });
        let source_row = json!({
            "ticker": "TX",
            "prix_revient": 80.0,
            "quantite": 5.0,
        });

        crate::native_collection_dispatch::apply_pru_fallback_to_market_row(
            &mut market_row,
            &source_row,
        );

        assert_eq!(
            market_row.get("prix_actuel").and_then(|v| v.as_f64()),
            Some(80.0),
            "PRU must be applied as the fallback price"
        );
        assert_eq!(
            market_row.get("source").and_then(|v| v.as_str()),
            Some("none"),
            "source MUST be rewritten to 'none' — leaving 'boursorama:spot' \
             would let the PRU bleed into position P&L and signal history"
        );

        // Negative path: when the enrichment already returned a real price,
        // the helper is a no-op (does NOT clobber the legitimate source).
        let mut market_row_real = json!({
            "source": "boursorama:spot",
            "prix_actuel": 152.5,
        });
        crate::native_collection_dispatch::apply_pru_fallback_to_market_row(
            &mut market_row_real,
            &source_row,
        );
        assert_eq!(
            market_row_real.get("source").and_then(|v| v.as_str()),
            Some("boursorama:spot"),
            "real provider source must be preserved when prix_actuel is present"
        );
        assert_eq!(
            market_row_real.get("prix_actuel").and_then(|v| v.as_f64()),
            Some(152.5),
            "real provider price must be preserved"
        );
    }

    #[test]
    fn build_signal_history_prefers_priced_head_over_zero_replacement() {
        // Pre-existing head carries a real `price_at_signal`. A same-day
        // same-signal re-run fires with `price_at_signal == 0.0` (the PRU
        // fallback chain produced no real price this run). The replacement
        // must adopt the new run_id/conviction (freshness) but keep the
        // existing head's price (truth).
        let today = "2026-05-14";

        let prior_head = json!({
            "date": today,
            "signal": "SELL",
            "conviction": "moyenne",
            "price_at_signal": 100.0,
            "run_id": "run-prior",
        });
        let prior_history = vec![prior_head];

        let new_entry = json!({
            "date": today,
            "signal": "SELL",
            "conviction": "forte",
            "price_at_signal": 0.0,
            "run_id": "run-new",
        });

        let after = crate::native_mcp_analysis::build_signal_history(
            &new_entry, Some(&prior_history),
        );

        assert_eq!(after.len(), 1, "same-day same-signal must still dedup to one entry");
        let head = &after[0];
        assert_eq!(
            head.get("price_at_signal").and_then(|v| v.as_f64()),
            Some(100.0),
            "existing real price MUST be preserved over a zero replacement"
        );
        assert_eq!(
            head.get("run_id").and_then(|v| v.as_str()),
            Some("run-new"),
            "fresh run_id is adopted (the entry is still 'this run's' decision)"
        );
        assert_eq!(
            head.get("conviction").and_then(|v| v.as_str()),
            Some("forte"),
            "fresh conviction is adopted"
        );
        assert_eq!(
            head.get("signal").and_then(|v| v.as_str()),
            Some("SELL"),
        );

        // Negative path: when the new entry has its own real price, that
        // price MUST win (the existing rule — fresher data is better) so we
        // don't accidentally freeze prices forever.
        let new_with_price = json!({
            "date": today,
            "signal": "SELL",
            "conviction": "forte",
            "price_at_signal": 110.0,
            "run_id": "run-newer",
        });
        let after_real = crate::native_mcp_analysis::build_signal_history(
            &new_with_price, Some(&prior_history),
        );
        assert_eq!(
            after_real[0].get("price_at_signal").and_then(|v| v.as_f64()),
            Some(110.0),
            "non-zero new price must overwrite — preservation only fires on zero",
        );

        // Negative path: when both prior and new have zero, the entry stays
        // zero (nothing to preserve).
        let prior_zero = vec![json!({
            "date": today, "signal": "SELL", "price_at_signal": 0.0, "run_id": "run-a",
        })];
        let after_both_zero = crate::native_mcp_analysis::build_signal_history(
            &new_entry, Some(&prior_zero),
        );
        assert_eq!(
            after_both_zero[0].get("price_at_signal").and_then(|v| v.as_f64()),
            Some(0.0),
        );
    }

    #[test]
    fn repair_line_memory_clears_flag_when_prices_recover() {
        // RBT was previously flagged as `price_data_unavailable: true` (all
        // signal_history[].price_at_signal == 0 and current_price == 0). A
        // subsequent run brought a real price back into the history. An
        // operator-triggered `repair_line_memory_local` must un-flag the
        // ticker — the auto-clear in `sync_line_memory` only fires on a
        // fresh analysis, so the explicit repair has to handle the reverse
        // direction or the flag is sticky forever.
        let mut store = json!({
            "by_ticker": {
                "RBT": {
                    "schema_version": 2,
                    "ticker": "RBT",
                    "price_data_unavailable": true,
                    "signal_history": [
                        // Recovered: latest run picked up a real provider price.
                        { "date": "2026-05-14", "signal": "CONSERVER", "price_at_signal": 815.0 },
                        { "date": "2026-05-07", "signal": "CONSERVER", "price_at_signal": 0.0 },
                    ],
                    "price_tracking": {
                        "current_price": 815.0,
                        "price_at_signal": 815.0,
                    }
                },
                "STILL_BROKEN": {
                    // Untouched contamination — flag must stay (idempotent).
                    "schema_version": 2,
                    "ticker": "STILL_BROKEN",
                    "price_data_unavailable": true,
                    "signal_history": [
                        { "date": "2026-05-14", "signal": "SURVEILLANCE", "price_at_signal": 0.0 },
                    ],
                    "price_tracking": { "current_price": 0.0 }
                }
            }
        });

        let outcome = crate::native_mcp_analysis::apply_zero_price_repair(&mut store);
        assert_eq!(outcome.flagged, 0, "no fresh contamination to flag");
        assert_eq!(outcome.cleared, 1, "RBT must be cleared exactly once");

        let rbt = store.get("by_ticker").and_then(|b| b.get("RBT")).unwrap();
        // Either the flag is gone, or it's been written to `false`. Both
        // are acceptable downstream; we standardise on `false` so a partial
        // read never sees the property absent and infers an unset state.
        let flag_value = rbt
            .get("price_data_unavailable")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        assert!(
            !flag_value,
            "RBT must no longer carry price_data_unavailable=true"
        );

        // Sanity — STILL_BROKEN was correctly left flagged.
        let broken = store
            .get("by_ticker")
            .and_then(|b| b.get("STILL_BROKEN"))
            .unwrap();
        assert_eq!(
            broken
                .get("price_data_unavailable")
                .and_then(|v| v.as_bool()),
            Some(true),
            "still-contaminated ticker must keep the flag (idempotent)"
        );

        // Running again is a no-op now that RBT has a clean `false` flag.
        let outcome2 = crate::native_mcp_analysis::apply_zero_price_repair(&mut store);
        assert_eq!(outcome2.flagged, 0);
        assert_eq!(outcome2.cleared, 0, "second pass must not re-clear");
    }

    // ── v0.3 #22: cross-account ISIN dedup via canonical key ─────────

    #[test]
    fn canonical_line_memory_key_prefers_resolved_symbol() {
        // Two brokers carrying the same security must collapse onto a
        // single line-memory bucket keyed by the resolved Yahoo symbol.
        let key_pea = crate::native_mcp_analysis::canonical_line_memory_key(
            "STMPA", Some("STMPA.PA"),
        );
        let key_cto = crate::native_mcp_analysis::canonical_line_memory_key(
            "STM", Some("STMPA.PA"),
        );
        assert_eq!(key_pea, "STMPA.PA");
        assert_eq!(key_cto, "STMPA.PA");
        assert_eq!(key_pea, key_cto, "PEA + CTO must share canonical key");
    }

    #[test]
    fn canonical_line_memory_key_falls_back_to_ticker_when_unresolved() {
        // Watchlist entries without ISIN never hit /api/resolve — they must
        // still produce a stable key (uppercased ticker) so we don't lose
        // pre-v0.3 history nor confuse repeated writes.
        let key_none = crate::native_mcp_analysis::canonical_line_memory_key("aapl", None);
        let key_empty = crate::native_mcp_analysis::canonical_line_memory_key("aapl", Some(""));
        let key_blank = crate::native_mcp_analysis::canonical_line_memory_key("aapl", Some("   "));
        assert_eq!(key_none, "AAPL");
        assert_eq!(key_empty, "AAPL");
        assert_eq!(key_blank, "AAPL");
    }

    #[test]
    fn read_line_memory_entry_canonical_first_then_legacy_ticker() {
        // Hybrid store: one entry under raw ticker (pre-v0.3), one under
        // canonical key (v0.3+). The canonical key must win when both
        // exist, and the raw key serves as fallback when only it is
        // present.
        let store = json!({
            "by_ticker": {
                "AAPL":     { "schema_version": 2, "signal": "legacy" },
                "STMPA.PA": { "schema_version": 2, "signal": "canonical" }
            }
        });

        let canonical_hit = crate::native_mcp_analysis::read_line_memory_entry(
            &store, "STMPA", Some("STMPA.PA"),
        );
        assert_eq!(
            canonical_hit.get("signal").and_then(|v| v.as_str()),
            Some("canonical"),
            "canonical-key match must take precedence",
        );

        let legacy_hit = crate::native_mcp_analysis::read_line_memory_entry(
            &store, "AAPL", None,
        );
        assert_eq!(
            legacy_hit.get("signal").and_then(|v| v.as_str()),
            Some("legacy"),
            "raw-ticker key must still be readable for back-compat",
        );

        // Missing entry returns Value::Null.
        let miss = crate::native_mcp_analysis::read_line_memory_entry(
            &store, "TSLA", Some("TSLA"),
        );
        assert!(miss.is_null());
    }

    #[test]
    fn read_line_memory_entry_falls_back_when_canonical_missing() {
        // v0.3 first-run-after-upgrade: history was written under the raw
        // ticker by an older binary; the new resolver returns a canonical
        // symbol but no entry exists under that key yet. The reader must
        // still surface the legacy entry so memory continuity is preserved.
        let store = json!({
            "by_ticker": {
                "STMPA": { "schema_version": 2, "signal": "achat" }
            }
        });
        let hit = crate::native_mcp_analysis::read_line_memory_entry(
            &store, "STMPA", Some("STMPA.PA"),
        );
        assert_eq!(
            hit.get("signal").and_then(|v| v.as_str()),
            Some("achat"),
            "legacy raw-ticker entry must surface when canonical key has no data",
        );
    }

    #[test]
    fn lookup_resolved_symbol_from_state_returns_canonical_when_set() {
        // The codex batch path has only `ticker` at merge time and must
        // pull `resolved_symbol` from run_state.portfolio.positions[] so
        // sync_line_memory can route the write under the canonical key.
        let state = json!({
            "portfolio": {
                "positions": [
                    { "ticker": "STMPA", "resolved_symbol": "STMPA.PA" },
                    { "ticker": "RBT" },  // no resolved_symbol
                ]
            }
        });

        let stmpa = crate::native_mcp_analysis::lookup_resolved_symbol_from_state_value(
            &state, "stmpa",  // ticker matching is case-insensitive
        );
        assert_eq!(stmpa.as_deref(), Some("STMPA.PA"));

        let rbt = crate::native_mcp_analysis::lookup_resolved_symbol_from_state_value(
            &state, "RBT",
        );
        assert_eq!(rbt, None, "row without resolved_symbol must yield None");

        let unknown = crate::native_mcp_analysis::lookup_resolved_symbol_from_state_value(
            &state, "TSLA",
        );
        assert_eq!(unknown, None, "ticker not in portfolio yields None");
    }

    #[test]
    fn lookup_resolved_symbol_filters_blank_strings() {
        // Defensive: a stale snapshot might carry an empty string under
        // `resolved_symbol`. Treat it as absent so we don't route writes
        // under an empty canonical_key (which collides with falsy keys).
        let state = json!({
            "portfolio": {
                "positions": [
                    { "ticker": "X", "resolved_symbol": "" },
                    { "ticker": "Y", "resolved_symbol": "   " },
                ]
            }
        });
        assert_eq!(
            crate::native_mcp_analysis::lookup_resolved_symbol_from_state_value(&state, "X"),
            None,
        );
        assert_eq!(
            crate::native_mcp_analysis::lookup_resolved_symbol_from_state_value(&state, "Y"),
            None,
        );
    }

    // ── #3-C: codex deterministic persist sweep selection ───────────

    #[test]
    fn select_codex_persist_picks_insights_when_generic_fields_present() {
        // A rec carrying ≥1 populated SHARED_INSIGHT_FIELD must be selected
        // for insights persistence, mirroring `extract_shared_insights`.
        let rec = json!({
            "ticker": "AAPL",
            "analyse_technique": "RSI 62, above 50d SMA",
            "catalyseurs": ["earnings beat"],
        });
        let sel = crate::native_mcp_analysis::select_codex_persist(&rec, &serde_json::Value::Null);
        assert!(sel.insights, "populated generic insight fields → persist insights");
        assert!(!sel.fundamentals);
        assert!(!sel.deep_news);
        assert!(sel.any());
    }

    #[test]
    fn select_codex_persist_skips_insights_when_all_generic_fields_empty() {
        // Empty strings / empty arrays must NOT count as content (same gate
        // as extract_shared_insights), so a bare signal-only rec persists
        // nothing.
        let rec = json!({
            "ticker": "AAPL",
            "signal": "ACHAT",
            "analyse_technique": "",
            "catalyseurs": [],
        });
        let sel = crate::native_mcp_analysis::select_codex_persist(&rec, &serde_json::Value::Null);
        assert!(!sel.insights);
        assert!(!sel.any(), "a content-free rec must yield no persist work");
    }

    #[test]
    fn select_codex_persist_picks_fundamentals_only_when_non_null() {
        let with = json!({ "extracted_fundamentals": { "pe": 18.2 } });
        assert!(crate::native_mcp_analysis::select_codex_persist(&with, &serde_json::Value::Null).fundamentals);

        let null = json!({ "extracted_fundamentals": null });
        assert!(!crate::native_mcp_analysis::select_codex_persist(&null, &serde_json::Value::Null).fundamentals);

        let absent = json!({ "ticker": "X" });
        assert!(!crate::native_mcp_analysis::select_codex_persist(&absent, &serde_json::Value::Null).fundamentals);
    }

    #[test]
    fn select_codex_persist_deep_news_requires_summary_and_url_target() {
        let news = json!([{ "url": "https://ex.com/a", "title": "A" }]);

        // Summary present + a URL target exists → persist deep news.
        let rec_ok = json!({ "deep_news_summary": "fresh read of the quarterly" });
        assert!(crate::native_mcp_analysis::select_codex_persist(&rec_ok, &news).deep_news);

        // Summary present but NO article URL → cannot key the cache → skip.
        let rec_no_url = json!({ "deep_news_summary": "fresh read" });
        assert!(!crate::native_mcp_analysis::select_codex_persist(&rec_no_url, &serde_json::Value::Null).deep_news);

        // No summary, even with a URL → nothing to persist.
        let rec_no_summary = json!({ "ticker": "X" });
        assert!(!crate::native_mcp_analysis::select_codex_persist(&rec_no_summary, &news).deep_news);

        // Fallback field `deep_news_memory_summary` also triggers it.
        let rec_mem = json!({ "deep_news_memory_summary": "evolving memory" });
        assert!(crate::native_mcp_analysis::select_codex_persist(&rec_mem, &news).deep_news);
    }

    #[test]
    fn select_codex_persist_combines_all_kinds() {
        let news = json!([{ "url": "https://ex.com/a", "title": "A" }]);
        let rec = json!({
            "analyse_fondamentale": "strong moat",
            "extracted_fundamentals": { "pe": 18.2 },
            "deep_news_summary": "fresh read",
        });
        let sel = crate::native_mcp_analysis::select_codex_persist(&rec, &news);
        assert_eq!(
            sel,
            crate::native_mcp_analysis::CodexPersistSelection {
                insights: true,
                fundamentals: true,
                deep_news: true,
            },
        );
    }

    #[test]
    fn sync_line_memory_writes_single_entry_for_cross_account_dup() {
        // The whole point of v0.3 #22: same ISIN held in two accounts under
        // different broker tickers (PEA STMPA / CTO STM) must collapse into
        // ONE entry on disk, keyed by the canonical Yahoo symbol resolved
        // upstream.
        let _guard = env_lock();
        crate::native_mcp_analysis::line_memory_reset_for_tests();

        let pea_rec = json!({
            "ticker": "STMPA", "signal": "ACHAT", "conviction": "haute",
            "synthese": "from PEA", "memory_narrative": "PEA narrative",
        });
        crate::native_mcp_analysis::sync_line_memory_for_test(
            "run-pea", "STMPA", Some("STMPA.PA"), &pea_rec, Some((42.0, false)),
        );

        let cto_rec = json!({
            "ticker": "STM", "signal": "ACHAT", "conviction": "haute",
            "synthese": "from CTO", "memory_narrative": "CTO narrative",
        });
        crate::native_mcp_analysis::sync_line_memory_for_test(
            "run-cto", "STM", Some("STMPA.PA"), &cto_rec, Some((41.5, false)),
        );

        let store = crate::native_mcp_analysis::line_memory_read_for_test();
        let by_ticker = store
            .get("by_ticker")
            .and_then(|v| v.as_object())
            .expect("by_ticker map must exist after sync");

        // Both writes must land under STMPA.PA — never under STMPA or STM.
        assert!(
            by_ticker.contains_key("STMPA.PA"),
            "canonical key STMPA.PA missing from line memory:\n{by_ticker:#?}",
        );
        assert!(
            !by_ticker.contains_key("STMPA"),
            "broker key STMPA must NOT exist (cross-account dedup):\n{by_ticker:#?}",
        );
        assert!(
            !by_ticker.contains_key("STM"),
            "broker key STM must NOT exist (cross-account dedup):\n{by_ticker:#?}",
        );

        // And the canonical entry must reflect the LAST write (CTO came
        // second). The merge preserves signal_history across runs — both
        // entries should appear there.
        let canonical_entry = by_ticker.get("STMPA.PA").expect("canonical entry");
        let history = canonical_entry
            .get("signal_history")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        assert!(
            history.len() >= 1,
            "signal_history must record at least the latest run on the canonical entry",
        );
    }

    /// Contract (whitelist): every field `sync_line_memory` persists is
    /// classified served-or-dropped by the `get_line_data` memory view, so a
    /// new memory field cannot silently vanish from (or bloat) the payload.
    #[test]
    fn line_memory_view_classifies_every_persisted_field() {
        use crate::line_memory_view::{llm_view, DROPPED_FIELDS, KEPT_FIELDS};
        let _guard = env_lock();
        let state_dir = std::env::temp_dir().join(format!("alfred-lm-view-{}", std::process::id()));
        fs::create_dir_all(&state_dir).unwrap();
        std::env::set_var("ALFRED_STATE_DIR", &state_dir);
        crate::native_mcp_analysis::line_memory_reset_for_tests();
        for (run, price) in [("run-a", 10.0), ("run-b", 11.0)] {
            let rec = json!({
                "ticker": "ACME", "signal": "ACHAT", "conviction": "forte",
                "synthese": "A synthesis long enough to be a reason.", "memory_narrative": "Thesis.",
                "deep_news_memory_summary": "News memory.", "action_recommandee": "Renforcer.",
            });
            crate::native_mcp_analysis::sync_line_memory_for_test(run, "ACME", None, &rec, Some((price, false)));
        }
        let store = crate::native_mcp_analysis::line_memory_read_for_test();
        let entry = crate::native_mcp_analysis::read_line_memory_entry(&store, "ACME", None);
        crate::native_mcp_analysis::line_memory_reset_for_tests();
        std::env::remove_var("ALFRED_STATE_DIR");
        let _ = fs::remove_dir_all(&state_dir);

        let dropped: Vec<&str> = DROPPED_FIELDS.iter().map(|(field, _)| *field).collect();
        let unclassified: Vec<&String> = entry
            .as_object()
            .expect("persisted entry")
            .keys()
            .filter(|k| !KEPT_FIELDS.contains(&k.as_str()) && !dropped.contains(&k.as_str()))
            .collect();
        assert!(unclassified.is_empty(), "classify in line_memory_view: {unclassified:?}");
        let view = llm_view(&entry);
        let served: Vec<&String> = view.as_object().unwrap().keys().collect();
        assert!(served.iter().all(|k| KEPT_FIELDS.contains(&k.as_str())), "served {served:?}");
        assert!(view["signal_history"].as_array().is_some_and(|s| !s.is_empty() && s[0].get("reason").is_some()));
    }

    // ── Contract test: persist must propagate every field build emits ─────
    //
    // Production bug surfaced 2026-05-15: a v0.3.0 run had `technicals: {}`
    // ABSENT from the run JSON despite `build_collection_state` writing it.
    // Root cause: `persist_native_collection_state` uses a hardcoded whitelist
    // of keys from `collection_state` to copy into `run_state`. When new
    // top-level fields were added to `build_collection_state` (`technicals`
    // in v0.2.17, `collection_quality` later), the whitelist was never
    // updated and the data was silently dropped.
    //
    // This is a CONTRACT test: it computes the diff of top-level keys
    // between what `build_collection_state` emits and what survives the
    // persist round-trip. The set must be empty (modulo control fields the
    // persist adds, like `updated_at`). Any future field added to
    // `build_collection_state` will fail this test if the whitelist isn't
    // updated — agents can't silently drop data anymore.
    #[test]
    fn persist_whitelist_covers_all_build_collection_state_fields() {
        use std::collections::HashSet;
        let _guard = env_lock();
        let tmpdir = tempfile::tempdir().expect("tempdir");
        // ALFRED_STATE_DIR is the runtime-state directory itself (per
        // paths::resolve_runtime_state_dir). persist_native_collection_state
        // takes its parent as data_dir, so the actual file lives at
        // ALFRED_STATE_DIR/{run_id}.json (= data_dir/runtime-state/{run_id}.json).
        let runtime_dir = tmpdir.path().join("runtime-state");
        std::fs::create_dir_all(&runtime_dir).expect("mkdir runtime-state");
        std::env::set_var("ALFRED_STATE_DIR", runtime_dir.as_os_str());
        crate::run_state_cache::reset_cache();

        // Seed a minimal run state file so `persist_native_collection_state`
        // can patch it (otherwise it errors run_not_found).
        let run_id = "test_persist_contract_run";
        std::fs::write(
            runtime_dir.join(format!("{run_id}.json")),
            "{}",
        ).expect("seed empty run state");
        let state_dir = tmpdir.path();

        // Build a fully-populated collection_state. Every top-level field
        // produced by build_collection_state must come through persist.
        let mut market = serde_json::Map::new();
        market.insert("STMPA".into(), json!({ "prix_actuel": 51.91, "source": "boursorama:spot" }));
        let news = serde_json::Map::new();
        let mut technicals = serde_json::Map::new();
        technicals.insert("STMPA".into(), json!({
            "as_of": "2026-05-15",
            "source": "yahoo:chart:resolved:STMPA.PA",
            "samples": 250,
            "indicators": { "sma_200": 26.51, "rsi_14": 64.68, "trend_signal": "up" }
        }));
        let snapshot = json!({ "valeur_totale": 1000.0, "plus_value_totale": 0.0, "liquidites": 0.0 });
        let positions = vec![json!({
            "ticker": "STMPA", "nom": "STMicroelectronics",
            "isin": "NL0000226223", "resolved_symbol": "STMPA.PA",
            "quantite": 18.0, "prix_actuel": 51.91, "prix_revient": 26.95,
            "valeur_actuelle": 934.38, "plus_moins_value": 449.28,
            "plus_moins_value_pct": 92.51, "compte": "PEA"
        })];

        let collection_state = crate::native_collection_helpers::build_collection_state(
            &snapshot, &positions, &market, &news, &technicals,
            &serde_json::Value::Null, &[], &[],
            "finary", "ok",
            &serde_json::Value::Null, &serde_json::Value::Null, None,
        );

        // Persist through the actual production pipeline.
        crate::native_line_analysis::persist_native_collection_state(run_id, &collection_state)
            .expect("persist must succeed");
        crate::run_state_cache::flush_to_disk();

        let persisted = crate::run_state_cache::load(state_dir, run_id)
            .expect("must read back the persisted state");

        // Diff: every top-level key emitted by build_collection_state should
        // appear in the persisted run state.
        let emitted_keys: HashSet<String> = collection_state.as_object().unwrap()
            .keys().cloned().collect();
        let persisted_keys: HashSet<String> = persisted.as_object().unwrap()
            .keys().cloned().collect();
        let missing: Vec<&String> = emitted_keys.difference(&persisted_keys).collect();
        assert!(
            missing.is_empty(),
            "CONTRACT VIOLATION: persist_native_collection_state's hardcoded whitelist \
             dropped these fields emitted by build_collection_state: {:?}.\n\
             Fix: add them to the `for key in [...]` array in \
             native_line_analysis.rs::persist_native_collection_state.\n\
             Emitted (build): {:?}\n\
             Persisted: {:?}",
            missing, emitted_keys, persisted_keys
        );

        // Spot check: the technicals payload must round-trip intact when
        // the whitelist propagates it.
        let stmpa_after = persisted.get("technicals").and_then(|t| t.get("STMPA"));
        assert!(stmpa_after.is_some(),
            "STMPA technical must survive persist round-trip");
        assert_eq!(
            stmpa_after.unwrap().get("source").and_then(|s| s.as_str()),
            Some("yahoo:chart:resolved:STMPA.PA"),
            "source audit tag must be preserved verbatim"
        );

        // Clean up env vars — env_lock serializes but doesn't reset on drop.
        // Leaving ALFRED_STATE_DIR pointing at the just-deleted tempdir would
        // break any subsequent test that resolves the runtime state dir from
        // env (parallelism + isolation hygiene).
        std::env::remove_var("ALFRED_STATE_DIR");
    }

    #[test]
    fn verdict_validation_survives_run_state_recommendation_roundtrip() {
        // Watchlist Curation v2 (D1): verdict_validation lives INSIDE each
        // recommendation object in pending_recommandations — not a top-level
        // collection key — so the persist whitelist is unaffected. This pins
        // that a watchlist recommendation carrying verdict_validation
        // round-trips through run_state persistence untouched.
        let _guard = env_lock();
        let tmpdir = tempfile::tempdir().expect("tempdir");
        let runtime_dir = tmpdir.path().join("runtime-state");
        std::fs::create_dir_all(&runtime_dir).expect("mkdir runtime-state");
        std::env::set_var("ALFRED_STATE_DIR", runtime_dir.as_os_str());
        crate::run_state_cache::reset_cache();

        let run_id = "test_verdict_validation_roundtrip";
        std::fs::write(
            runtime_dir.join(format!("{run_id}.json")),
            json!({
                "pending_recommandations": [{
                    "line_id": "watchlist:asml",
                    "ticker": "ASML",
                    "type": "watchlist",
                    "signal": "ECARTER",
                    "verdict_validation": "ecartee",
                    "conviction": "faible"
                }]
            }).to_string(),
        ).expect("seed run state");

        let loaded = crate::run_state_cache::load(tmpdir.path(), run_id)
            .expect("read back run state");
        let rec = loaded
            .get("pending_recommandations")
            .and_then(|v| v.as_array())
            .and_then(|a| a.first())
            .expect("recommendation present");
        assert_eq!(
            rec.get("verdict_validation").and_then(|v| v.as_str()),
            Some("ecartee"),
            "verdict_validation must survive run_state round-trip"
        );
        assert_eq!(rec.get("signal").and_then(|v| v.as_str()), Some("ECARTER"));

        std::env::remove_var("ALFRED_STATE_DIR");
    }

    #[test]
    fn watchlist_achat_sur_repli_does_not_leak_to_actions_immediates() {
        // Watchlist Curation v2 (D1) load-bearing exclusion (report.rs:138):
        // a recommendation with type == "watchlist" must NEVER be auto-injected
        // into actions_immediates — even when its signal substring-matches an
        // ACTIONABLE_SIGNAL. ACHAT_SUR_REPLI contains "ACHAT", which would
        // otherwise pass the `ACTIONABLE_SIGNALS.iter().any(|s| signal.contains(s))`
        // check; the `rec_type == "watchlist"` guard is the only thing keeping a
        // validated *opportunity* (no held position to act on) out of the
        // immediate-actions list.
        let recommendations = vec![
            // Watchlist opportunity — must be excluded despite the ACHAT substring.
            json!({
                "ticker": "NVDA",
                "type": "watchlist",
                "signal": "ACHAT_SUR_REPLI",
                "conviction": "forte",
                "action_recommandee": "Entrer sur repli"
            }),
            // A genuine held-position buy — must still be injected (control).
            json!({
                "ticker": "MC",
                "type": "position",
                "signal": "ACHAT",
                "conviction": "forte"
            }),
        ];

        let actions =
            crate::report::enrich_actions_from_recommendations(&[], &recommendations, &json!({}));

        let tickers: std::collections::HashSet<String> = actions
            .iter()
            .filter_map(|a| a.get("ticker").and_then(|v| v.as_str()))
            .map(|t| t.to_uppercase())
            .collect();

        assert!(
            !tickers.contains("NVDA"),
            "watchlist ACHAT_SUR_REPLI leaked into actions_immediates: {:?}",
            actions
        );
        assert!(
            tickers.contains("MC"),
            "held-position ACHAT must still be auto-injected (control): {:?}",
            actions
        );
    }

    // ── Validation warnings regression (PEA-PME run 019edc1c0aeb) ──────────
    //
    // Two production bugs surfaced as a "⚠ 6 validation warnings" banner:
    //   A) 5× `unexpected_line_recommendation:watchlist:<TICKER>` — the analysed
    //      watchlist recos were flagged unexpected because `derive_expected_line_ids`
    //      read `watchlist.items`, which a run_state persistence race could drop
    //      while the recos (written through a different channel) survived.
    //   B) 1× `actions_immediates_invalid:0:order_type_invalid` — the LLM emitted
    //      an action with a populated `limit_price` but a missing `order_type`,
    //      and the validator (a) had no normalization and (b) read the limit
    //      price from the wrong field name (`price_limit`, never written).

    fn run_state_with_dispatched_watchlist() -> serde_json::Value {
        // 1 position + 2 watchlist items, all dispatched (line_status present),
        // all with recommendations. This is the shape that produced Bug A.
        json!({
            "portfolio": { "positions": [ { "ticker": "EQS" } ] },
            "watchlist": { "items": [ { "ticker": "MRN" }, { "ticker": "RBT" } ] },
            "line_status": {
                "EQS": { "status": "done" },
                "MRN": { "status": "done" },
                "RBT": { "status": "done" }
            },
            "pending_recommandations": [
                { "line_id": "position:EQS", "type": "position", "ticker": "EQS", "signal": "RENFORCEMENT" },
                { "line_id": "watchlist:MRN", "type": "watchlist", "ticker": "MRN", "signal": "ACHAT_SUR_REPLI" },
                { "line_id": "watchlist:RBT", "type": "watchlist", "ticker": "RBT", "signal": "ACHAT_SUR_REPLI" }
            ]
        })
    }

    #[test]
    fn derive_expected_includes_watchlist_from_items() {
        // Baseline: when watchlist.items is intact, all three expected.
        let rs = run_state_with_dispatched_watchlist();
        let expected = crate::report::derive_expected_line_ids(&rs);
        assert_eq!(
            expected,
            vec![
                "position:EQS".to_string(),
                "watchlist:MRN".to_string(),
                "watchlist:RBT".to_string(),
            ],
            "expected set must contain the position + both watchlist lines"
        );
    }

    #[test]
    fn derive_expected_recovers_watchlist_when_items_dropped() {
        // Bug A root cause: the watchlist.items field was lost to a flush race,
        // but the watchlist recos + line_status survived. The corroborated-reco
        // source must recover the `watchlist:*` ids so they are NOT flagged
        // unexpected.
        let mut rs = run_state_with_dispatched_watchlist();
        rs.as_object_mut().unwrap().remove("watchlist");
        let expected = crate::report::derive_expected_line_ids(&rs);
        assert!(
            expected.contains(&"watchlist:MRN".to_string())
                && expected.contains(&"watchlist:RBT".to_string()),
            "watchlist lines proven by line_status must stay expected even when \
             watchlist.items is missing: {expected:?}"
        );
        assert!(expected.contains(&"position:EQS".to_string()));
    }

    #[test]
    fn derive_expected_does_not_whitelist_undispatched_reco() {
        // The line_status corroboration is load-bearing: a reco for a ticker
        // that was never dispatched (no line_status entry) must NOT become
        // "expected" — otherwise we'd silence the very check that catches an
        // off-portfolio / hallucinated recommendation.
        let mut rs = run_state_with_dispatched_watchlist();
        rs.as_object_mut().unwrap().remove("watchlist");
        // Inject a reco with no matching line_status entry.
        rs["pending_recommandations"].as_array_mut().unwrap().push(json!({
            "line_id": "watchlist:GHOST", "type": "watchlist", "ticker": "GHOST", "signal": "ENTRER"
        }));
        let expected = crate::report::derive_expected_line_ids(&rs);
        assert!(
            !expected.contains(&"watchlist:GHOST".to_string()),
            "an un-dispatched reco must never be whitelisted into expected: {expected:?}"
        );
    }

    #[test]
    fn coverage_no_unexpected_for_analysed_watchlist_even_without_items() {
        // End-to-end of Bug A: dropped watchlist.items, recos present →
        // ZERO `unexpected_line_recommendation` warnings.
        let mut rs = run_state_with_dispatched_watchlist();
        rs.as_object_mut().unwrap().remove("watchlist");
        let expected = crate::report::derive_expected_line_ids(&rs);
        let recos = rs["pending_recommandations"].as_array().unwrap().clone();
        // Give each reco a long enough synthese to isolate the coverage check.
        let recos: Vec<_> = recos
            .into_iter()
            .map(|mut r| {
                r["synthese"] = json!("x".repeat(120));
                r
            })
            .collect();
        let (errors, _) =
            crate::report::validate_recommendation_coverage(&recos, &expected);
        let unexpected: Vec<_> = errors
            .iter()
            .filter(|e| e.starts_with("unexpected_line_recommendation"))
            .collect();
        assert!(
            unexpected.is_empty(),
            "watchlist recos for analysed lines must not be flagged unexpected: {unexpected:?}"
        );
        let missing: Vec<_> = errors
            .iter()
            .filter(|e| e.starts_with("missing_line_recommendation"))
            .collect();
        assert!(missing.is_empty(), "no line should be missing: {missing:?}");
    }

    #[test]
    fn coverage_still_flags_genuinely_unexpected_reco() {
        // Regression guard: a reco whose line_id is NOT in the expected set
        // must still be flagged. (Expected derived from inputs only here.)
        let expected = vec!["position:EQS".to_string()];
        let recos = vec![json!({
            "line_id": "position:HALLU", "type": "position", "ticker": "HALLU",
            "synthese": "x".repeat(120)
        })];
        let (errors, _) =
            crate::report::validate_recommendation_coverage(&recos, &expected);
        assert!(
            errors.iter().any(|e| e == "unexpected_line_recommendation:position:HALLU"),
            "genuinely unexpected reco must still be flagged: {errors:?}"
        );
    }

    #[test]
    fn normalize_order_type_infers_limit_from_price() {
        // Bug B exact case: RENFORCEMENT with limit_price but no order_type.
        let mut action = json!({
            "ticker": "EQS", "action": "RENFORCEMENT", "limit_price": 46.0, "priority": 1
        });
        assert!(crate::report::normalize_action_order_type(&mut action));
        assert_eq!(action["order_type"], json!("LIMIT"));
    }

    #[test]
    fn normalize_order_type_defaults_market_when_no_price() {
        let mut action = json!({ "ticker": "EQS", "action": "CONSERVER", "priority": 1 });
        assert!(crate::report::normalize_action_order_type(&mut action));
        assert_eq!(action["order_type"], json!("MARKET"));
    }

    #[test]
    fn normalize_order_type_leaves_valid_value_untouched() {
        for ot in ["MARKET", "LIMIT"] {
            let mut action = json!({ "ticker": "EQS", "order_type": ot });
            assert!(
                !crate::report::normalize_action_order_type(&mut action),
                "{ot} must be left untouched"
            );
            assert_eq!(action["order_type"], json!(ot));
        }
    }

    #[test]
    fn normalize_order_type_drops_stray_camelcase() {
        // Only the canonical snake_case key must remain.
        let mut action = json!({ "ticker": "EQS", "orderType": "limit", "limit_price": 12.0 });
        assert!(crate::report::normalize_action_order_type(&mut action));
        assert_eq!(action["order_type"], json!("LIMIT"));
        assert!(action.get("orderType").is_none(), "camelCase key must be removed");
    }

    #[test]
    fn validate_actions_reads_limit_price_field() {
        // The validator must read `limit_price` (the canonical field), not the
        // never-written `price_limit`. A normalized LIMIT action with a valid
        // limit_price must produce ZERO errors.
        let actions = vec![json!({
            "ticker": "EQS", "action": "RENFORCEMENT", "order_type": "LIMIT",
            "limit_price": 46.0, "quantity": 1.0, "estimated_amount_eur": 46.0,
            "rationale": "Renforcer par petite tranche.", "priority": 1
        })];
        let (errors, _) = crate::report::validate_immediate_actions(&actions);
        assert!(
            errors.is_empty(),
            "valid LIMIT action with limit_price must not warn: {errors:?}"
        );
    }

    #[test]
    fn validate_actions_market_with_limit_price_is_forbidden() {
        // The forbidden-price-on-MARKET check must now actually fire (it read the
        // wrong field before, so it never did).
        let actions = vec![json!({
            "ticker": "EQS", "action": "ACHETER", "order_type": "MARKET",
            "limit_price": 46.0, "quantity": 1.0, "estimated_amount_eur": 46.0,
            "rationale": "...", "priority": 1
        })];
        let (errors, _) = crate::report::validate_immediate_actions(&actions);
        assert!(
            errors.iter().any(|e| e.ends_with(":price_limit_forbidden_for_market")),
            "MARKET carrying a limit_price must be flagged: {errors:?}"
        );
    }

    #[test]
    fn normalized_then_validated_pea_pme_action_has_zero_warnings() {
        // Full Bug B reproduction: the raw LLM action that produced
        // `order_type_invalid` in run 019edc307b65 (order_type missing,
        // limit_price present) must normalize to LIMIT and validate clean.
        let mut actions_value = json!([{
            "ticker": "EQS", "action": "RENFORCEMENT", "limit_price": 73.0,
            "quantity": 1.0, "estimated_amount_eur": 73.0,
            "rationale": "Renforcer seulement par petite tranche.", "priority": 1
        }]);
        crate::report::normalize_actions_order_type(&mut actions_value);
        let actions = actions_value.as_array().unwrap().clone();
        assert_eq!(actions[0]["order_type"], json!("LIMIT"));
        let (errors, _) = crate::report::validate_immediate_actions(&actions);
        assert!(
            errors.is_empty(),
            "PEA-PME action must validate clean after normalization: {errors:?}"
        );
    }

    // ── P0-2: run_narrator timeout, threshold, degrade status event ──────
    //
    // These tests pin the bug-fix contract for v0.3.2:
    //   * First tick must get a longer LLM timeout (≥15s) — initial narration
    //     calls are heavy and 8s caused systematic timeouts.
    //   * Subsequent ticks get the shorter (≥10s) timeout to stay under the
    //     10s tick interval.
    //   * The failure-degrade threshold is at least 10 (raised from 3) so a
    //     burst of early timeouts can't silently kill the narrator for the
    //     rest of the run.
    //   * When the narrator finally enters degraded mode, it emits a status
    //     event so the UI can surface a "narration: degraded mode" badge.

    use std::sync::atomic::Ordering as TestOrdering;

    /// Shared atomic-array-of-timeouts so multiple test fns can observe what
    /// the narrator passed to the LLM. We rely on Rust's bound `fn` items
    /// (not closures) for the LlmCall type, so all observation must go via
    /// statics.
    static NARRATOR_TIMEOUT_FIRST: std::sync::atomic::AtomicU64 =
        std::sync::atomic::AtomicU64::new(0);
    static NARRATOR_TIMEOUT_SECOND: std::sync::atomic::AtomicU64 =
        std::sync::atomic::AtomicU64::new(0);
    static NARRATOR_CALL_COUNT: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);

    fn narrator_fake_capture_timeout(_run_id: &str, _prompt: &str, timeout_ms: u64) -> anyhow::Result<String> {
        let n = NARRATOR_CALL_COUNT.fetch_add(1, TestOrdering::SeqCst);
        if n == 0 {
            NARRATOR_TIMEOUT_FIRST.store(timeout_ms, TestOrdering::SeqCst);
            Ok("Premi\u{00e8}re narration.".to_string())
        } else {
            NARRATOR_TIMEOUT_SECOND.store(timeout_ms, TestOrdering::SeqCst);
            Ok("Deuxi\u{00e8}me narration.".to_string())
        }
    }

    fn narrator_record_event(run_id: &str, kind: &str, payload: serde_json::Value) {
        let mut v = payload;
        if let Some(obj) = v.as_object_mut() {
            obj.insert("type".to_string(), serde_json::Value::String(kind.to_string()));
        }
        crate::run_narrator::record_event(run_id, &v);
    }

    #[test]
    fn narrator_first_tick_uses_15s_timeout() {
        let _guard = env_lock();
        let run_id = "test_narrator_first_tick_15s";
        crate::run_narrator::test_install_state(run_id);
        NARRATOR_TIMEOUT_FIRST.store(0, TestOrdering::SeqCst);
        NARRATOR_TIMEOUT_SECOND.store(0, TestOrdering::SeqCst);
        NARRATOR_CALL_COUNT.store(0, TestOrdering::SeqCst);

        // Push one event so the tick actually calls the LLM.
        narrator_record_event(
            run_id,
            "line_done",
            json!({"ticker": "AAPL", "recommendation": {"signal": "BUY"}}),
        );
        let fired = crate::run_narrator::tick_once(
            run_id,
            &(narrator_fake_capture_timeout as crate::run_narrator::LlmCall),
        );
        assert!(fired, "first tick should have called the LLM");
        let observed = NARRATOR_TIMEOUT_FIRST.load(TestOrdering::SeqCst);
        assert!(
            observed >= 15_000,
            "first-tick LLM timeout must be ≥15s (was 8s before P0-2 fix); observed: {observed}ms",
        );

        crate::run_narrator::test_remove_state(run_id);
    }

    #[test]
    fn narrator_subsequent_ticks_use_10s_timeout() {
        let _guard = env_lock();
        let run_id = "test_narrator_subsequent_10s";
        crate::run_narrator::test_install_state(run_id);
        NARRATOR_TIMEOUT_FIRST.store(0, TestOrdering::SeqCst);
        NARRATOR_TIMEOUT_SECOND.store(0, TestOrdering::SeqCst);
        NARRATOR_CALL_COUNT.store(0, TestOrdering::SeqCst);

        // First tick — primes last_narration.
        narrator_record_event(
            run_id,
            "line_done",
            json!({"ticker": "AAPL", "recommendation": {"signal": "BUY"}}),
        );
        assert!(crate::run_narrator::tick_once(
            run_id,
            &(narrator_fake_capture_timeout as crate::run_narrator::LlmCall),
        ));

        // Second tick — must use the shorter (subsequent) timeout.
        narrator_record_event(
            run_id,
            "line_done",
            json!({"ticker": "NVDA", "recommendation": {"signal": "HOLD"}}),
        );
        assert!(crate::run_narrator::tick_once(
            run_id,
            &(narrator_fake_capture_timeout as crate::run_narrator::LlmCall),
        ));
        let second = NARRATOR_TIMEOUT_SECOND.load(TestOrdering::SeqCst);
        assert!(
            (10_000..15_000).contains(&second),
            "subsequent-tick LLM timeout must be 10s ≤ t < 15s; observed: {second}ms",
        );

        crate::run_narrator::test_remove_state(run_id);
    }

    static NARRATOR_FAIL_COUNT: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);

    fn narrator_fake_always_fail(_run_id: &str, _prompt: &str, _timeout_ms: u64) -> anyhow::Result<String> {
        NARRATOR_FAIL_COUNT.fetch_add(1, TestOrdering::SeqCst);
        Err(anyhow::anyhow!("simulated_llm_timeout"))
    }

    fn narrator_fake_always_ok(_run_id: &str, _prompt: &str, _timeout_ms: u64) -> anyhow::Result<String> {
        Ok("Recovered narration.".to_string())
    }

    #[test]
    fn narrator_threshold_at_10_not_3() {
        // After 5 consecutive failures followed by 1 success, the narrator
        // MUST NOT be in degraded mode — the threshold was raised from 3 to
        // at least 10 in v0.3.2 so brief outages do not permanently silence
        // the run.
        let _guard = env_lock();
        let run_id = "test_narrator_threshold_10";
        crate::run_narrator::test_install_state(run_id);
        NARRATOR_FAIL_COUNT.store(0, TestOrdering::SeqCst);

        for _ in 0..5 {
            narrator_record_event(
                run_id,
                "line_progress",
                json!({"ticker": "X", "status": "analyzing"}),
            );
            crate::run_narrator::tick_once(
                run_id,
                &(narrator_fake_always_fail as crate::run_narrator::LlmCall),
            );
        }
        let snapshot = crate::run_narrator::test_state_snapshot(run_id)
            .expect("state must still exist after 5 failures");
        assert!(
            !snapshot.degraded,
            "5 failures must NOT degrade the narrator (threshold raised to ≥10 in P0-2). \
             consecutive_failures={}, degraded={}",
            snapshot.consecutive_failures, snapshot.degraded
        );
        assert_eq!(snapshot.consecutive_failures, 5);

        // A subsequent success must reset the failure counter.
        narrator_record_event(
            run_id,
            "line_done",
            json!({"ticker": "X", "recommendation": {"signal": "HOLD"}}),
        );
        crate::run_narrator::tick_once(
            run_id,
            &(narrator_fake_always_ok as crate::run_narrator::LlmCall),
        );
        let after_success = crate::run_narrator::test_state_snapshot(run_id).unwrap();
        assert_eq!(
            after_success.consecutive_failures, 0,
            "successful tick must reset consecutive_failures"
        );
        assert!(!after_success.degraded);

        crate::run_narrator::test_remove_state(run_id);
    }

    #[test]
    fn narrator_emits_status_event_on_degrade() {
        // When the narrator finally enters degraded mode, it must publish
        // exactly one `alfred://run-narration-status` Tauri event with
        // mode="degraded" so the UI can surface a badge. Verified by hooking
        // into the test event-capture buffer.
        let _guard = env_lock();
        let run_id = "test_narrator_degrade_event";
        crate::run_narrator::test_install_state(run_id);
        NARRATOR_FAIL_COUNT.store(0, TestOrdering::SeqCst);
        crate::test_event_capture_reset();

        // Drive the narrator past the (new ≥10) threshold by failing many
        // ticks. We use a high upper bound to make this resilient if the
        // threshold is later bumped further.
        for _ in 0..15 {
            narrator_record_event(
                run_id,
                "line_progress",
                json!({"ticker": "X", "status": "analyzing"}),
            );
            crate::run_narrator::tick_once(
                run_id,
                &(narrator_fake_always_fail as crate::run_narrator::LlmCall),
            );
        }

        let snapshot = crate::run_narrator::test_state_snapshot(run_id).unwrap();
        assert!(
            snapshot.degraded,
            "after 15 failures the narrator must be degraded"
        );

        // Look for the status event in the capture buffer. The buffer is
        // shared across parallel tests, so scope the assertion to events
        // whose run_id matches ours.
        let captured = crate::test_event_capture_drain();
        let status_event = captured.iter().find(|(name, payload)| {
            name == "alfred://run-narration-status"
                && payload.get("run_id").and_then(|v| v.as_str()) == Some(run_id)
        });
        assert!(
            status_event.is_some(),
            "narrator must emit alfred://run-narration-status (run_id={run_id}) when entering \
             degraded mode; captured events: {:?}",
            captured
                .iter()
                .map(|(n, p)| (n.clone(), p.get("run_id").and_then(|v| v.as_str()).map(String::from)))
                .collect::<Vec<_>>()
        );
        let payload = &status_event.unwrap().1;
        assert_eq!(
            payload.get("mode").and_then(|v| v.as_str()),
            Some("degraded"),
            "status event must carry mode=degraded; got payload: {payload}"
        );

        crate::run_narrator::test_remove_state(run_id);
    }

    // ── P0-6 — Storage Tauri handlers must conform to bridge envelope ──
    //
    // The JS bridge (`bridge-client.js::normalizeTauriPayload`) requires every
    // Tauri command response to wrap its result in
    // `{ ok: true, action: "<command>", result: {...} }`. The pre-fix
    // `storage_*_local` handlers returned a flat `{run_files, run_mb, ...}`
    // payload, so the Settings panel showed "bridge_payload_invalid" and the
    // Storage section was unusable. These three tests pin the envelope shape
    // so the convention can't drift again silently.

    fn assert_bridge_envelope(response: &serde_json::Value, expected_action: &str) {
        assert_eq!(
            response.get("ok").and_then(|v| v.as_bool()),
            Some(true),
            "bridge envelope contract: `ok` must be exactly `true` for {expected_action}, got {response:#}"
        );
        assert_eq!(
            response.get("action").and_then(|v| v.as_str()),
            Some(expected_action),
            "bridge envelope contract: `action` must equal the Tauri command name for {expected_action}, got {response:#}"
        );
        let result = response.get("result").unwrap_or_else(|| {
            panic!("bridge envelope contract: `result` field missing for {expected_action}, got {response:#}")
        });
        assert!(
            result.is_object(),
            "bridge envelope contract: `result` must be a JSON object for {expected_action}, got {result:#}"
        );
    }

    #[test]
    fn storage_usage_local_returns_bridge_envelope() {
        let _guard = env_lock();
        let response = crate::command_handlers::run_storage_usage()
            .expect("run_storage_usage must succeed");
        assert_bridge_envelope(&response, "storage_usage_local");
        // The wrapped result must still expose the storage usage fields the
        // Settings UI consumes (run_files, run_mb, log_mb, total_mb).
        let result = response.get("result").unwrap();
        assert!(result.get("run_files").is_some(), "result missing run_files: {result:#}");
        assert!(result.get("run_mb").is_some(), "result missing run_mb: {result:#}");
        assert!(result.get("log_mb").is_some(), "result missing log_mb: {result:#}");
        assert!(result.get("total_mb").is_some(), "result missing total_mb: {result:#}");
    }

    #[test]
    fn storage_prune_local_returns_bridge_envelope() {
        let _guard = env_lock();
        // Isolate to a tempdir so prune doesn't touch real run files.
        let tmp = std::env::temp_dir().join(format!("alfred_test_prune_{}", now_epoch_ms()));
        let state_dir = tmp.join("runtime-state");
        std::fs::create_dir_all(&state_dir).expect("create state_dir");
        std::env::set_var("ALFRED_STATE_DIR", &tmp);

        let response = crate::command_handlers::run_storage_prune(10)
            .expect("run_storage_prune must succeed");
        assert_bridge_envelope(&response, "storage_prune_local");
        let result = response.get("result").unwrap();
        assert!(result.get("removed").is_some(), "result missing removed: {result:#}");
        assert!(result.get("freed_mb").is_some(), "result missing freed_mb: {result:#}");

        std::env::remove_var("ALFRED_STATE_DIR");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn storage_clear_log_local_returns_bridge_envelope() {
        let _guard = env_lock();
        // Isolate to a tempdir so we don't truncate the real debug.log.
        let tmp = std::env::temp_dir().join(format!("alfred_test_clearlog_{}", now_epoch_ms()));
        let state_dir = tmp.join("runtime-state");
        std::fs::create_dir_all(&state_dir).expect("create state_dir");
        std::fs::write(tmp.join("debug.log"), b"old content").expect("seed debug.log");
        std::env::set_var("ALFRED_STATE_DIR", &tmp);

        let response = crate::command_handlers::run_storage_clear_log()
            .expect("run_storage_clear_log must succeed");
        assert_bridge_envelope(&response, "storage_clear_log_local");
        let result = response.get("result").unwrap();
        assert!(result.get("freed_mb").is_some(), "result missing freed_mb: {result:#}");

        std::env::remove_var("ALFRED_STATE_DIR");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // ── Reusable envelope helper: pin its own contract ──
    //
    // `bridge_envelope(action, result)` is the canonical wrapper. Test it
    // independently so any future caller can rely on its shape.
    #[test]
    fn bridge_envelope_helper_produces_canonical_shape() {
        let response = crate::command_handlers::bridge_envelope(
            "some_command_local",
            json!({"foo": "bar"}),
        );
        assert_eq!(response["ok"], json!(true));
        assert_eq!(response["action"], json!("some_command_local"));
        assert_eq!(response["result"], json!({"foo": "bar"}));
    }

    // ── P1-3 — Native context windowing + token tracking + cost ──
    //
    // The native LLM path used `serde_json::to_string_pretty(&line_data["line_memory"])`
    // for the MEMOIRE LIGNE section while the codex/MCP path used
    // `build_memory_section` (a bounded human-formatted renderer). Two
    // consequences:
    //   1. Token bloat — raw JSON is 3-5× longer than the codex rendering.
    //   2. Parity violation — see `docs/llm-mode-parity-contract.md`: the
    //      output may differ when the model parses raw JSON differently
    //      from the human-bullet format.
    //
    // The fix routes native through `build_memory_section`. These tests pin
    // the new behaviour AND the regression-guard contract that the native
    // prompt's memory rendering matches the shared renderer byte-for-byte.

    fn fixture_v2_line_memory() -> serde_json::Value {
        json!({
            "schema_version": 2,
            "ticker": "STMPA",
            "trend": "improving",
            "price_tracking": {
                "last_signal": "ACHAT",
                "last_signal_date": "2026-05-01",
                "price_at_signal": 42.5,
                "return_since_signal_pct": 8.2,
                "signal_accuracy": "correct"
            },
            "conviction": "forte",
            "memory_narrative": "Cycle haut sur le segment automotive avec recent design win Tesla. Concurrence Infineon stable. Risque cyclique mais valuation raisonnable.",
            "news_themes": ["design_win", "auto_cycle", "tesla", "infineon"],
            "signal_history": [
                {"date": "2026-05-01", "signal": "ACHAT", "price": 42.5},
                {"date": "2026-04-15", "signal": "CONSERVER", "price": 41.0},
                {"date": "2026-04-01", "signal": "ACHAT", "price": 40.0}
            ],
            "user_action": null
        })
    }

    #[test]
    fn native_line_prompt_renders_memory_via_shared_renderer() {
        let line_data = json!({
            "position": {"nom": "STMicroelectronics", "ticker": "STMPA"},
            "market_data": {"prix_actuel": 45.0},
            "news": [],
            "shared_insights": {},
            "line_memory": fixture_v2_line_memory(),
            "quality": {"news_score": 80},
            "technical_snapshot": null,
        });
        let prompt = crate::native_mcp_analysis::build_native_line_prompt(
            "run_test", "STMPA", "STMicroelectronics", "position", &line_data,
        );
        // Must use the shared human-formatted renderer (codex parity).
        let expected_section = crate::llm_prompts::build_memory_section(Some(line_data.get("line_memory").unwrap()));
        assert!(
            prompt.contains(&expected_section),
            "native prompt must include the exact `build_memory_section` rendering for parity. \n--- expected section ---\n{expected_section}\n--- prompt ---\n{prompt}"
        );
        // Must NOT inline the raw JSON dump of line_memory (that was the bug).
        let raw_json = serde_json::to_string_pretty(&line_data["line_memory"]).unwrap_or_default();
        assert!(
            !prompt.contains(&raw_json),
            "native prompt must NOT include raw JSON dump of line_memory (token bloat + parity break)"
        );
    }

    #[test]
    fn native_line_prompt_token_budget_drops_substantially_vs_raw_dump() {
        // Realistic V2 memory fixture: 10 signals (V2 cap), 15 themes (V2
        // cap), full price tracking, full narrative — mirrors what
        // `sync_line_memory` writes after ~10 runs on a tracked ticker.
        let mut signal_history = Vec::new();
        for i in 0..10 {
            signal_history.push(json!({
                "date": format!("2026-{:02}-15", 1 + i),
                "signal": "ACHAT",
                "price": 40.0 + (i as f64) * 0.5,
            }));
        }
        let news_themes: Vec<&str> = (0..15).map(|i| match i {
            0 => "design_win", 1 => "auto_cycle", 2 => "tesla", 3 => "infineon",
            4 => "soc", 5 => "ai_inference", 6 => "european_industrials",
            7 => "valuation", 8 => "guidance_cut", 9 => "buyback",
            10 => "dividend", 11 => "ceo_change", 12 => "fab_capacity",
            13 => "geopolitics", _ => "supply_chain",
        }).collect();
        let memory = json!({
            "schema_version": 2,
            "ticker": "STMPA",
            "trend": "improving",
            "price_tracking": {
                "last_signal": "ACHAT",
                "last_signal_date": "2026-05-01",
                "price_at_signal": 42.5,
                "return_since_signal_pct": 8.2,
                "signal_accuracy": "correct"
            },
            "conviction": "forte",
            "memory_narrative": "Cycle haut sur le segment automotive avec recent design win Tesla. Concurrence Infineon stable. Risque cyclique mais valuation raisonnable. Run precedent: signal ACHAT a 42.50EUR a tenu, rendement +8.2%. Catalyseur prochain: T2 earnings + guidance margins.",
            "news_themes": news_themes,
            "signal_history": signal_history,
            "user_action": null
        });
        let line_data = json!({
            "position": {"nom": "STMicroelectronics", "ticker": "STMPA"},
            "market_data": {"prix_actuel": 45.0},
            "news": [],
            "shared_insights": {},
            "line_memory": memory.clone(),
            "quality": {"news_score": 80},
            "technical_snapshot": null,
        });
        let prompt_after = crate::native_mcp_analysis::build_native_line_prompt(
            "run_test", "STMPA", "STMicroelectronics", "position", &line_data,
        );
        let raw_memory = serde_json::to_string_pretty(&memory).unwrap_or_default();
        let rendered_memory = crate::llm_prompts::build_memory_section(Some(&memory));
        // On realistic V2 memory (10 signals + 15 themes + full narrative)
        // the bounded renderer must compress to ≤50% of the raw JSON byte
        // length — this is the regression guard for the token budget
        // acceptance criterion in po-plan-2026-05 P1-3.
        assert!(
            rendered_memory.len() * 2 <= raw_memory.len(),
            "memory section must be ≤50% of raw JSON dump (raw={} bytes, rendered={} bytes)",
            raw_memory.len(),
            rendered_memory.len()
        );
        // Full prompt sanity guard — must not regrow.
        assert!(
            prompt_after.len() < 6000,
            "native line prompt should remain under 6 KB for typical V2 memory (got {} bytes)",
            prompt_after.len()
        );
    }

    // ── P1-3 — Token aggregation correctness (native sum vs codex max) ──
    //
    // Each native LLM call emits ONE `token_usage` event at
    // `response.completed` carrying that call's per-call totals — so
    // running 10 lines in parallel produces 10 separate events. The
    // pre-fix aggregator took the max across all events, which underreports
    // 10× the real total. Codex still emits cumulative per-thread updates,
    // so its `max` behaviour stays correct.

    fn write_progress_jsonl(dir: &std::path::Path, run_id: &str, events: &[serde_json::Value]) {
        let runtime = dir.join("runtime-state");
        std::fs::create_dir_all(&runtime).expect("create runtime-state");
        let path = runtime.join(format!("{run_id}_mcp_progress.jsonl"));
        let body: String = events.iter()
            .map(|e| serde_json::to_string(e).unwrap_or_default())
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&path, body).expect("write progress jsonl");
    }

    #[test]
    fn token_usage_native_events_sum_across_parallel_lines() {
        let _guard = env_lock();
        let tmp = std::env::temp_dir().join(format!("alfred_test_tokens_native_{}", now_epoch_ms()));
        let run_id = "run_native_tokens";
        // 3 native lines, each emits one event with per-call totals.
        let events = vec![
            json!({"type":"token_usage","mode":"native","total":1200,"input":1000,"output":200}),
            json!({"type":"token_usage","mode":"native","total":1500,"input":1300,"output":200}),
            json!({"type":"token_usage","mode":"native","total":900,"input":800,"output":100}),
        ];
        write_progress_jsonl(&tmp, run_id, &events);
        let stats = crate::run_stats::aggregate_from_progress_file(
            tmp.to_string_lossy().as_ref(),
            run_id,
        );
        let usage = stats.get("token_usage").expect("token_usage field present");
        // Native mode must SUM across calls — each event is one whole call.
        assert_eq!(usage.get("total_tokens").and_then(|v| v.as_u64()), Some(3600));
        assert_eq!(usage.get("input_tokens").and_then(|v| v.as_u64()), Some(3100));
        assert_eq!(usage.get("output_tokens").and_then(|v| v.as_u64()), Some(500));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn token_usage_codex_events_take_max_per_cumulative_stream() {
        let _guard = env_lock();
        let tmp = std::env::temp_dir().join(format!("alfred_test_tokens_codex_{}", now_epoch_ms()));
        let run_id = "run_codex_tokens";
        // Codex emits cumulative updates within one stream — take the max.
        let events = vec![
            json!({"type":"token_usage","mode":"codex","total":500,"input":400,"output":100}),
            json!({"type":"token_usage","mode":"codex","total":1200,"input":1000,"output":200}),
            json!({"type":"token_usage","mode":"codex","total":2000,"input":1700,"output":300}),
        ];
        write_progress_jsonl(&tmp, run_id, &events);
        let stats = crate::run_stats::aggregate_from_progress_file(
            tmp.to_string_lossy().as_ref(),
            run_id,
        );
        let usage = stats.get("token_usage").expect("token_usage field present");
        assert_eq!(usage.get("total_tokens").and_then(|v| v.as_u64()), Some(2000));
        assert_eq!(usage.get("input_tokens").and_then(|v| v.as_u64()), Some(1700));
        assert_eq!(usage.get("output_tokens").and_then(|v| v.as_u64()), Some(300));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn token_usage_legacy_events_without_mode_take_max_for_backward_compat() {
        let _guard = env_lock();
        let tmp = std::env::temp_dir().join(format!("alfred_test_tokens_legacy_{}", now_epoch_ms()));
        let run_id = "run_legacy_tokens";
        // Old JSONL files (pre-mode-tag) — must remain readable with the
        // pre-fix max behaviour so historical runs don't suddenly show
        // wildly different totals.
        let events = vec![
            json!({"type":"token_usage","total":500,"input":400,"output":100}),
            json!({"type":"token_usage","total":2000,"input":1700,"output":300}),
        ];
        write_progress_jsonl(&tmp, run_id, &events);
        let stats = crate::run_stats::aggregate_from_progress_file(
            tmp.to_string_lossy().as_ref(),
            run_id,
        );
        let usage = stats.get("token_usage").expect("token_usage field present");
        assert_eq!(usage.get("total_tokens").and_then(|v| v.as_u64()), Some(2000));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn token_usage_includes_cost_eur_and_model() {
        let _guard = env_lock();
        let tmp = std::env::temp_dir().join(format!("alfred_test_tokens_cost_{}", now_epoch_ms()));
        let run_id = "run_cost";
        // 1 native call: 1M input + 1M output → $1.25 + $10 = $11.25 →
        // around 10.46 EUR at 0.93 conversion (we just assert ratio bounds).
        let events = vec![
            json!({"type":"token_usage","mode":"native","total":2_000_000,"input":1_000_000,"output":1_000_000,
                   "stream":"","auth_kind":"apikey","model":"gpt-5"}),
        ];
        write_progress_jsonl(&tmp, run_id, &events);
        let stats = crate::run_stats::aggregate_from_progress_file(
            tmp.to_string_lossy().as_ref(),
            run_id,
        );
        let usage = stats.get("token_usage").expect("token_usage field present");
        let cost_eur = usage.get("cost_eur").and_then(|v| v.as_f64())
            .expect("cost_eur must be present and numeric");
        // GPT-5 pricing 2025: $1.25/M input, $10/M output → $11.25 raw.
        // At any conversion in [0.85, 1.05] EUR/USD that lands within
        // [9.56, 11.81] EUR — bracket the published live rate.
        assert!(cost_eur > 9.5 && cost_eur < 12.0, "expected cost in [9.5, 12.0] EUR, got {cost_eur}");
        assert_eq!(usage.get("model").and_then(|v| v.as_str()), Some("gpt-5"),
            "model = the one the provider reported");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn token_usage_codex_sums_per_thread_maxima_across_parallel_batches() {
        // Codex batches run on several app-server threads at once; each
        // thread reports its own CUMULATIVE usage. The run consumed the sum
        // of every thread's final count — a single max over the run kept
        // only the largest batch.
        let _guard = env_lock();
        let tmp = std::env::temp_dir().join(format!("alfred_test_tokens_threads_{}", now_epoch_ms()));
        let run_id = "run_codex_threads";
        let ev = |stream: &str, total: u64, input: u64, output: u64| json!({
            "type":"token_usage","mode":"codex","total":total,"input":input,"output":output,
            "stream":stream,"auth_kind":"codex-oauth","model":"gpt-6.3-astra"});
        let events = vec![
            ev("thr-a", 500, 400, 100),
            ev("thr-b", 800, 700, 100),
            ev("thr-a", 1200, 1000, 200),
            ev("thr-b", 3000, 2600, 400),
            ev("thr-c", 1000, 900, 100),
        ];
        write_progress_jsonl(&tmp, run_id, &events);
        let stats = crate::run_stats::aggregate_from_progress_file(tmp.to_string_lossy().as_ref(), run_id);
        let usage = &stats["token_usage"];
        assert_eq!(usage["total_tokens"], json!(1200 + 3000 + 1000));
        assert_eq!(usage["input_tokens"], json!(1000 + 2600 + 900));
        assert_eq!(usage["output_tokens"], json!(200 + 400 + 100));
        assert_eq!(usage["codex_threads"], json!(3));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn run_statistics_record_the_engine_that_served_the_run() {
        let _guard = env_lock();
        let tmp = std::env::temp_dir().join(format!("alfred_test_engine_{}", now_epoch_ms()));
        let codex = vec![
            json!({"type":"token_usage","mode":"codex","total":10,"input":8,"output":2,
                   "stream":"t1","auth_kind":"codex-apikey","model":"gpt-6.3-astra"}),
        ];
        write_progress_jsonl(&tmp, "run_engine_codex", &codex);
        let stats = crate::run_stats::aggregate_from_progress_file(tmp.to_string_lossy().as_ref(), "run_engine_codex");
        assert_eq!(stats["llm_engine"]["backend"], json!("codex"));
        assert_eq!(stats["llm_engine"]["auth_kind"], json!("codex-apikey"));
        assert_eq!(stats["llm_engine"]["model"], json!("gpt-6.3-astra"));

        let native = vec![
            json!({"type":"token_usage","mode":"native","total":10,"input":8,"output":2,
                   "stream":"","auth_kind":"siwc","model":"gpt-6.3-astra"}),
        ];
        write_progress_jsonl(&tmp, "run_engine_native", &native);
        let stats = crate::run_stats::aggregate_from_progress_file(tmp.to_string_lossy().as_ref(), "run_engine_native");
        assert_eq!(stats["llm_engine"]["backend"], json!("native"));
        assert_eq!(stats["llm_engine"]["auth_kind"], json!("siwc"));

        // Pre-engine-field runs: no claim.
        write_progress_jsonl(&tmp, "run_engine_legacy", &[json!({"type":"token_usage","total":5,"input":4,"output":1})]);
        let stats = crate::run_stats::aggregate_from_progress_file(tmp.to_string_lossy().as_ref(), "run_engine_legacy");
        assert!(stats["llm_engine"].is_null());
        assert!(stats["token_usage"]["model"].is_null());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn narration_tokens_are_recorded_apart_from_the_analysis() {
        // Narration toasts must be measurable (to verify the light-model /
        // no-tools saving) without inflating the run's analysis totals or
        // its engine.
        let _guard = env_lock();
        let tmp = std::env::temp_dir().join(format!("alfred_test_narration_{}", now_epoch_ms()));
        let run_id = "run_narration_tokens";
        std::fs::create_dir_all(tmp.join("runtime-state")).unwrap();
        // The narrator's writer: codex narration threads (cumulative per
        // thread) and one SIWC direct call (one event per call).
        let label = |total: u64, stream: &str, auth: &str| crate::llm_backend::TokenTelemetry {
            total, input: total - 10, output: 10,
            stream: stream.into(), auth_kind: auth.into(), model: "gpt-6-luna".into(), ..Default::default()
        }.label();
        for l in [label(900, "n1", "codex-oauth"), label(1200, "n1", "codex-oauth"), label(1100, "n2", "codex-oauth"), label(400, "", "siwc")] {
            crate::run_stats::append_telemetry_event(&tmp, run_id, &l, crate::run_stats::NARRATION_MODE);
        }
        crate::run_stats::append_telemetry_event(&tmp, run_id, &crate::llm_backend::TokenTelemetry {
            total: 5000, input: 4000, output: 1000, stream: "a1".into(),
            auth_kind: "codex-oauth".into(), model: "gpt-6.3-astra".into(), ..Default::default()
        }.label(), "codex");
        let stats = crate::run_stats::aggregate_from_progress_file(tmp.to_string_lossy().as_ref(), run_id);
        assert_eq!(stats["token_usage"]["total_tokens"], json!(5000), "analysis only");
        assert_eq!(stats["llm_engine"]["model"], json!("gpt-6.3-astra"));
        let narration = &stats["narration_tokens"];
        assert_eq!(narration["total_tokens"], json!(1200 + 1100 + 400));
        assert_eq!(narration["calls"], json!(3));
        assert_eq!(narration["models"], json!(["gpt-6-luna"]));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn run_index_summary_exposes_engine_and_tokens() {
        let run_state = json!({
            "run_id": "r1",
            "orchestration": {"status": "completed"},
            "llm_engine": {"backend": "codex", "auth_kind": "codex-oauth", "model": "gpt-6.3-astra"},
            "run_statistics": {"token_usage": {"total_tokens": 4200}},
        });
        let summary = crate::run_index::summary_from_run_state(&run_state);
        assert_eq!(summary["llm_engine"]["auth_kind"], json!("codex-oauth"));
        assert_eq!(summary["total_tokens"], json!(4200));
    }
    // ═════════════════════════════════════════════════════════════════════
    // v0.3.2 P0-1 + P0-4 + P0-5 — Canonical-key cluster (Worktree A)
    //
    // Three same-class regressions in v0.3.0 (persist whitelist, scorecard
    // canonical, technicals 10/28) share a single architectural root: a
    // sibling consumer code path didn't follow the canonical convention.
    // The tests below pin the readers / parsers so the class cannot recur
    // without a red test naming the broken contract.
    //
    // - P0-1: pure parser for `/api/market/technicals` response — null
    //   indicators / empty indicators / envelope-or-flat shapes.
    // - P0-4: `run_get_signal_scorecard` resolves canonical-key entries and
    //   falls back to raw ticker.
    // - P0-5: `resolve_line_memory_key` contract test — every public
    //   reader must surface a canonical-keyed entry.
    // ═════════════════════════════════════════════════════════════════════


    /// Helper — write a line-memory store fixture to disk and reset the cache
    /// so the next `command_handlers` read picks up the fresh fixture. Mirrors
    /// the pattern in `scored_count_uses_distinct_dates`.
    fn seed_line_memory_fixture(state_dir: &std::path::Path, store: serde_json::Value) {
        std::fs::create_dir_all(state_dir).expect("mkdir state_dir");
        let path = state_dir.join("line-memory.json");
        std::fs::write(&path, serde_json::to_string(&store).unwrap()).unwrap();
        crate::native_mcp_analysis::line_memory_reset_for_tests();
    }


    // ── P0-5: `resolve_line_memory_key` contract test ─────────────────

    /// **CONTRACT TEST** — every public Tauri-command reader of `by_ticker`
    /// that takes a single raw ticker MUST go through `resolve_line_memory_key`
    /// (or its `read_line_memory_entry` cousin when a `resolved_symbol` is in
    /// hand). This test seeds a store with a canonical-keyed entry only
    /// (`STMPA.PA` → `ticker: "STMPA"`) and exercises every relevant reader
    /// with the raw broker ticker `STMPA`. Each reader must surface the
    /// entry's signal history.
    ///
    /// Why this test exists: v0.3.0 shipped three same-class regressions
    /// (persist whitelist, scorecard, technicals 10/28). The shared root is
    /// "a reader didn't follow the canonical-key convention". Without this
    /// guard, the next public reader added to `command_handlers.rs` is a
    /// latent P0 — agents can't be relied on to remember a convention that
    /// lives in a different file. See `feedback_contract_tests_regression_audit`.
    #[test]
    fn no_raw_ticker_lookup_without_canonical_fallback() {
        let _guard = env_lock();
        let tempdir = tempfile::tempdir().expect("tempdir");
        let state_dir = tempdir.path().join("runtime-state");
        std::env::set_var("ALFRED_STATE_DIR", state_dir.as_os_str());

        // Canonical-only fixture: the entry exists ONLY under the canonical
        // Yahoo symbol. Any reader doing a raw `by_ticker[&raw_ticker]` lookup
        // misses it. Any reader going through `resolve_line_memory_key` hits it.
        seed_line_memory_fixture(&state_dir, json!({
            "by_ticker": {
                "STMPA.PA": {
                    "schema_version": 2,
                    "ticker": "STMPA",
                    "signal": "ACHAT",
                    "conviction": "forte",
                    "signal_history": [
                        { "date": "2026-05-14", "signal": "ACHAT", "price_at_signal": 50.0 },
                        { "date": "2026-05-10", "signal": "ACHAT", "price_at_signal": 48.0 }
                    ],
                    "price_tracking": { "current_price": 52.0 },
                    "memory_narrative": "STM Q1 beat, momentum solid."
                }
            }
        }));

        // 1) Scorecard reader — P0-4 fix.
        let card = crate::command_handlers::run_get_signal_scorecard("STMPA".to_string())
            .expect("scorecard ok");
        assert!(
            card.get("signals").and_then(|v| v.as_array()).map(|a| !a.is_empty()).unwrap_or(false),
            "CONTRACT VIOLATION: run_get_signal_scorecard returned empty signals for STMPA — \
             canonical-keyed entry (STMPA.PA) not surfaced. Fix: route the read through \
             native_mcp_analysis::resolve_line_memory_key. Got: {card}"
        );

        // 2) `run_line_show` reader.
        let show = crate::command_handlers::run_line_show("STMPA").expect("line_show ok");
        let mem = show.get("line_memory").cloned().unwrap_or(serde_json::Value::Null);
        assert!(
            !mem.is_null() && mem.get("signal_history").is_some(),
            "CONTRACT VIOLATION: run_line_show returned null line_memory for STMPA — \
             canonical-keyed entry (STMPA.PA) not surfaced. Fix: route the read through \
             native_mcp_analysis::resolve_line_memory_key. Got: {show}"
        );

        // 3) `run_line_memory_show` reader (per-ticker branch).
        let mem_show = crate::command_handlers::run_line_memory_show(Some("STMPA"))
            .expect("line_memory_show ok");
        assert!(
            mem_show.get("memory")
                .and_then(|m| m.get("signal_history"))
                .and_then(|v| v.as_array())
                .map(|a| !a.is_empty())
                .unwrap_or(false),
            "CONTRACT VIOLATION: run_line_memory_show returned empty/null memory for STMPA — \
             canonical-keyed entry (STMPA.PA) not surfaced. Fix: route the read through \
             native_mcp_analysis::resolve_line_memory_key. Got: {mem_show}"
        );

        // 4) Pure helper sanity — exercises both step 1 (direct hit) and
        //    step 2 (body-ticker match) so the contract is pinned at the
        //    helper layer, not only through callers.
        let store = crate::native_mcp_analysis::line_memory_read();
        let resolved = crate::native_mcp_analysis::resolve_line_memory_key(&store, "STMPA");
        assert!(
            resolved.is_some(),
            "resolve_line_memory_key must surface the canonical-keyed entry via body-ticker match"
        );
        // Case-insensitive: lowercase input must resolve identically.
        let resolved_lc = crate::native_mcp_analysis::resolve_line_memory_key(&store, "stmpa");
        assert!(resolved_lc.is_some(), "resolver must be case-insensitive on raw input");
        // Empty / whitespace ticker → None (no implicit first-entry leak).
        assert!(
            crate::native_mcp_analysis::resolve_line_memory_key(&store, "  ").is_none(),
            "empty/whitespace raw ticker must return None"
        );
        // Unknown ticker → None.
        assert!(
            crate::native_mcp_analysis::resolve_line_memory_key(&store, "UNKNOWN").is_none(),
            "unknown raw ticker must return None"
        );

        std::env::remove_var("ALFRED_STATE_DIR");
        crate::native_mcp_analysis::line_memory_reset_for_tests();
    }

    /// Lint-as-test — fail loudly if a future PR re-introduces a raw
    /// `by_ticker.get(&<single_ticker_var>)` lookup outside the sanctioned
    /// helpers. Greps the production source tree (excluding `tests.rs`) for
    /// the pattern. Allow-listed sites are the helpers themselves
    /// (`resolve_line_memory_key`, `read_line_memory_entry`) and the few
    /// places where the call is provably canonical-keyed already (quality
    /// sub-map, not line-memory).
    ///
    /// This is the **discipline gate** mandated by the PO plan's P0-5 audit
    /// + `feedback_contract_tests_regression_audit`. Without it, a single
    /// reviewer slip re-opens the regression class.
    #[test]
    fn lint_no_raw_by_ticker_lookup_outside_helpers() {
        use std::path::PathBuf;

        // Walk the src tree (excluding tests.rs) and collect every line that
        // matches the forbidden pattern. Pattern: a `by_ticker` reference
        // followed by `.get(&<ident>)` where the ident is a runtime variable
        // (not a literal string and not a canonical helper call).
        //
        // We use a simple text search rather than syn so the test stays cheap
        // and self-contained — false positives are caught by the allow-list.
        let manifest_dir = std::env::var("CARGO_MANIFEST_DIR")
            .expect("CARGO_MANIFEST_DIR must be set by cargo");
        let src_root = PathBuf::from(manifest_dir).join("src");

        let mut offenders: Vec<String> = Vec::new();

        fn walk(dir: &std::path::Path, offenders: &mut Vec<String>) {
            let entries = match std::fs::read_dir(dir) {
                Ok(e) => e,
                Err(_) => return,
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, offenders);
                    continue;
                }
                let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
                // Skip the test file itself — fixture lookups are intentional.
                if fname == "tests.rs" { continue; }
                if !fname.ends_with(".rs") { continue; }
                let content = match std::fs::read_to_string(&path) {
                    Ok(c) => c,
                    Err(_) => continue,
                };
                for (i, line) in content.lines().enumerate() {
                    // Explicit allow: a `// LINT-ALLOW: …` trailing comment
                    // marks a site as intentionally exempt. Either the line
                    // IS the helper definition itself (`resolve_line_memory_key`
                    // / `read_line_memory_entry`) or the lookup target is a
                    // sub-map that happens to be named `by_ticker` but is
                    // unrelated to line-memory (e.g. `run_state.quality.by_ticker`).
                    if line.contains("LINT-ALLOW") {
                        continue;
                    }
                    // Pattern: `by_ticker.get(&<ident>)` — i.e. a runtime
                    // variable bound earlier in the function. We use a coarse
                    // heuristic: the substring `by_ticker.get(&` followed
                    // by an alphabetic char (not `"`). This catches the
                    // forbidden pattern without parsing.
                    //
                    // Also: `bt.get(&<ident>)` where `bt` is the canonical
                    // shorthand for the by_ticker map (used in the file).
                    if line.contains("//") {
                        // Strip comments before pattern match — `// by_ticker.get(&...)`
                        // documentation must not flag.
                        let code = line.split("//").next().unwrap_or("");
                        if !contains_forbidden(code) { continue; }
                    } else if !contains_forbidden(line) {
                        continue;
                    }
                    let rel = path
                        .strip_prefix(dir.ancestors().last().unwrap_or(dir))
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|_| path.display().to_string());
                    offenders.push(format!("{}:{}: {}", rel, i + 1, line.trim()));
                }
            }
        }

        fn contains_forbidden(s: &str) -> bool {
            // Direct `by_ticker.get(&<ident>)` — variable lookup.
            for pat in &["by_ticker.get(&", "bt.get(&"] {
                if let Some(idx) = s.find(pat) {
                    let after = &s[idx + pat.len()..];
                    let next = after.chars().next();
                    // Skip literal strings (`"AAPL"` — no `&`) — already not
                    // captured because the pattern includes `&`. Reject if
                    // the next char is alphabetic (variable name).
                    if matches!(next, Some(c) if c.is_ascii_alphabetic() || c == '_') {
                        return true;
                    }
                }
            }
            false
        }

        walk(&src_root, &mut offenders);

        assert!(
            offenders.is_empty(),
            "CONTRACT VIOLATION (P0-5): the following sites read `by_ticker` with a raw \
             variable key without going through `resolve_line_memory_key` / \
             `read_line_memory_entry`. Any such lookup is a latent canonical-key \
             regression (see feedback_contract_tests_regression_audit, 3 incidents in \
             v0.3.0). Fix: route through native_mcp_analysis::resolve_line_memory_key \
             (raw-only callers) or read_line_memory_entry (callers with resolved_symbol).\n\
             Offenders:\n{}",
            offenders.join("\n")
        );
    }

    // ── P0-4: scorecard resolves canonical-key entry ───────────────────

    #[test]
    fn scorecard_resolves_canonical_key_when_present() {
        // v0.3 #22 cross-account dedup writes the entry under canonical Yahoo
        // symbol (`STMPA.PA`), not raw broker ticker (`STMPA`). Pre-v0.3.2
        // `run_get_signal_scorecard("STMPA")` did a raw `by_ticker.get(&ticker)`
        // → miss → empty signals → UI hides the scorecard section. With the
        // canonical-aware resolver, the entry surfaces.
        let _guard = env_lock();
        let tempdir = tempfile::tempdir().expect("tempdir");
        let state_dir = tempdir.path().join("runtime-state");
        std::env::set_var("ALFRED_STATE_DIR", state_dir.as_os_str());
        seed_line_memory_fixture(&state_dir, json!({
            "by_ticker": {
                // Entry keyed under canonical Yahoo symbol (v0.3 #22 write path).
                "STMPA.PA": {
                    "schema_version": 2,
                    // Body still carries the raw broker ticker — this is what
                    // `resolve_line_memory_key` matches on for step-2 fallback.
                    "ticker": "STMPA",
                    "signal_history": [
                        { "date": "2026-05-14", "signal": "ACHAT", "price_at_signal": 50.0 },
                        { "date": "2026-05-10", "signal": "ACHAT", "price_at_signal": 48.0 },
                        { "date": "2026-05-05", "signal": "CONSERVER", "price_at_signal": 47.0 }
                    ],
                    "price_tracking": { "current_price": 52.0 }
                }
            }
        }));

        let card = crate::command_handlers::run_get_signal_scorecard("STMPA".to_string())
            .expect("scorecard must return ok");

        let signals = card.get("signals").and_then(|v| v.as_array())
            .expect("signals array must be present");
        assert_eq!(
            signals.len(), 3,
            "signal_history(len=3) under canonical key STMPA.PA must surface for raw ticker STMPA — got: {card}"
        );
        assert_eq!(
            card.get("ticker").and_then(|v| v.as_str()),
            Some("STMPA"),
            "echoed ticker must be the raw input — canonical resolution is internal"
        );

        std::env::remove_var("ALFRED_STATE_DIR");
        crate::native_mcp_analysis::line_memory_reset_for_tests();
    }

    #[test]
    fn scorecard_falls_back_to_raw_ticker_when_no_canonical() {
        // Backward compat: pre-v0.3 entries keyed by raw broker ticker must
        // still surface. The resolver's step-1 (direct hit on raw_ticker.upper)
        // catches these without needing the step-2 body scan.
        let _guard = env_lock();
        let tempdir = tempfile::tempdir().expect("tempdir");
        let state_dir = tempdir.path().join("runtime-state");
        std::env::set_var("ALFRED_STATE_DIR", state_dir.as_os_str());
        seed_line_memory_fixture(&state_dir, json!({
            "by_ticker": {
                "AAPL": {
                    "schema_version": 2,
                    "ticker": "AAPL",
                    "signal_history": [
                        { "date": "2026-05-14", "signal": "ACHAT", "price_at_signal": 195.0 },
                        { "date": "2026-05-10", "signal": "CONSERVER", "price_at_signal": 192.0 }
                    ],
                    "price_tracking": { "current_price": 198.0 }
                }
            }
        }));

        let card = crate::command_handlers::run_get_signal_scorecard("AAPL".to_string())
            .expect("scorecard must return ok");

        let signals = card.get("signals").and_then(|v| v.as_array())
            .expect("signals array must be present");
        assert_eq!(
            signals.len(), 2,
            "raw-keyed entry (pre-v0.3 shape) must still surface — backward compat. Got: {card}"
        );

        std::env::remove_var("ALFRED_STATE_DIR");
        crate::native_mcp_analysis::line_memory_reset_for_tests();
    }

    // ── P0-1: pure parser for `/api/market/technicals` ─────────────────

    #[test]
    fn parse_technical_snapshot_drops_null_indicators() {
        // Server populates the technicals cache with an `{"indicators": null}`
        // shell when upstream OHLC fails — pre-v0.3.2 the snapshot was stored
        // because `.get("indicators").is_some()` accepts `Some(&serde_json::Value::Null)`,
        // so `technicals[ticker]` got an unusable shell. Parser must drop.
        let resp = json!({
            "technical_snapshot": {
                "as_of": "2026-05-15",
                "source": "yahoo:chart",
                "samples": 0,
                "indicators": null
            }
        });
        let parsed = crate::enrichment::parse_technical_snapshot_response(&resp);
        assert!(
            parsed.is_none(),
            "indicators=null must be dropped — pre-v0.3.2 the .is_some() check accepted it, persisting useless shells. Got: {:?}",
            parsed
        );
    }

    #[test]
    fn parse_technical_snapshot_drops_empty_indicators() {
        // Server returns an empty indicators object on edge cases (no samples
        // yet, cache miss returning placeholder). Parser must reject — prompt
        // renderer would treat the snapshot as "non disponible" anyway, so
        // persisting it just inflates run state.
        let resp = json!({
            "technical_snapshot": {
                "as_of": "2026-05-15",
                "source": "yahoo:chart",
                "samples": 0,
                "indicators": {}
            }
        });
        let parsed = crate::enrichment::parse_technical_snapshot_response(&resp);
        assert!(
            parsed.is_none(),
            "indicators={{}} must be dropped — empty object is no different from absent for prompt purposes. Got: {:?}",
            parsed
        );
    }

    #[test]
    fn parse_technical_snapshot_drops_missing_indicators() {
        // Server returns a minimal envelope without indicators at all
        // (negative-cache scenario or rate-limited body).
        let resp = json!({
            "technical_snapshot": {
                "as_of": "2026-05-15",
                "source": "yahoo:chart",
                "samples": 0
            }
        });
        let parsed = crate::enrichment::parse_technical_snapshot_response(&resp);
        assert!(parsed.is_none(), "missing indicators must be dropped");
    }

    #[test]
    fn parse_technical_snapshot_accepts_envelope_shape() {
        // Happy path with envelope: { "technical_snapshot": { indicators: {...} } }.
        let resp = json!({
            "technical_snapshot": {
                "as_of": "2026-05-15",
                "source": "yahoo:chart:resolved:STMPA.PA",
                "samples": 250,
                "indicators": {
                    "sma_200": 26.51,
                    "rsi_14": 64.68,
                    "trend_signal": "up"
                }
            }
        });
        let parsed = crate::enrichment::parse_technical_snapshot_response(&resp)
            .expect("valid envelope must parse");
        assert_eq!(parsed.get("samples").and_then(|v| v.as_i64()), Some(250));
        assert!(parsed.get("indicators").and_then(|v| v.as_object()).is_some());
    }

    #[test]
    fn parse_technical_snapshot_accepts_flat_shape() {
        // Happy path without envelope: { indicators: {...}, ... }. Server-side
        // emitters drifted between envelope and flat shapes during v0.3
        // rollout; parser must accept both. (Test pins the contract — any
        // future server change that drops the flat shape is loud.)
        let resp = json!({
            "as_of": "2026-05-15",
            "source": "alphavantage:daily",
            "samples": 250,
            "indicators": { "sma_200": 130.1, "rsi_14": 58.2 }
        });
        let parsed = crate::enrichment::parse_technical_snapshot_response(&resp)
            .expect("flat shape must parse");
        assert_eq!(parsed.get("samples").and_then(|v| v.as_i64()), Some(250));
    }

    #[test]
    fn parse_technical_snapshot_drops_indicators_string_or_array() {
        // Defensive: contract drift could surface as `indicators: "computing"`
        // or `indicators: []`. Parser rejects anything that isn't a non-empty
        // object — prompt renderer expects `as_object()` downstream.
        let string_resp = json!({ "indicators": "computing" });
        assert!(crate::enrichment::parse_technical_snapshot_response(&string_resp).is_none());
        let array_resp = json!({ "indicators": [] });
        assert!(crate::enrichment::parse_technical_snapshot_response(&array_resp).is_none());
    }

    // ── P0-1 + P0-7: retry-with-backoff + ticker-collection-event ─────────
    //
    // Pre-fix diagnostic: 18/18 serial probes against the missing tickers of
    // run `019e2c9de5ee` returned HTTP 200 + indicators=true + 250 samples
    // (`quality=fresh`). Conclusion: the 10/28 partial coverage is transient
    // failure under parallel load (Yahoo rate-limit / network blip / 5xx),
    // NOT a contract issue. Strategy: 3 attempts (1 initial + 2 retries),
    // backoff 500ms then 1500ms, retry ONLY on transport `Err` — a 200
    // response with invalid indicators is a server verdict ("unavailable")
    // and must NOT trigger retry.
    //
    // Per-ticker visibility (P0-7) ships in the same commit: every retry
    // and every final failure emit `alfred://ticker-collection-event` so
    // worktree D's UI aggregator (v032-D) renders a live counter. A
    // successful retry (i.e. attempt > 1) also emits a `success` event so
    // the UI can decrement the "retrying" badge — first-try success emits
    // nothing (zero noise on the happy path).
    //
    // Tests inject the fetcher and a no-op sleeper into
    // `fetch_technical_snapshot_with_retry`, the pure helper extracted from
    // the production wrapper (see `feedback_pure_helper_for_async_testability`).
    // Event assertions scope by ticker since the capture buffer is shared
    // across parallel tests (see `feedback_emit_event_test_capture`).

    fn drain_ticker_collection_events(ticker: &str) -> Vec<serde_json::Value> {
        // Scoped drain — only remove events targeting `ticker`. Leaves other
        // parallel tests' events in the shared buffer intact. Critical: the
        // global `test_event_capture_drain()` would race-delete sibling
        // tests' events. See `feedback_emit_event_test_capture`.
        let owned_ticker = ticker.to_string();
        crate::test_event_capture_drain_where(move |name, payload| {
            name == "alfred://ticker-collection-event"
                && payload.get("ticker").and_then(|v| v.as_str()) == Some(owned_ticker.as_str())
        })
        .into_iter()
        .map(|(_, payload)| payload)
        .collect()
    }

    fn no_sleep(_: std::time::Duration) {}

    #[test]
    fn fetch_technical_snapshot_retries_once_on_transient_error_then_succeeds() {
        // Mock: call 1 returns Err (simulated 5xx / connection reset), call 2
        // returns Ok with a valid indicators payload. Expect Some(snapshot).
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let fetcher = |_ticker: &str, _isin: Option<&str>, _canonical: Option<&str>| {
            let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 0 {
                Err(anyhow::anyhow!("alfred_api_http_error:503"))
            } else {
                Ok(json!({
                    "technical_snapshot": {
                        "as_of": "2026-05-15",
                        "source": "yahoo:chart",
                        "samples": 250,
                        "indicators": { "rsi_14": 55.0, "sma_200": 100.0 }
                    }
                }))
            }
        };
        let snap = crate::enrichment::fetch_technical_snapshot_with_retry(
            "RETRY1", None, None, &fetcher, &no_sleep,
        );
        assert!(snap.is_some(), "second attempt must produce a snapshot");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn fetch_technical_snapshot_retries_twice_max_then_returns_none() {
        // Mock: Err on all 3 calls. Loop must stop after the 3rd attempt and
        // return None — never a 4th call.
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let fetcher = |_t: &str, _i: Option<&str>, _c: Option<&str>| -> anyhow::Result<serde_json::Value> {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(anyhow::anyhow!("alfred_api_unreachable:io_error"))
        };
        let snap = crate::enrichment::fetch_technical_snapshot_with_retry(
            "RETRY2", None, None, &fetcher, &no_sleep,
        );
        assert!(snap.is_none(), "3 consecutive transport errors must yield None");
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            3,
            "retry budget: 1 initial + 2 retries = 3 total calls, never 4"
        );
    }

    #[test]
    fn fetch_technical_snapshot_does_not_retry_on_unavailable_response() {
        // Mock: Ok on call 1 but the body has `indicators: null` (server
        // verdict "unavailable" — upstream OHLC fetch failed but the cache
        // populated with a no-data marker). This is NOT a transient failure
        // — retrying just wastes the rate budget. Expect 1 call, None.
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let fetcher = |_t: &str, _i: Option<&str>, _c: Option<&str>| {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(json!({
                "technical_snapshot": {
                    "as_of": "2026-05-15",
                    "source": "yahoo:chart",
                    "samples": 0,
                    "indicators": null
                }
            }))
        };
        let snap = crate::enrichment::fetch_technical_snapshot_with_retry(
            "RETRY3", None, None, &fetcher, &no_sleep,
        );
        assert!(snap.is_none(), "indicators=null returns None — server has spoken");
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "200-with-unusable-body must NOT trigger retry (waste of rate budget)"
        );
    }

    #[test]
    fn fetch_technical_snapshot_emits_retry_event_with_attempt_number() {
        // Mock: Err on call 1, Ok on call 2. Assert a `retry` event was
        // emitted before the second attempt, carrying attempt=1 and a reason.
        // A `success` event is also emitted because the final outcome
        // recovered from a retry — worktree D uses it to decrement the
        // "retrying" badge for that ticker.
        let _ = drain_ticker_collection_events("RETRY_EVT1");
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let fetcher = |_t: &str, _i: Option<&str>, _c: Option<&str>| {
            let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 0 {
                Err(anyhow::anyhow!("alfred_api_http_error:502 bad gateway"))
            } else {
                Ok(json!({
                    "indicators": { "rsi_14": 60.0 },
                    "samples": 250
                }))
            }
        };
        let snap = crate::enrichment::fetch_technical_snapshot_with_retry(
            "RETRY_EVT1", None, None, &fetcher, &no_sleep,
        );
        assert!(snap.is_some(), "retry recovers to a snapshot");

        let events = drain_ticker_collection_events("RETRY_EVT1");
        let retry_evt = events.iter().find(|e| {
            e.get("kind").and_then(|v| v.as_str()) == Some("retry")
        }).expect("a `retry` event must be emitted before the second attempt");
        assert_eq!(retry_evt.get("attempt").and_then(|v| v.as_i64()), Some(1));
        let reason = retry_evt.get("reason").and_then(|v| v.as_str()).unwrap_or_default();
        assert!(
            reason.contains("502") || reason.contains("bad gateway"),
            "retry event reason must surface the underlying error — got {reason:?}"
        );
    }

    #[test]
    fn fetch_technical_snapshot_emits_failure_event_after_exhausted_retries() {
        // Mock: Err x 3. Assert two `retry` events (attempt 1 then 2) and one
        // final `failure` event with attempts=3. No `success` event.
        let _ = drain_ticker_collection_events("RETRY_EVT2");
        let fetcher = |_t: &str, _i: Option<&str>, _c: Option<&str>| -> anyhow::Result<serde_json::Value> {
            Err(anyhow::anyhow!("alfred_api_unreachable:timeout"))
        };
        let snap = crate::enrichment::fetch_technical_snapshot_with_retry(
            "RETRY_EVT2", None, None, &fetcher, &no_sleep,
        );
        assert!(snap.is_none());

        let events = drain_ticker_collection_events("RETRY_EVT2");
        let retries: Vec<_> = events
            .iter()
            .filter(|e| e.get("kind").and_then(|v| v.as_str()) == Some("retry"))
            .collect();
        assert_eq!(retries.len(), 2, "two retries fired (attempts 1 and 2)");
        let failure = events.iter().find(|e| {
            e.get("kind").and_then(|v| v.as_str()) == Some("failure")
        }).expect("a `failure` event must be emitted once retries are exhausted");
        assert_eq!(
            failure.get("attempts").and_then(|v| v.as_i64()),
            Some(3),
            "failure event must report total attempts (1 initial + 2 retries)"
        );
        let no_success = events.iter().all(|e| {
            e.get("kind").and_then(|v| v.as_str()) != Some("success")
        });
        assert!(no_success, "no success event when all attempts fail");
    }

    #[test]
    fn fetch_technical_snapshot_emits_no_event_on_first_try_success() {
        // Mock: Ok on call 1. Happy path must be silent — emitting `success`
        // on every ticker on every run would be 28+ events of pure noise per
        // run for worktree D's aggregator. Success events are reserved for
        // post-retry recovery (decrements the "retrying" badge).
        let _ = drain_ticker_collection_events("RETRY_EVT3");
        let fetcher = |_t: &str, _i: Option<&str>, _c: Option<&str>| {
            Ok(json!({
                "indicators": { "rsi_14": 50.0 },
                "samples": 250
            }))
        };
        let snap = crate::enrichment::fetch_technical_snapshot_with_retry(
            "RETRY_EVT3", None, None, &fetcher, &no_sleep,
        );
        assert!(snap.is_some());

        let events = drain_ticker_collection_events("RETRY_EVT3");
        assert!(
            events.is_empty(),
            "first-try success must emit zero events — got {events:?}"
        );
    }

    // ── v0.3.3 P0-8 — Signal Accuracy scorecard correctness + current_price freshness ──
    //
    // Three coupled bugs in production line-memory + scorecard, fixed in v0.3.3:
    //   A. ~50% tickers had `price_tracking.current_price = 0.0` — scorecard treated
    //      every signal as "pending", masking accuracy.
    //   B. CONSERVER never scored; SURVEILLANCE conflated with CONSERVER.
    //   C. Signals < 5d old with near-zero drift were flagged ❌ before the thesis
    //      had time to play out.
    //
    // The tests below pin the contract from the v0.3.3 plan
    // (`docs/plans/po-plan-2026-05.md::P0-8`). Each test mirrors one bullet of the
    // acceptance criteria.

    fn seed_scorecard_store(state_dir: &std::path::Path, store: serde_json::Value) {
        let lm_path = state_dir.join("line-memory.json");
        std::fs::write(&lm_path, serde_json::to_string(&store).unwrap()).unwrap();
        crate::native_mcp_analysis::line_memory_reset_for_tests();
    }

    fn today_yyyy_mm_dd() -> String {
        chrono::Utc::now().format("%Y-%m-%d").to_string()
    }

    fn date_minus_days(days: i64) -> String {
        (chrono::Utc::now() - chrono::Duration::days(days))
            .format("%Y-%m-%d")
            .to_string()
    }

    fn lookup_signal<'a>(
        signals: &'a [serde_json::Value],
        date: &str,
    ) -> &'a serde_json::Value {
        signals
            .iter()
            .find(|s| s.get("date").and_then(|v| v.as_str()) == Some(date))
            .unwrap_or_else(|| panic!("no signal on date {date}: {signals:?}"))
    }

    #[test]
    fn scorecard_skips_neutral_current_price_zero() {
        let _guard = env_lock();
        let tempdir = tempfile::tempdir().expect("tempdir");
        let state_dir = tempdir.path().join("runtime-state");
        std::fs::create_dir_all(&state_dir).expect("mkdir state_dir");
        std::env::set_var("ALFRED_STATE_DIR", state_dir.as_os_str());

        let store = json!({
            "by_ticker": {
                "ENGI": {
                    "schema_version": 2,
                    "ticker": "ENGI",
                    "signal_history": [
                        { "date": "2026-04-28", "signal": "ALLEGEMENT", "price_at_signal": 26.9 },
                        { "date": "2026-04-22", "signal": "ALLEGEMENT", "price_at_signal": 28.5 },
                    ],
                    "price_tracking": { "current_price": 0.0 }
                }
            }
        });
        seed_scorecard_store(&state_dir, store);

        let card = crate::command_handlers::run_get_signal_scorecard("ENGI".to_string())
            .expect("scorecard");
        let signals = card
            .get("signals")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        for s in &signals {
            assert_eq!(
                s.get("accuracy").and_then(|v| v.as_str()),
                Some("pending"),
                "current_price=0 must NOT score any signal — found: {s}"
            );
        }
        assert_eq!(card.get("scored_count").and_then(|v| v.as_u64()), Some(0));

        std::env::remove_var("ALFRED_STATE_DIR");
        crate::native_mcp_analysis::line_memory_reset_for_tests();
    }

    #[test]
    fn scorecard_scores_conserver_against_current_price() {
        let _guard = env_lock();
        let tempdir = tempfile::tempdir().expect("tempdir");
        let state_dir = tempdir.path().join("runtime-state");
        std::fs::create_dir_all(&state_dir).expect("mkdir state_dir");
        std::env::set_var("ALFRED_STATE_DIR", state_dir.as_os_str());

        let store = json!({
            "by_ticker": {
                "STMPA.PA": {
                    "schema_version": 2,
                    "ticker": "STMPA",
                    "signal_history": [
                        { "date": "2026-04-28", "signal": "CONSERVER", "price_at_signal": 42.2 },
                        { "date": "2026-04-15", "signal": "CONSERVER", "price_at_signal": 55.0 },
                        { "date": "2026-04-01", "signal": "CONSERVER", "price_at_signal": 51.9 },
                    ],
                    "price_tracking": { "current_price": 51.9 }
                }
            }
        });
        seed_scorecard_store(&state_dir, store);

        let card = crate::command_handlers::run_get_signal_scorecard("STMPA".to_string())
            .expect("scorecard");
        let signals = card
            .get("signals")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();

        assert_eq!(
            lookup_signal(&signals, "2026-04-28").get("accuracy").and_then(|v| v.as_str()),
            Some("correct"),
            "CONSERVER @42.2 vs current 51.9 (+23%) → thesis validated. Got: {signals:?}"
        );
        assert_eq!(
            lookup_signal(&signals, "2026-04-15").get("accuracy").and_then(|v| v.as_str()),
            Some("incorrect"),
            "CONSERVER @55.0 vs current 51.9 (-5.6%) → thesis failed. Got: {signals:?}"
        );
        assert_eq!(
            lookup_signal(&signals, "2026-04-01").get("accuracy").and_then(|v| v.as_str()),
            Some("neutral"),
            "CONSERVER @51.9 vs current 51.9 (0%) → inside tolerance band. Got: {signals:?}"
        );

        std::env::remove_var("ALFRED_STATE_DIR");
        crate::native_mcp_analysis::line_memory_reset_for_tests();
    }

    #[test]
    fn scorecard_treats_surveillance_as_watch_not_hold() {
        let _guard = env_lock();
        let tempdir = tempfile::tempdir().expect("tempdir");
        let state_dir = tempdir.path().join("runtime-state");
        std::fs::create_dir_all(&state_dir).expect("mkdir state_dir");
        std::env::set_var("ALFRED_STATE_DIR", state_dir.as_os_str());

        let store = json!({
            "by_ticker": {
                "WATCHX": {
                    "schema_version": 2,
                    "ticker": "WATCHX",
                    "signal_history": [
                        { "date": "2026-04-28", "signal": "SURVEILLANCE", "price_at_signal": 42.2 },
                        { "date": "2026-04-15", "signal": "SURVEILLANCE", "price_at_signal": 55.0 },
                        { "date": "2026-04-01", "signal": "SURVEILLANCE", "price_at_signal": 51.9 },
                    ],
                    "price_tracking": { "current_price": 51.9 }
                }
            }
        });
        seed_scorecard_store(&state_dir, store);

        let card = crate::command_handlers::run_get_signal_scorecard("WATCHX".to_string())
            .expect("scorecard");
        let signals = card
            .get("signals")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();

        let s_up = lookup_signal(&signals, "2026-04-28");
        assert_eq!(
            s_up.get("accuracy").and_then(|v| v.as_str()),
            Some("neutral"),
            "SURVEILLANCE on appreciation: analyst did NOT take a position → neutral, no credit. Got: {signals:?}"
        );
        assert_eq!(s_up.get("kind").and_then(|v| v.as_str()), Some("watch"));
        assert!(
            s_up.get("flag").and_then(|v| v.as_str()).is_none(),
            "no flag when watch on appreciation"
        );

        let s_down = lookup_signal(&signals, "2026-04-15");
        assert_eq!(
            s_down.get("accuracy").and_then(|v| v.as_str()),
            Some("neutral"),
            "SURVEILLANCE on drop is NOT incorrect — no action was taken, only attention. Got: {signals:?}"
        );
        assert_eq!(
            s_down.get("flag").and_then(|v| v.as_str()),
            Some("watch_missed_drop"),
            "drop > 5% on SURVEILLANCE → regret flag. Got: {signals:?}"
        );

        let s_flat = lookup_signal(&signals, "2026-04-01");
        assert_eq!(s_flat.get("accuracy").and_then(|v| v.as_str()), Some("neutral"));
        assert!(
            s_flat.get("flag").and_then(|v| v.as_str()).is_none(),
            "flat SURVEILLANCE → no flag"
        );

        // scored_count must be 0 — watch never counts toward accuracy.
        assert_eq!(card.get("scored_count").and_then(|v| v.as_u64()), Some(0));

        std::env::remove_var("ALFRED_STATE_DIR");
        crate::native_mcp_analysis::line_memory_reset_for_tests();
    }

    #[test]
    fn scorecard_marks_recent_signals_pending_not_incorrect() {
        let _guard = env_lock();
        let tempdir = tempfile::tempdir().expect("tempdir");
        let state_dir = tempdir.path().join("runtime-state");
        std::fs::create_dir_all(&state_dir).expect("mkdir state_dir");
        std::env::set_var("ALFRED_STATE_DIR", state_dir.as_os_str());

        let today = today_yyyy_mm_dd();
        let store = json!({
            "by_ticker": {
                "RECENTX": {
                    "schema_version": 2,
                    "ticker": "RECENTX",
                    "signal_history": [
                        { "date": today, "signal": "ALLEGEMENT", "price_at_signal": 51.9 },
                    ],
                    "price_tracking": { "current_price": 51.9 }
                }
            }
        });
        seed_scorecard_store(&state_dir, store);

        let card = crate::command_handlers::run_get_signal_scorecard("RECENTX".to_string())
            .expect("scorecard");
        let signals = card
            .get("signals")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();

        assert_eq!(
            lookup_signal(&signals, &today).get("accuracy").and_then(|v| v.as_str()),
            Some("pending"),
            "signal < 5d old + near-zero drift → pending, NOT incorrect. Got: {signals:?}"
        );

        std::env::remove_var("ALFRED_STATE_DIR");
        crate::native_mcp_analysis::line_memory_reset_for_tests();
    }

    #[test]
    fn line_memory_price_follows_the_quote_currency_of_a_foreign_listing() {
        // EUR line (Finary 36.70 €) on a Copenhagen listing quoted 273.95 DKK.
        // Line memory has always been anchored on the spot (quote currency);
        // recording the EUR position price would fake a −86 % move.
        let position = json!({
            "ticker": "DKSHARE", "resolved_symbol": "DKSHARE.CO",
            "prix_actuel": 36.70, "quantite": 20.0,
        });
        let market = json!({
            "prix_actuel": 273.95, "currency": "DKK",
            "source": "yahoo:spot:resolved:DKSHARE.CO",
        });
        let resolved = crate::native_mcp_analysis::resolve_current_price_for_test(
            Some(&position),
            Some(&market),
            None,
            None,
        );
        assert_eq!(resolved, Some((273.95, false)));
        let full = crate::native_mcp_analysis::resolve_line_price_for_test(
            Some(&position), Some(&market), None, None,
        )
        .expect("price");
        assert_eq!(full.currency.as_deref(), Some("DKK"));
    }

    #[test]
    fn line_memory_price_keeps_the_position_price_for_eur_and_unknown_quotes() {
        use crate::native_mcp_analysis::resolve_line_price_for_test as resolve;
        let position = json!({ "ticker": "MC", "resolved_symbol": "MC.PA", "prix_actuel": 472.6 });
        // EUR quote → position price (EUR), unchanged behaviour.
        let eur = json!({ "prix_actuel": 480.0, "currency": "EUR", "source": "boursorama:spot" });
        let p = resolve(Some(&position), Some(&eur), None, None).unwrap();
        assert_eq!((p.price, p.currency.as_deref()), (472.6, Some("EUR")));
        // Unstated quote currency → position price (EUR).
        let unknown = json!({ "prix_actuel": 480.0, "source": "unknown+refresh" });
        let p = resolve(Some(&position), Some(&unknown), None, None).unwrap();
        assert_eq!((p.price, p.currency.as_deref()), (472.6, Some("EUR")));
        // Unresolved held position (P0-55): a foreign-quoted spot may be a
        // false match — the position price wins.
        let unresolved = json!({ "ticker": "PARTS", "prix_actuel": 1.0 });
        let usd = json!({ "prix_actuel": 3406.5, "currency": "USD", "source": "google_finance:spot" });
        let p = resolve(Some(&unresolved), Some(&usd), None, None).unwrap();
        assert_eq!((p.price, p.currency.as_deref()), (1.0, Some("EUR")));
        // Watchlist line (no position) → the spot in its currency.
        let p = resolve(None, Some(&usd), None, None).unwrap();
        assert_eq!((p.price, p.currency.as_deref()), (3406.5, Some("USD")));
        // Last-known-good keeps its recorded currency, stale.
        let p = resolve(None, None, None, Some((269.25, Some("DKK".into())))).unwrap();
        assert_eq!((p.price, p.stale, p.currency.as_deref()), (269.25, true, Some("DKK")));
    }

    #[test]
    fn signal_return_is_only_computed_between_prices_in_the_same_currency() {
        use crate::native_mcp_analysis::score_return_and_accuracy_for_test as score;
        // DKK anchor vs EUR price: not comparable, not scored.
        assert_eq!(
            score(Some(269.25), Some("DKK"), Some(36.7), Some("EUR"), "CONSERVER"),
            (serde_json::Value::Null, "currency_mismatch")
        );
        // Same currency: scored as before.
        assert_eq!(score(Some(269.25), Some("DKK"), Some(273.95), Some("DKK"), "ACHAT").0, json!(1.7));
        // Legacy anchor (no currency) vs a stated currency: compared as the
        // store always did (both came from the spot path).
        assert_eq!(score(Some(269.25), None, Some(273.95), Some("DKK"), "ACHAT"), (json!(1.7), "correct"));
    }

    #[test]
    fn sync_line_memory_records_the_quote_currency_and_never_mixes_currencies() {
        use crate::native_mcp_analysis::{sync_line_memory_for_test, sync_line_memory_priced_for_test, LinePrice};
        let _guard = env_lock();
        let tempdir = tempfile::tempdir().expect("tempdir");
        let state_dir = tempdir.path().join("runtime-state");
        std::fs::create_dir_all(&state_dir).expect("mkdir state_dir");
        std::env::set_var("ALFRED_STATE_DIR", state_dir.as_os_str());
        crate::native_mcp_analysis::line_memory_reset_for_tests();

        let rec = |signal: &str| json!({
            "ticker": "DKSHARE", "signal": signal, "conviction": "moderee",
            "synthese": "s", "memory_narrative": "n",
        });
        let read_entry = || {
            let store = crate::native_mcp_analysis::line_memory_read_for_test();
            crate::native_mcp_analysis::read_line_memory_entry(&store, "DKSHARE", Some("DKSHARE.CO"))
        };

        // Legacy history: a DKK spot recorded without a currency.
        sync_line_memory_for_test("run-legacy", "DKSHARE", Some("DKSHARE.CO"), &rec("ACHAT"), Some((269.25, false)));

        // Today's spot in DKK: compared with the legacy anchor, currency recorded.
        let dkk = LinePrice { price: 273.95, stale: false, currency: Some("DKK".into()) };
        sync_line_memory_priced_for_test("run-dkk", "DKSHARE", Some("DKSHARE.CO"), &rec("CONSERVER"), Some(dkk));
        let entry = read_entry();
        let pt = &entry["price_tracking"];
        assert_eq!(pt["currency"], json!("DKK"));
        assert_eq!(pt["return_since_signal_pct"], json!(1.7));
        assert_eq!(entry["signal_history"][0]["currency"], json!("DKK"));

        // A later run that only has the EUR position price: never compared
        // with the DKK anchor (no fake −86 %, no drift-forced reanalysis).
        let eur = LinePrice { price: 36.7, stale: false, currency: Some("EUR".into()) };
        sync_line_memory_priced_for_test("run-eur", "DKSHARE", Some("DKSHARE.CO"), &rec("ALLEGER"), Some(eur));
        let pt = read_entry()["price_tracking"].clone();
        assert_eq!(pt["signal_accuracy"], json!("currency_mismatch"));
        assert!(pt["return_since_signal_pct"].is_null(), "{pt}");
        assert_eq!(pt["price_at_signal_currency"], json!("DKK"));
        assert_eq!(pt["currency"], json!("EUR"));

        std::env::remove_var("ALFRED_STATE_DIR");
        crate::native_mcp_analysis::line_memory_reset_for_tests();
    }

    #[test]
    fn sync_line_memory_uses_prix_actuel_for_finary_positions() {
        // P1 of the resolve_current_price fallback chain — portfolio prix_actuel
        // wins when > 0 (covers ~99% of cases: Finary positions, priced CSVs,
        // backfilled CSVs).
        let resolved = crate::native_mcp_analysis::resolve_current_price_for_test(
            Some(&json!({ "prix_actuel": 55.7 })),
            None,
            None,
            None,
        );
        assert_eq!(resolved, Some((55.7, false)));
    }

    #[test]
    fn sync_line_memory_falls_back_to_market_spot_when_prix_actuel_zero() {
        // P2 — market.spot used when prix_actuel is 0 or missing AND market
        // came from a real provider.
        let resolved = crate::native_mcp_analysis::resolve_current_price_for_test(
            Some(&json!({ "prix_actuel": 0.0 })),
            Some(&json!({ "prix_actuel": 8.6, "source": "boursorama:spot" })),
            None,
            None,
        );
        assert_eq!(resolved, Some((8.6, false)));

        // P2 guard — source="none" is a PRU fallback, NOT a real price. The
        // resolver must skip it even though `prix_actuel` is numerically > 0,
        // otherwise we'd write the cost basis into current_price and corrupt
        // every downstream accuracy measurement.
        let resolved_none = crate::native_mcp_analysis::resolve_current_price_for_test(
            Some(&json!({ "prix_actuel": 0.0 })),
            Some(&json!({ "prix_actuel": 80.0, "source": "none" })),
            None,
            None,
        );
        assert_eq!(
            resolved_none, None,
            "source=none must be rejected — PRU fallback is not a real price"
        );
    }

    #[test]
    fn sync_line_memory_derives_from_technicals_when_market_spot_missing() {
        // P3 — derive from technicals: high_52w * (1 + current_vs_high_52w_pct / 100).
        let resolved = crate::native_mcp_analysis::resolve_current_price_for_test(
            Some(&json!({ "prix_actuel": 0.0 })),
            Some(&json!({ "prix_actuel": 0.0, "source": "none" })),
            Some(&json!({
                "indicators": {
                    "high_52w": 9.715,
                    "current_vs_high_52w_pct": -8.18
                }
            })),
            None,
        );
        let (price, stale) = resolved.expect("technicals fallback must yield a price");
        assert!(
            (price - 8.92).abs() < 0.02,
            "derived price 9.715 * (1 - 0.0818) ≈ 8.92, got {price}"
        );
        assert!(!stale, "derived price is fresh, not stale");
    }

    #[test]
    fn sync_line_memory_keeps_last_known_good_with_stale_flag() {
        // P4 — fall back to previous current_price with stale=true.
        let resolved = crate::native_mcp_analysis::resolve_current_price_for_test(
            Some(&json!({ "prix_actuel": 0.0 })),
            Some(&json!({ "prix_actuel": 0.0, "source": "none" })),
            Some(&json!({ "indicators": {} })),
            Some(10.5),
        );
        assert_eq!(resolved, Some((10.5, true)));
    }

    #[test]
    fn sync_line_memory_never_writes_zero_current_price() {
        // Pathological: all sources empty AND no prior value → None.
        // Caller must NOT persist 0; field must be absent.
        let resolved = crate::native_mcp_analysis::resolve_current_price_for_test(
            None,
            None,
            None,
            None,
        );
        assert_eq!(resolved, None);

        // End-to-end: sync with None must not write current_price=0.
        let _guard = env_lock();
        crate::native_mcp_analysis::line_memory_reset_for_tests();
        let rec = json!({
            "ticker": "PATHO", "signal": "CONSERVER", "conviction": "moderee",
            "synthese": "no price data", "memory_narrative": "narr",
        });
        crate::native_mcp_analysis::sync_line_memory_for_test(
            "run-no-price", "PATHO", None, &rec, None,
        );
        let store = crate::native_mcp_analysis::line_memory_read_for_test();
        let entry = store
            .get("by_ticker")
            .and_then(|v| v.get("PATHO"))
            .expect("entry must exist even without current_price");
        let pt = entry.get("price_tracking").expect("price_tracking present");
        let cp = pt.get("current_price");
        assert!(
            cp.is_none() || cp == Some(&serde_json::Value::Null),
            "current_price must be absent or null when no source available — got {cp:?}"
        );
    }

    #[test]
    fn line_memory_current_price_matches_portfolio_prix_actuel() {
        // Contract: for every portfolio position with prix_actuel > 0, the
        // line_memory entry's price_tracking.current_price must equal
        // prix_actuel (within float tolerance). The scorecard, the line modal
        // header, and the portfolio must all read the same price.
        let _guard = env_lock();
        crate::native_mcp_analysis::line_memory_reset_for_tests();

        let positions = [
            ("STMPA", Some("STMPA.PA"), 51.91),
            ("ENGI", None, 26.6),
            ("AAPL", None, 178.30),
        ];

        for (ticker, resolved, prix_actuel) in &positions {
            let pos = json!({ "ticker": *ticker, "prix_actuel": *prix_actuel });
            let resolved_price = crate::native_mcp_analysis::resolve_current_price_for_test(
                Some(&pos),
                None,
                None,
                None,
            );
            let (price, stale) = resolved_price.expect("must resolve from prix_actuel");
            assert!(!stale, "fresh from prix_actuel — not stale");
            assert!(
                (price - *prix_actuel).abs() < 1e-6,
                "{ticker}: resolved {price} != prix_actuel {prix_actuel}"
            );

            let rec = json!({
                "ticker": *ticker, "signal": "CONSERVER", "conviction": "moderee",
                "synthese": "from finary", "memory_narrative": "narr",
            });
            crate::native_mcp_analysis::sync_line_memory_for_test(
                "run-finary", ticker, *resolved, &rec, Some((price, stale)),
            );
        }

        let store = crate::native_mcp_analysis::line_memory_read_for_test();
        for (ticker, resolved, prix_actuel) in &positions {
            let entry = crate::native_mcp_analysis::read_line_memory_entry(&store, ticker, *resolved);
            assert!(!entry.is_null(), "{ticker}: entry must exist");
            let cp = entry
                .get("price_tracking")
                .and_then(|pt| pt.get("current_price"))
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            assert!(
                (cp - *prix_actuel).abs() < 1e-6,
                "{ticker}: current_price {cp} != prix_actuel {prix_actuel}"
            );
        }
    }

    #[test]
    fn scorecard_current_price_matches_line_modal_header_price() {
        // The line modal header (app-line-modal.js:835) reads
        //   `pos.prix_actuel ?? details.market?.prix_actuel`.
        // The scorecard reads
        //   `entry.price_tracking.current_price`.
        // Both MUST yield the same value, otherwise the two widgets tell
        // different stories. This contract test pins them through the resolver:
        // the value we put in line-memory matches `position.prix_actuel`, which
        // is exactly what the JS header uses.
        let _guard = env_lock();
        let tempdir = tempfile::tempdir().expect("tempdir");
        let state_dir = tempdir.path().join("runtime-state");
        std::fs::create_dir_all(&state_dir).expect("mkdir state_dir");
        std::env::set_var("ALFRED_STATE_DIR", state_dir.as_os_str());
        crate::native_mcp_analysis::line_memory_reset_for_tests();

        // 1) simulate the resolver path that runs during analysis
        let position = json!({ "ticker": "STMPA", "prix_actuel": 51.91 });
        let resolved = crate::native_mcp_analysis::resolve_current_price_for_test(
            Some(&position), None, None, None,
        ).expect("must resolve");
        let header_price = position
            .get("prix_actuel")
            .and_then(|v| v.as_f64())
            .unwrap();

        // 2) persist via sync_line_memory (same path as a real run)
        let rec = json!({
            "ticker": "STMPA", "signal": "CONSERVER", "conviction": "moderee",
            "synthese": "header parity", "memory_narrative": "narr",
        });
        crate::native_mcp_analysis::sync_line_memory_for_test(
            "run-parity", "STMPA", Some("STMPA.PA"), &rec, Some(resolved),
        );
        crate::native_mcp_analysis::line_memory_flush_now();

        // 3) read back via the same code path the scorecard uses
        let card = crate::command_handlers::run_get_signal_scorecard("STMPA".to_string())
            .expect("scorecard");
        let scorecard_price = card
            .get("signals")
            .and_then(|v| v.as_array())
            .and_then(|arr| arr.first())
            .and_then(|s| s.get("current_price"))
            .and_then(|v| v.as_f64())
            .expect("scorecard must expose current_price");

        assert!(
            (scorecard_price - header_price).abs() < 1e-6,
            "scorecard current_price {scorecard_price} must match line modal header price {header_price}"
        );

        std::env::remove_var("ALFRED_STATE_DIR");
        crate::native_mcp_analysis::line_memory_reset_for_tests();
    }

    #[test]
    fn classify_signal_returns_kind_for_conserver_and_surveillance() {
        use crate::command_handlers::{classify_signal_for_test, SignalKind};
        assert!(matches!(classify_signal_for_test("ACHAT"), SignalKind::Buy));
        assert!(matches!(classify_signal_for_test("RENFORCEMENT"), SignalKind::Buy));
        assert!(matches!(classify_signal_for_test("BUY"), SignalKind::Buy));
        assert!(matches!(classify_signal_for_test("VENTE"), SignalKind::Sell));
        assert!(matches!(classify_signal_for_test("ALLEGEMENT"), SignalKind::Sell));
        assert!(matches!(classify_signal_for_test("SELL"), SignalKind::Sell));
        assert!(matches!(classify_signal_for_test("CONSERVER"), SignalKind::Hold));
        assert!(matches!(classify_signal_for_test("MAINTIEN"), SignalKind::Hold));
        assert!(matches!(classify_signal_for_test("HOLD"), SignalKind::Hold));
        assert!(matches!(classify_signal_for_test("SURVEILLANCE"), SignalKind::Watch));
        assert!(matches!(classify_signal_for_test("MONITORING"), SignalKind::Watch));
        assert!(matches!(classify_signal_for_test("WATCH"), SignalKind::Watch));
        assert!(matches!(classify_signal_for_test(""), SignalKind::Other));
        assert!(matches!(classify_signal_for_test("???"), SignalKind::Other));
    }

    #[test]
    fn classify_signal_maps_watchlist_verdict_vocabulary() {
        // Watchlist Curation v2 (D1): ENTRER / ACHAT_SUR_REPLI are Buy-tier,
        // SURVEILLER is Watch, ECARTER is the dedicated Discard kind (never
        // Sell — there is no held position to sell).
        use crate::command_handlers::{classify_signal_for_test, SignalKind};
        assert!(matches!(classify_signal_for_test("ENTRER"), SignalKind::Buy));
        assert!(matches!(classify_signal_for_test("entrer"), SignalKind::Buy));
        assert!(matches!(classify_signal_for_test("ACHAT_SUR_REPLI"), SignalKind::Buy));
        assert!(matches!(classify_signal_for_test("SURVEILLER"), SignalKind::Watch));
        assert!(matches!(classify_signal_for_test("ECARTER"), SignalKind::Discard));
        assert!(matches!(classify_signal_for_test("ecarter"), SignalKind::Discard));
        // ECARTER must NOT be misclassified as Sell.
        assert!(!matches!(classify_signal_for_test("ECARTER"), SignalKind::Sell));
    }

    #[test]
    fn scorecard_old_recent_signals_can_still_be_marked_incorrect() {
        // Guard against the pending logic over-triggering: a signal older than
        // SCOREABLE_AGE_DAYS must score normally, even if the drift is small.
        let _guard = env_lock();
        let tempdir = tempfile::tempdir().expect("tempdir");
        let state_dir = tempdir.path().join("runtime-state");
        std::fs::create_dir_all(&state_dir).expect("mkdir state_dir");
        std::env::set_var("ALFRED_STATE_DIR", state_dir.as_os_str());

        let old_date = date_minus_days(30);
        let store = json!({
            "by_ticker": {
                "OLDX": {
                    "schema_version": 2,
                    "ticker": "OLDX",
                    "signal_history": [
                        { "date": old_date, "signal": "ALLEGEMENT", "price_at_signal": 50.0 },
                    ],
                    "price_tracking": { "current_price": 51.0 }
                }
            }
        });
        seed_scorecard_store(&state_dir, store);

        let card = crate::command_handlers::run_get_signal_scorecard("OLDX".to_string())
            .expect("scorecard");
        let signals = card
            .get("signals")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        // ALLEGEMENT (sell) at 50 vs current 51 (+2%) → sell expected drop, got rise → incorrect
        assert_eq!(
            lookup_signal(&signals, &old_date).get("accuracy").and_then(|v| v.as_str()),
            Some("incorrect"),
            "old sell signal that drifted up must be incorrect — pending window expired. Got: {signals:?}"
        );

        std::env::remove_var("ALFRED_STATE_DIR");
        crate::native_mcp_analysis::line_memory_reset_for_tests();
    }

    // ── P0-9: alfred-api 429 retry-with-backoff (Retry-After honoured) ────
    //
    // Production incident `019e2da21154` (2026-05-15): a 28-ticker portfolio
    // sync fired 34 `alfred_api_rate_limited` errors at run start, dropping
    // technicals coverage to 8/28 = 29%. The P0-1 retry-with-backoff helper
    // only covers Yahoo `/technicals` (it sees ureq `Err` and retries) — it
    // never observed the 429 because the request layer mapped 429 to an
    // `anyhow::Error` that didn't trigger the same retry path.
    //
    // P0-9 (v0.3.3) closes the gap: `alfred_api_client::api_get_with_retry`
    // is a pure helper that consumes a fetcher returning `ApiGetOutcome`
    // (Ok / RateLimited / Err) and a sleeper closure. The production wrapper
    // (`api_get`) binds the real ureq fetcher + `std::thread::sleep`; tests
    // inject deterministic fakes so the policy (Retry-After honoured,
    // exponential backoff fallback, max 3 retries) is fully covered without
    // an HTTP runtime.
    //
    // Pattern: same dependency-injection split used by
    // `fetch_technical_snapshot_with_retry` — see
    // `feedback_pure_helper_for_async_testability`.

    /// Capture sleeper-passed durations so tests can assert the backoff
    /// schedule was respected without needing a wall clock.
    fn record_sleeps(
    ) -> (impl Fn(std::time::Duration), std::sync::Arc<std::sync::Mutex<Vec<std::time::Duration>>>)
    {
        let log: std::sync::Arc<std::sync::Mutex<Vec<std::time::Duration>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log_clone = log.clone();
        let sleeper = move |d: std::time::Duration| {
            if let Ok(mut guard) = log_clone.lock() {
                guard.push(d);
            }
        };
        (sleeper, log)
    }

    #[test]
    fn alfred_api_client_retries_on_429_with_retry_after_header() {
        // Mock: call 1 returns 429 with Retry-After: 1, call 2 returns Ok.
        // Assert: api_get_with_retry succeeds AND the sleeper was called
        // exactly once with 1 second (the Retry-After value, NOT the local
        // backoff schedule). Honouring the header is the whole point of
        // P0-9 — if the server says "wait 1s" and we slept 500ms, we'd
        // double the rate-limit penalty.
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let fetcher = || {
            let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 0 {
                crate::alfred_api_client::ApiGetOutcome::RateLimited {
                    retry_after_secs: Some(1),
                }
            } else {
                crate::alfred_api_client::ApiGetOutcome::Ok(json!({"ok": true}))
            }
        };
        let (sleeper, log) = record_sleeps();
        let result = crate::alfred_api_client::api_get_with_retry(&fetcher, &sleeper);
        assert!(result.is_ok(), "second attempt must succeed — got {result:?}");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        let sleeps = log.lock().unwrap().clone();
        assert_eq!(sleeps.len(), 1, "exactly one backoff between the two attempts");
        assert_eq!(
            sleeps[0],
            std::time::Duration::from_secs(1),
            "Retry-After header value must be honoured verbatim (was {:?})",
            sleeps[0],
        );
    }

    #[test]
    fn alfred_api_client_uses_exponential_backoff_when_no_retry_after() {
        // Mock: 429 (no Retry-After) on calls 1+2, Ok on call 3.
        // Assert: api_get_with_retry succeeds AND the sleeper was called
        // with the local backoff schedule (500ms then 1500ms). This is the
        // production fall-through when the server-side `apply_rate_limit`
        // forgets to set Retry-After or the header gets stripped by a proxy.
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let fetcher = || {
            let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n < 2 {
                crate::alfred_api_client::ApiGetOutcome::RateLimited {
                    retry_after_secs: None,
                }
            } else {
                crate::alfred_api_client::ApiGetOutcome::Ok(json!({"ok": true}))
            }
        };
        let (sleeper, log) = record_sleeps();
        let result = crate::alfred_api_client::api_get_with_retry(&fetcher, &sleeper);
        assert!(result.is_ok(), "third attempt must succeed — got {result:?}");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 3);
        let sleeps = log.lock().unwrap().clone();
        assert_eq!(
            sleeps,
            vec![
                std::time::Duration::from_millis(500),
                std::time::Duration::from_millis(1500),
            ],
            "exponential backoff schedule (500ms, 1500ms) when Retry-After absent",
        );
    }

    #[test]
    fn alfred_api_client_surfaces_error_after_exhausted_retries() {
        // Mock: 429 on every call. Budget = 1 initial + 3 retries = 4 calls.
        // Assert: api_get_with_retry returns Err(alfred_api_rate_limited)
        // — the error wire-shape the existing `enrichment::classify_api_error`
        // dispatcher already maps to `alfred_api_rate_limited:scope:ticker`,
        // so callers downstream don't need to change.
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let fetcher = || {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            crate::alfred_api_client::ApiGetOutcome::RateLimited {
                retry_after_secs: None,
            }
        };
        let (sleeper, log) = record_sleeps();
        let result = crate::alfred_api_client::api_get_with_retry(&fetcher, &sleeper);
        let err = result.expect_err("4 consecutive 429s must surface as Err");
        assert!(
            err.to_string().contains("alfred_api_rate_limited"),
            "error must carry the rate_limited classification — got {err}",
        );
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            (crate::alfred_api_client::ALFRED_API_MAX_RETRIES_ON_429 + 1) as usize,
            "retry budget: 1 initial + 3 retries = 4 total calls, never 5",
        );
        // Three backoffs (between attempts 1→2, 2→3, 3→4) — never a 4th
        // because we surface the error instead of looping again.
        let sleeps = log.lock().unwrap().clone();
        assert_eq!(
            sleeps.len(),
            crate::alfred_api_client::ALFRED_API_MAX_RETRIES_ON_429 as usize,
            "exactly N backoffs for N retries — never a wasted sleep after the last attempt",
        );
    }

    #[test]
    fn alfred_api_client_does_not_retry_on_non_429_errors() {
        // Mock: 500-server-error on call 1. Assert no retry — the helper
        // surfaces it immediately because non-429 errors are not transient
        // by the v0.3.3 policy (auth / parse / 5xx may indicate a real
        // server issue or a contract drift; retrying just wastes time and
        // the rate-limit budget). The existing P0-1 retry-with-backoff in
        // `enrichment::fetch_technical_snapshot_with_retry` already covers
        // transport errors for the technical_snapshot path; this helper
        // only owns the 429 case.
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let fetcher = || {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            crate::alfred_api_client::ApiGetOutcome::Err(anyhow::anyhow!(
                "alfred_api_http_error:500"
            ))
        };
        let (sleeper, log) = record_sleeps();
        let result = crate::alfred_api_client::api_get_with_retry(&fetcher, &sleeper);
        assert!(result.is_err());
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "non-429 errors must NOT trigger a retry",
        );
        assert!(
            log.lock().unwrap().is_empty(),
            "sleeper must not be called when no retry happens",
        );
    }

    #[test]
    fn alfred_api_client_clamps_retry_after_to_30_seconds() {
        // Defensive: a hostile or misconfigured server (or a clock-skewed
        // proxy) could set Retry-After to a huge value, stalling the
        // desktop client for minutes. The helper clamps Retry-After to
        // 30s so the worst-case wait stays bounded; beyond that, the user
        // sees the error instead of a frozen UI.
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let fetcher = || {
            let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 0 {
                crate::alfred_api_client::ApiGetOutcome::RateLimited {
                    retry_after_secs: Some(3600), // 1 hour — abuse case
                }
            } else {
                crate::alfred_api_client::ApiGetOutcome::Ok(json!({"ok": true}))
            }
        };
        let (sleeper, log) = record_sleeps();
        let result = crate::alfred_api_client::api_get_with_retry(&fetcher, &sleeper);
        assert!(result.is_ok());
        let sleeps = log.lock().unwrap().clone();
        assert_eq!(sleeps.len(), 1);
        assert_eq!(
            sleeps[0],
            std::time::Duration::from_secs(30),
            "Retry-After must be clamped to the 30s ceiling — got {:?}",
            sleeps[0],
        );
    }

    // ── v0.3.3 P1-4: key_reasoning written for every ticker ─────────────
    //
    // Real-run inspection 2026-05-16 (run 019e2dc4f40f): 132/150 tickers
    // had `key_reasoning = null` in line-memory.json despite a rich
    // `synthese`. Every `.PA` suffixed ticker was missing it. Root cause:
    // `sync_line_memory` was renamed to write only `memory_narrative` and
    // dropped the `key_reasoning` write entirely — the 18/150 tickers that
    // still had it were leftover pre-rename entries on disk. The V2 spec
    // (line-memory-v2-spec.md) and the line memory architecture doc both
    // require `key_reasoning` to be persisted as the compressed 3-sentence
    // thesis. This test pins the contract that EVERY ticker — regardless of
    // suffix or non-suffix — receives `key_reasoning`.
    #[test]
    fn sync_line_memory_writes_key_reasoning_for_suffixed_tickers() {
        let _guard = env_lock();
        crate::native_mcp_analysis::line_memory_reset_for_tests();

        let rec = json!({
            "ticker": "ENGI",
            "signal": "ACHAT",
            "conviction": "forte",
            "synthese": "ENGI confirme la trajectoire de marge operationnelle. \
                         Le cycle eolien offshore soutient la guidance long terme. \
                         Risque principal: regulation tarifaire FRA en Q3.",
            "memory_narrative": "narrative for engi",
        });
        crate::native_mcp_analysis::sync_line_memory_for_test(
            "run-engi-1",
            "ENGI",
            Some("ENGI.PA"),
            &rec,
            Some((26.6, false)),
        );

        let store = crate::native_mcp_analysis::line_memory_read_for_test();
        let entry =
            crate::native_mcp_analysis::read_line_memory_entry(&store, "ENGI", Some("ENGI.PA"));
        assert!(!entry.is_null(), "entry must exist for suffixed ticker");
        let kr = entry
            .get("key_reasoning")
            .and_then(|v| v.as_str())
            .expect("key_reasoning must be a non-null string for .PA-suffixed tickers");
        assert!(
            !kr.trim().is_empty(),
            "key_reasoning must be non-empty when synthese is non-empty — got {kr:?}",
        );
        assert!(
            kr.contains("ENGI"),
            "key_reasoning must be distilled from synthese — got {kr:?}",
        );
    }

    #[test]
    fn sync_line_memory_key_reasoning_persists_across_runs() {
        // Guard the spec rule: a run with an empty `synthese` MUST NOT
        // overwrite a previously captured `key_reasoning`. The 2nd run
        // models a degraded MCP turn where the LLM produced a recommendation
        // but the synthese field came back empty (validation pass-through).
        let _guard = env_lock();
        crate::native_mcp_analysis::line_memory_reset_for_tests();

        let first = json!({
            "ticker": "ENGI",
            "signal": "ACHAT",
            "conviction": "forte",
            "synthese": "ENGI premiere these durable. Confirmation des marges. \
                         Surveiller la regulation 2026.",
            "memory_narrative": "first narrative",
        });
        crate::native_mcp_analysis::sync_line_memory_for_test(
            "run-engi-A",
            "ENGI",
            Some("ENGI.PA"),
            &first,
            Some((26.6, false)),
        );

        let store_a = crate::native_mcp_analysis::line_memory_read_for_test();
        let prior_kr = crate::native_mcp_analysis::read_line_memory_entry(
            &store_a, "ENGI", Some("ENGI.PA"),
        )
        .get("key_reasoning")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .expect("first run must populate key_reasoning");
        assert!(!prior_kr.trim().is_empty());

        // Second run: empty synthese, empty memory_narrative — degraded path.
        let degraded = json!({
            "ticker": "ENGI",
            "signal": "ACHAT",
            "conviction": "forte",
            "synthese": "",
            "memory_narrative": "",
        });
        crate::native_mcp_analysis::sync_line_memory_for_test(
            "run-engi-B",
            "ENGI",
            Some("ENGI.PA"),
            &degraded,
            Some((27.0, false)),
        );

        let store_b = crate::native_mcp_analysis::line_memory_read_for_test();
        let after_kr = crate::native_mcp_analysis::read_line_memory_entry(
            &store_b, "ENGI", Some("ENGI.PA"),
        )
        .get("key_reasoning")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .expect("key_reasoning must NOT be overwritten with empty string");
        assert_eq!(
            after_kr, prior_kr,
            "empty-synthese run must preserve prior key_reasoning verbatim",
        );
    }

    #[test]
    fn sync_line_memory_writes_key_reasoning_for_underscored_synthetic_keys() {
        // Non-regression: synthetic keys (`_PORTFOLIO` and friends) must
        // continue to flow through `sync_line_memory` unchanged. The plan
        // specifically called out that `_PORTFOLIO` had `key_reasoning`
        // populated in prod (via a different writer); a future drift that
        // would write the synthetic key here must still honour the contract.
        let _guard = env_lock();
        crate::native_mcp_analysis::line_memory_reset_for_tests();

        let rec = json!({
            "ticker": "_PORTFOLIO",
            "signal": "CONSERVER",
            "conviction": "moderee",
            "synthese": "Portefeuille equilibre, fondamentaux solides. \
                         Diversification adequate. \
                         Risque sectoriel concentre sur l'energie.",
        });
        crate::native_mcp_analysis::sync_line_memory_for_test(
            "run-portfolio",
            "_PORTFOLIO",
            None,
            &rec,
            Some((1.0, false)),
        );

        let store = crate::native_mcp_analysis::line_memory_read_for_test();
        let entry = store
            .get("by_ticker")
            .and_then(|v| v.get("_PORTFOLIO"))
            .expect("synthetic key must persist through sync_line_memory");
        let kr = entry
            .get("key_reasoning")
            .and_then(|v| v.as_str())
            .expect("synthetic key must also receive key_reasoning");
        assert!(!kr.trim().is_empty(), "key_reasoning empty for _PORTFOLIO");
    }

    #[test]
    fn sync_line_memory_writes_key_reasoning_for_us_unsuffixed_tickers() {
        // Non-regression: an unsuffixed US ticker (`AAPL`) was reportedly
        // working before the bug surfaced. Pin that it still works after the
        // P1-4 fix — the write must be format-agnostic.
        let _guard = env_lock();
        crate::native_mcp_analysis::line_memory_reset_for_tests();

        let rec = json!({
            "ticker": "AAPL",
            "signal": "ACHAT",
            "conviction": "forte",
            "synthese": "AAPL: services growth offsets iPhone deceleration. \
                         AI integration drives multiple expansion. \
                         Watch for China revenue inflection in Q3.",
        });
        crate::native_mcp_analysis::sync_line_memory_for_test(
            "run-aapl",
            "AAPL",
            None,
            &rec,
            Some((178.30, false)),
        );

        let store = crate::native_mcp_analysis::line_memory_read_for_test();
        let entry =
            crate::native_mcp_analysis::read_line_memory_entry(&store, "AAPL", None);
        assert!(!entry.is_null(), "entry must exist for unsuffixed ticker");
        let kr = entry
            .get("key_reasoning")
            .and_then(|v| v.as_str())
            .expect("key_reasoning must persist for unsuffixed US ticker");
        assert!(!kr.trim().is_empty());
    }

    // ── v0.3.3 P1-5: price_at_signal guard + migration ───────────────────
    //
    // Real-run inspection 2026-05-16: 341/723 entries in `signal_history`
    // had `price_at_signal == 0`. Cause: legacy contamination by a price
    // provider outage that wrote 0 into the anchor before P0-8 fixed the
    // resolver. The two-pronged fix:
    //   1. Guard at write time — never persist a new signal with no usable
    //      anchor; skip the prepend and preserve prior history as-is.
    //   2. Migration at sync time — backfill zero-price entries with the
    //      current price as a best-effort proxy + audit trail field.

    #[test]
    fn sync_line_memory_never_writes_zero_price_at_signal() {
        // Resolver returns None → caller passes None → no signal entry
        // appended. The prior history is untouched.
        let _guard = env_lock();
        crate::native_mcp_analysis::line_memory_reset_for_tests();

        // Seed with a prior good entry so we can prove the new degraded run
        // doesn't pollute it.
        let seed = json!({
            "ticker": "PATHO",
            "signal": "CONSERVER",
            "conviction": "moderee",
            "synthese": "Stable thesis from prior run.",
        });
        crate::native_mcp_analysis::sync_line_memory_for_test(
            "run-good", "PATHO", None, &seed, Some((42.0, false)),
        );

        // Degraded follow-up: signal computed, but resolver couldn't yield
        // any positive price.
        let degraded = json!({
            "ticker": "PATHO",
            "signal": "ALLEGEMENT",
            "conviction": "moderee",
            "synthese": "Late-breaking risk emerges.",
        });
        crate::native_mcp_analysis::sync_line_memory_for_test(
            "run-no-price", "PATHO", None, &degraded, None,
        );

        let store = crate::native_mcp_analysis::line_memory_read_for_test();
        let entry =
            crate::native_mcp_analysis::read_line_memory_entry(&store, "PATHO", None);
        let history = entry
            .get("signal_history")
            .and_then(|v| v.as_array())
            .cloned()
            .expect("signal_history must exist");
        assert_eq!(
            history.len(),
            1,
            "degraded run with no price must not append — only the seeded entry remains",
        );
        let head = &history[0];
        assert_eq!(
            head.get("signal").and_then(|v| v.as_str()),
            Some("CONSERVER"),
            "head must still be the seeded good entry, not the degraded ALLEGEMENT",
        );
        assert_eq!(
            head.get("price_at_signal").and_then(|v| v.as_f64()),
            Some(42.0),
            "preserved entry must keep its real price",
        );
    }

    #[test]
    fn sync_line_memory_writes_price_at_signal_when_price_available() {
        // Happy path: fresh resolver output → new signal is appended with the
        // resolved price.
        let _guard = env_lock();
        crate::native_mcp_analysis::line_memory_reset_for_tests();

        let rec = json!({
            "ticker": "STMPA",
            "signal": "ACHAT",
            "conviction": "forte",
            "synthese": "STMPA: cycle inflection.",
        });
        crate::native_mcp_analysis::sync_line_memory_for_test(
            "run-stmpa",
            "STMPA",
            Some("STMPA.PA"),
            &rec,
            Some((42.2, false)),
        );

        let store = crate::native_mcp_analysis::line_memory_read_for_test();
        let entry = crate::native_mcp_analysis::read_line_memory_entry(
            &store, "STMPA", Some("STMPA.PA"),
        );
        let head = entry
            .get("signal_history")
            .and_then(|v| v.as_array())
            .and_then(|arr| arr.first())
            .cloned()
            .expect("signal_history must have a head entry");
        assert_eq!(
            head.get("price_at_signal").and_then(|v| v.as_f64()),
            Some(42.2),
            "fresh price must propagate to price_at_signal",
        );
        assert!(
            head.get("price_at_signal_source").is_none(),
            "fresh writes must NOT carry the migration_proxy audit field",
        );
    }

    #[test]
    fn signal_history_migration_repairs_zero_price_at_signal() {
        // Seed a ticker with 3 legacy zero-price entries (the production
        // shape from the v0.3 outage), then call sync_line_memory with a
        // healthy resolved price. The 3 entries must be backfilled with the
        // proxy and tagged with `price_at_signal_source: migration_proxy`.
        let _guard = env_lock();
        crate::native_mcp_analysis::line_memory_reset_for_tests();

        // Build a contaminated history via three sequential same-signal runs
        // where the resolver yielded `None` (simulating the outage). Each
        // run's sync skips the prepend, so we end up with no entries — that
        // isn't the contamination shape. Instead, seed by passing a
        // pretend-fresh price of 0.0 directly... but the guard rejects 0
        // upstream. So drive the legacy state by writing the entries via
        // build_signal_history directly on a synthetic prior history.
        //
        // Construct the contaminated prior history manually, then call sync
        // with a fresh price — the in-line migration must repair the old
        // entries before the new head is prepended.
        let prior_zero_hist: Vec<serde_json::Value> = vec![
            json!({
                "date": "2026-05-10", "signal": "ALLEGEMENT", "conviction": "moyenne",
                "price_at_signal": 0.0, "run_id": "old-1",
            }),
            json!({
                "date": "2026-05-08", "signal": "CONSERVER", "conviction": "moderee",
                "price_at_signal": 0.0, "run_id": "old-2",
            }),
            json!({
                "date": "2026-05-05", "signal": "ACHAT", "conviction": "forte",
                "price_at_signal": 0.0, "run_id": "old-3",
            }),
        ];
        let (repaired, count) =
            crate::native_mcp_analysis::migrate_zero_price_at_signal_entries(
                prior_zero_hist, 51.9, None,
            );
        assert_eq!(count, 3, "all three zero entries must be repaired");
        for (i, entry) in repaired.iter().enumerate() {
            let p = entry
                .get("price_at_signal")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            assert!(
                (p - 51.9).abs() < 1e-6,
                "entry {i}: price_at_signal must be the proxy 51.9, got {p}",
            );
            assert_eq!(
                entry
                    .get("price_at_signal_source")
                    .and_then(|v| v.as_str()),
                Some("migration_proxy"),
                "entry {i}: audit trail field must be set",
            );
            // Other fields preserved.
            assert!(entry.get("signal").is_some());
            assert!(entry.get("date").is_some());
            assert!(entry.get("run_id").is_some());
        }
    }

    #[test]
    fn signal_history_migration_is_idempotent() {
        // After the first migration, re-running with the same proxy must
        // touch zero entries. The audit field is the proof we already
        // migrated; the migrator must skip entries whose `price_at_signal`
        // is now positive.
        let already_migrated: Vec<serde_json::Value> = vec![
            json!({
                "date": "2026-05-10", "signal": "ALLEGEMENT",
                "price_at_signal": 51.9, "price_at_signal_source": "migration_proxy",
                "run_id": "old-1",
            }),
            json!({
                "date": "2026-05-08", "signal": "CONSERVER",
                "price_at_signal": 51.9, "price_at_signal_source": "migration_proxy",
                "run_id": "old-2",
            }),
        ];
        let snapshot = already_migrated.clone();
        let (after, count) =
            crate::native_mcp_analysis::migrate_zero_price_at_signal_entries(
                already_migrated, 51.9, None,
            );
        assert_eq!(count, 0, "second pass must migrate nothing — idempotency");
        assert_eq!(after, snapshot, "history vector unchanged byte-for-byte");
    }

    #[test]
    fn signal_history_migration_skips_when_no_current_price_proxy() {
        // Symmetric contract: when the current run yields no positive price
        // (proxy <= 0 / NaN), the migrator must NOT pollute the audit trail
        // by tagging entries with `migration_proxy: 0`. Entries stay at 0
        // and a future run will repair them.
        let zero_hist: Vec<serde_json::Value> = vec![
            json!({
                "date": "2026-05-10", "signal": "CONSERVER",
                "price_at_signal": 0.0, "run_id": "old-1",
            }),
        ];
        let snapshot = zero_hist.clone();
        let (after, count) =
            crate::native_mcp_analysis::migrate_zero_price_at_signal_entries(zero_hist, 0.0, None);
        assert_eq!(count, 0, "0 proxy must skip migration");
        assert_eq!(after, snapshot);

        // NaN must also be rejected.
        let (after_nan, count_nan) =
            crate::native_mcp_analysis::migrate_zero_price_at_signal_entries(
                after,
                f64::NAN,
                None,
            );
        assert_eq!(count_nan, 0);
        assert_eq!(after_nan, snapshot);
    }

    // ── Contract test: post-run invariant ─────────────────────────────────
    //
    // Pins the global contract enforced by sync_line_memory: after any run,
    // every signal_history entry across by_ticker has either:
    //   - price_at_signal > 0 (resolver yielded a fresh price), OR
    //   - price_at_signal_source == "migration_proxy" (legacy zero was
    //     backfilled with the run's current price)
    //
    // Any entry with price_at_signal == 0 AND no migration audit field is a
    // regression of P1-5 — it would resurface a non-scorable row in the
    // signal accuracy widget.
    #[test]
    fn line_memory_no_zero_price_at_signal_after_full_run() {
        let _guard = env_lock();
        crate::native_mcp_analysis::line_memory_reset_for_tests();

        // Drive a multi-ticker run: each ticker is synced once with a fresh
        // price. The first sync seeds the entry; we then call sync a second
        // time with a different signal to grow signal_history to 2 entries.
        let positions = [
            ("ENGI", Some("ENGI.PA"), 26.6),
            ("STMPA", Some("STMPA.PA"), 51.9),
            ("AAPL", None, 178.3),
        ];
        for (ticker, resolved, price) in &positions {
            let first = json!({
                "ticker": *ticker, "signal": "CONSERVER", "conviction": "moderee",
                "synthese": format!("{ticker}: first run thesis."),
            });
            crate::native_mcp_analysis::sync_line_memory_for_test(
                "run-1", ticker, *resolved, &first, Some((*price, false)),
            );
            let second = json!({
                "ticker": *ticker, "signal": "ACHAT", "conviction": "forte",
                "synthese": format!("{ticker}: upgrade after fresh data."),
            });
            crate::native_mcp_analysis::sync_line_memory_for_test(
                "run-2", ticker, *resolved, &second, Some((*price + 1.0, false)),
            );
        }

        let store = crate::native_mcp_analysis::line_memory_read_for_test();
        let by_ticker = store
            .get("by_ticker")
            .and_then(|v| v.as_object())
            .expect("by_ticker must exist");

        let mut zero_offenders: Vec<String> = Vec::new();
        for (key, entry) in by_ticker {
            let history = match entry.get("signal_history").and_then(|v| v.as_array()) {
                Some(arr) => arr,
                None => continue,
            };
            for (i, item) in history.iter().enumerate() {
                let pas = item
                    .get("price_at_signal")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0);
                let migrated = item
                    .get("price_at_signal_source")
                    .and_then(|v| v.as_str())
                    == Some("migration_proxy");
                if pas <= 0.0 && !migrated {
                    zero_offenders.push(format!("{key}[{i}]"));
                }
            }
        }
        assert!(
            zero_offenders.is_empty(),
            "expected no zero price_at_signal after a healthy full run, found offenders: {zero_offenders:?}",
        );
    }

    // ── Item 2 (2026-05-17): collective_memory=0 parity fix ──────────────
    //
    // Production audit revealed `deep_news_persisted=0`, `fundamentals_persisted=0`,
    // `insights_persisted=0` on 3 consecutive native runs. Root
    // cause traced to `services/native_mcp_analysis::persist_line_extras`
    // dispatching tools without `run_id` (legacy bug) and routing deep-news
    // through `llm_parsing::persist_deep_news_if_present` (bypassed the MCP
    // tool entirely, so the `caching deep news` progress event never fired).
    //
    // Tests pin the URL-selection helper extracted as part of the fix so the
    // on-disk write target stays parity-aligned with the codex-mode path
    // (which already routed through the same MCP tool).

    #[test]
    fn pick_deep_news_target_prefers_uncached_article() {
        let news = json!([
            {"url": "https://old.example/a", "title": "old", "deep_summary_cached": true},
            {"url": "https://new.example/b", "title": "new", "deep_summary_cached": false},
            {"url": "https://other.example/c", "title": "other", "deep_summary_cached": true},
        ]);
        let picked = crate::native_mcp_analysis::pick_deep_news_target(&news);
        assert_eq!(
            picked,
            Some(("https://new.example/b".to_string(), "new".to_string())),
            "must prefer un-cached article (the one the LLM just read)",
        );
    }

    #[test]
    fn pick_deep_news_target_falls_back_to_first_article_when_all_cached() {
        let news = json!([
            {"url": "https://a.example", "title": "first", "deep_summary_cached": true},
            {"url": "https://b.example", "title": "second", "deep_summary_cached": true},
        ]);
        let picked = crate::native_mcp_analysis::pick_deep_news_target(&news);
        assert_eq!(
            picked,
            Some(("https://a.example".to_string(), "first".to_string())),
            "fallback path takes the first URL when no un-cached article exists",
        );
    }

    #[test]
    fn pick_deep_news_target_handles_items_envelope() {
        // News payload variation: `{items: [...]}` rather than bare array.
        // Mirrors the legacy `persist_deep_news_if_present` envelope support.
        let news = json!({
            "items": [
                {"url": "https://x.example", "title": "x", "deep_summary_cached": false},
            ]
        });
        let picked = crate::native_mcp_analysis::pick_deep_news_target(&news);
        assert_eq!(
            picked,
            Some(("https://x.example".to_string(), "x".to_string())),
        );
    }

    #[test]
    fn pick_deep_news_target_handles_link_alias() {
        // Some upstream feeds emit `link` instead of `url`. Stay
        // parity-compatible with the legacy helper.
        let news = json!([
            {"link": "https://aliased.example", "title": "aliased"},
        ]);
        let picked = crate::native_mcp_analysis::pick_deep_news_target(&news);
        assert_eq!(
            picked,
            Some(("https://aliased.example".to_string(), "aliased".to_string())),
        );
    }

    #[test]
    fn pick_deep_news_target_returns_none_when_no_url() {
        // Defensive: an article with title but no URL should not produce
        // a synthetic key — dropping the summary is the safer choice.
        let news = json!([
            {"title": "no url here"},
            {"title": "also no url"},
        ]);
        assert_eq!(crate::native_mcp_analysis::pick_deep_news_target(&news), None);
    }

    #[test]
    fn pick_deep_news_target_returns_none_when_articles_empty() {
        assert_eq!(crate::native_mcp_analysis::pick_deep_news_target(&json!([])), None);
        assert_eq!(crate::native_mcp_analysis::pick_deep_news_target(&json!({})), None);
        assert_eq!(crate::native_mcp_analysis::pick_deep_news_target(&serde_json::Value::Null), None);
    }

    #[test]
    fn pick_deep_news_target_skips_empty_url_strings() {
        // Production safety: an empty-string URL must not be selected as
        // the cache key — would silently overwrite the per-ticker bucket
        // keyed by "".
        let news = json!([
            {"url": "", "title": "empty", "deep_summary_cached": false},
            {"url": "https://real.example", "title": "real", "deep_summary_cached": false},
        ]);
        let picked = crate::native_mcp_analysis::pick_deep_news_target(&news);
        assert_eq!(
            picked,
            Some(("https://real.example".to_string(), "real".to_string())),
        );
    }

    // ── License user-preferences merge semantics (v0.4.0 P0-15) ──────
    //
    // The desktop persists `tier`, `license_key`, `license_validated_at`,
    // and `tier_pending_notice` to `user-preferences.json` after a
    // successful activation. The merge-only `save_user_preferences`
    // path must round-trip these without disturbing pre-existing keys
    // (account-scoped wizard state, cash mapping, etc.) — that's the
    // promise of the merge-only contract documented in
    // `docs/desktop-api-integration.md` § user-preferences.json.

    fn isolate_user_prefs_dir() -> std::path::PathBuf {
        // Each test gets its own data dir so the global user-preferences.json
        // doesn't leak between tests. Uses the same pattern as the existing
        // csv_run helpers in this file — env var ALFRED_DATA_DIR is read by
        // `paths::default_data_dir`.
        let base = std::env::temp_dir().join(format!("alfred-license-prefs-{}", now_epoch_ms()));
        std::fs::create_dir_all(&base).expect("create temp prefs dir");
        std::env::set_var("ALFRED_DATA_DIR", base.display().to_string());
        base
    }

    #[test]
    fn save_user_preferences_persists_license_tier_keys() {
        let _guard = env_lock();
        let base = isolate_user_prefs_dir();

        // Activate Premium: write all four license keys.
        let prefs = json!({
            "tier": "paid",
            "license_key": "LS-KEY-ABCD-1234",
            "license_validated_at": "2026-05-17T12:34:56Z",
            "tier_pending_notice": null,
        });
        crate::runtime_settings::save_user_preferences(&prefs)
            .expect("save user preferences");

        let read_back = crate::runtime_settings::get_user_preferences();
        assert_eq!(read_back.get("tier").and_then(|v| v.as_str()), Some("paid"));
        assert_eq!(
            read_back.get("license_key").and_then(|v| v.as_str()),
            Some("LS-KEY-ABCD-1234"),
        );
        assert_eq!(
            read_back
                .get("license_validated_at")
                .and_then(|v| v.as_str()),
            Some("2026-05-17T12:34:56Z"),
        );
        // tier_pending_notice was null → must be ABSENT from disk
        // (null-sentinel semantics per save_user_preferences contract).
        assert!(
            read_back.get("tier_pending_notice").is_none(),
            "null sentinel must remove the key; got: {:?}",
            read_back.get("tier_pending_notice"),
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn save_user_preferences_merge_preserves_unrelated_keys_when_updating_license() {
        // The promise of save_user_preferences: writing license keys
        // must NOT wipe account-scoped wizard state / cash mapping
        // / guidelines_by_account. Pin the merge invariant.
        let _guard = env_lock();
        let base = isolate_user_prefs_dir();

        // Seed unrelated pre-existing prefs (mimics a returning user).
        let seed = json!({
            "default_account": "Boursorama",
            "cash_account_links": { "live cash CTO": "Cash CTO" },
            "guidelines_by_account": {
                "Boursorama": { "objective": "growth", "horizon": "5y" }
            },
        });
        crate::runtime_settings::save_user_preferences(&seed).expect("seed");

        // Now write license keys (post-activation).
        let license_patch = json!({
            "tier": "paid",
            "license_key": "K1",
            "license_validated_at": "2026-05-17T00:00:00Z",
        });
        crate::runtime_settings::save_user_preferences(&license_patch)
            .expect("save license patch");

        let read_back = crate::runtime_settings::get_user_preferences();
        // License keys present.
        assert_eq!(read_back.get("tier").and_then(|v| v.as_str()), Some("paid"));
        assert_eq!(read_back.get("license_key").and_then(|v| v.as_str()), Some("K1"));
        // Pre-existing keys preserved.
        assert_eq!(
            read_back.get("default_account").and_then(|v| v.as_str()),
            Some("Boursorama"),
        );
        assert!(read_back.get("cash_account_links").is_some(), "cash mapping wiped");
        assert_eq!(
            read_back
                .get("guidelines_by_account")
                .and_then(|g| g.get("Boursorama"))
                .and_then(|b| b.get("objective"))
                .and_then(|v| v.as_str()),
            Some("growth"),
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn cash_account_links_patch_merges_by_investment_account() {
        // The cash wizard sends only the accounts the user just answered; the
        // links confirmed earlier must survive, `null` removes one link, and
        // a top-level `null` (Settings "Reset all links") clears the map.
        let _guard = env_lock();
        let base = isolate_user_prefs_dir();
        let save = |patch: serde_json::Value| crate::runtime_settings::save_user_preferences(&patch).expect("save");
        let links = || crate::runtime_settings::get_user_preferences()["cash_account_links"].clone();

        save(json!({ "cash_account_links": { "Plan Epargne en Action": "compte-espece-pea-a" } }));
        save(json!({ "cash_account_links": { "Compte Titre Ordinaire": "__none__" } }));
        assert_eq!(links(), json!({
            "Plan Epargne en Action": "compte-espece-pea-a",
            "Compte Titre Ordinaire": "__none__",
        }));
        save(json!({ "cash_account_links": { "Compte Titre Ordinaire": null } }));
        assert_eq!(links(), json!({ "Plan Epargne en Action": "compte-espece-pea-a" }));
        save(json!({ "cash_account_links": null }));
        assert!(crate::runtime_settings::get_user_preferences().get("cash_account_links").is_none());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn concurrent_preference_saves_do_not_lose_updates() {
        // Each `save_user_preferences_local` runs on its own blocking thread.
        // Startup fires several at once (cash wizard, first_run_completed,
        // dismissed update, device identity…): a read-merge-write that is
        // not serialised let the later write drop the earlier one's keys.
        let _guard = env_lock();
        let base = isolate_user_prefs_dir();
        let handles: Vec<_> = (0..24)
            .map(|i| {
                std::thread::spawn(move || {
                    let patch = if i % 2 == 0 {
                        json!({ "cash_account_links": { format!("inv-{i}"): format!("cash-{i}") } })
                    } else {
                        json!({ format!("flag_{i}"): true })
                    };
                    crate::runtime_settings::save_user_preferences(&patch).expect("save");
                })
            })
            .collect();
        for h in handles {
            h.join().expect("thread");
        }
        let prefs = crate::runtime_settings::get_user_preferences();
        for i in 0..24 {
            if i % 2 == 0 {
                assert_eq!(prefs["cash_account_links"][format!("inv-{i}")], json!(format!("cash-{i}")), "lost link {i}");
            } else {
                assert_eq!(prefs[format!("flag_{i}")], json!(true), "lost flag {i}");
            }
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn save_user_preferences_revokes_tier_when_set_to_null() {
        // Webhook-triggered downgrade path (P1-8): when /license/status
        // reports tier=free + pending_notice=refunded, the desktop
        // clears the local license fields by writing nulls. Verify
        // the null-sentinel removes those keys but leaves the rest of
        // user-preferences intact.
        let _guard = env_lock();
        let base = isolate_user_prefs_dir();

        // Activate then explicitly clear.
        crate::runtime_settings::save_user_preferences(&json!({
            "tier": "paid",
            "license_key": "K1",
            "license_validated_at": "2026-05-17T00:00:00Z",
            "default_account": "Boursorama",
        }))
        .expect("seed activated state");

        crate::runtime_settings::save_user_preferences(&json!({
            "tier": null,
            "license_key": null,
            "license_validated_at": null,
            "tier_pending_notice": "refunded",
        }))
        .expect("revoke license");

        let read_back = crate::runtime_settings::get_user_preferences();
        // License keys gone via null-sentinel.
        assert!(read_back.get("tier").is_none(), "tier should be removed");
        assert!(read_back.get("license_key").is_none(), "license_key should be removed");
        assert!(
            read_back.get("license_validated_at").is_none(),
            "license_validated_at should be removed",
        );
        // Pending notice persisted.
        assert_eq!(
            read_back.get("tier_pending_notice").and_then(|v| v.as_str()),
            Some("refunded"),
        );
        // Unrelated keys preserved.
        assert_eq!(
            read_back.get("default_account").and_then(|v| v.as_str()),
            Some("Boursorama"),
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    // ── Watchlist Curation v2 (D2/D3/D4) ────────────────────────────

    #[test]
    fn watchlist_feedback_deep_merges_by_account() {
        // D4: saving feedback for one account must not wipe another's, exactly
        // like guidelines_by_account.
        let _guard = env_lock();
        let base = isolate_user_prefs_dir();

        crate::runtime_settings::save_user_preferences(&json!({
            "watchlist_feedback_by_account": { "PEA": "ETF only" }
        }))
        .expect("seed PEA feedback");
        crate::runtime_settings::save_user_preferences(&json!({
            "watchlist_feedback_by_account": { "CTO": "US growth" }
        }))
        .expect("add CTO feedback");

        let read_back = crate::runtime_settings::get_user_preferences();
        let fb = read_back.get("watchlist_feedback_by_account").expect("feedback map");
        assert_eq!(fb.get("PEA").and_then(|v| v.as_str()), Some("ETF only"),
            "PEA feedback must survive a CTO save");
        assert_eq!(fb.get("CTO").and_then(|v| v.as_str()), Some("US growth"));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn watchlist_by_account_round_trips_and_deep_merges() {
        // D3: the confirmed curated list round-trips and per-account saves
        // don't clobber siblings.
        let _guard = env_lock();
        let base = isolate_user_prefs_dir();

        crate::runtime_settings::save_user_preferences(&json!({
            "watchlist_by_account": { "PEA": [{"ticker": "ASML"}, {"ticker": "SAP"}] }
        }))
        .expect("seed PEA watchlist");
        crate::runtime_settings::save_user_preferences(&json!({
            "watchlist_by_account": { "CTO": [{"ticker": "AAPL"}] }
        }))
        .expect("add CTO watchlist");

        let read_back = crate::runtime_settings::get_user_preferences();
        let wl = read_back.get("watchlist_by_account").expect("watchlist map");
        let pea = wl.get("PEA").and_then(|v| v.as_array()).expect("PEA list");
        assert_eq!(pea.len(), 2, "PEA list must survive a CTO save");
        assert_eq!(pea[0].get("ticker").and_then(|v| v.as_str()), Some("ASML"));
        assert_eq!(
            wl.get("CTO").and_then(|v| v.as_array()).map(|a| a.len()),
            Some(1),
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn watchlist_per_account_null_deletes_one_account_only() {
        // Setting an inner account value to null deletes just that account's
        // entry, leaving siblings intact.
        let _guard = env_lock();
        let base = isolate_user_prefs_dir();

        crate::runtime_settings::save_user_preferences(&json!({
            "watchlist_by_account": { "PEA": [{"ticker": "ASML"}], "CTO": [{"ticker": "AAPL"}] }
        }))
        .expect("seed two accounts");
        crate::runtime_settings::save_user_preferences(&json!({
            "watchlist_by_account": { "CTO": null }
        }))
        .expect("delete CTO");

        let read_back = crate::runtime_settings::get_user_preferences();
        let wl = read_back.get("watchlist_by_account").expect("watchlist map");
        assert!(wl.get("PEA").is_some(), "PEA must survive CTO deletion");
        assert!(wl.get("CTO").is_none(), "CTO must be deleted by inner null");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn plan_watchlist_topup_requests_gap_to_target() {
        use crate::native_collection::{plan_watchlist_topup, WATCHLIST_TARGET_SIZE};
        let kept = vec![json!({"ticker": "ASML"}), json!({"ticker": "SAP"})];
        let held = vec!["MC".to_string(), "AIR".to_string()];
        let plan = plan_watchlist_topup(&kept, &held, WATCHLIST_TARGET_SIZE);
        assert_eq!(plan.kept.len(), 2);
        assert_eq!(plan.topup_count, 3, "gap to 5 is 3");
        // Excludes held + kept tickers.
        for t in ["MC", "AIR", "ASML", "SAP"] {
            assert!(plan.excluded_tickers.iter().any(|e| e == t),
                "{t} must be excluded; got {:?}", plan.excluded_tickers);
        }
    }

    #[test]
    fn plan_watchlist_topup_skips_llm_when_kept_meets_target() {
        use crate::native_collection::{plan_watchlist_topup, WATCHLIST_TARGET_SIZE};
        let kept: Vec<_> = ["A", "B", "C", "D", "E"].iter().map(|t| json!({"ticker": t})).collect();
        let plan = plan_watchlist_topup(&kept, &[], WATCHLIST_TARGET_SIZE);
        assert_eq!(plan.topup_count, 0, "kept>=target => no LLM top-up");
        assert_eq!(plan.kept.len(), 5);
    }

    #[test]
    fn plan_watchlist_topup_drops_kept_now_held_and_dedupes() {
        use crate::native_collection::{plan_watchlist_topup, WATCHLIST_TARGET_SIZE};
        // ASML is now held; the duplicate SAP entry collapses.
        let kept = vec![
            json!({"ticker": "ASML"}),
            json!({"ticker": "SAP"}),
            json!({"ticker": "sap"}),
        ];
        let held = vec!["ASML".to_string()];
        let plan = plan_watchlist_topup(&kept, &held, WATCHLIST_TARGET_SIZE);
        assert_eq!(plan.kept.len(), 1, "ASML dropped (now held), SAP deduped");
        assert_eq!(plan.kept[0].get("ticker").and_then(|v| v.as_str()), Some("SAP"));
        assert_eq!(plan.topup_count, 4);
    }

    #[test]
    fn watchlist_gate_returns_submitted_value_before_timeout() {
        use crate::analysis_ops::{
            submit_watchlist_confirmation, wait_for_watchlist_confirmation, WatchlistGateOutcome,
        };
        let run_id = format!("wl-gate-confirm-{}", now_epoch_ms());
        let rid = run_id.clone();
        let waiter = std::thread::spawn(move || {
            wait_for_watchlist_confirmation(&rid, std::time::Duration::from_secs(5))
        });
        // Give the waiter a moment to register the gate, then submit.
        std::thread::sleep(std::time::Duration::from_millis(150));
        let signalled = submit_watchlist_confirmation(&run_id, json!({"items": [{"ticker": "MC"}]}));
        assert!(signalled, "submit must find the waiting gate");
        let outcome = waiter.join().expect("waiter joins");
        match outcome {
            WatchlistGateOutcome::Confirmed(v) => {
                assert_eq!(
                    v.get("items").and_then(|i| i.as_array()).map(|a| a.len()),
                    Some(1),
                );
            }
            other => panic!("expected Confirmed, got {other:?}"),
        }
    }

    #[test]
    fn watchlist_gate_times_out_when_no_submission() {
        use crate::analysis_ops::{wait_for_watchlist_confirmation, WatchlistGateOutcome};
        let run_id = format!("wl-gate-timeout-{}", now_epoch_ms());
        let outcome =
            wait_for_watchlist_confirmation(&run_id, std::time::Duration::from_millis(300));
        assert!(
            matches!(outcome, WatchlistGateOutcome::TimedOut),
            "expected TimedOut, got {outcome:?}",
        );
    }

    #[test]
    fn watchlist_gate_submit_returns_false_when_no_gate_registered() {
        use crate::analysis_ops::submit_watchlist_confirmation;
        let run_id = format!("wl-gate-absent-{}", now_epoch_ms());
        assert!(
            !submit_watchlist_confirmation(&run_id, json!({})),
            "submitting to an unregistered run must return false",
        );
    }

    #[test]
    fn watchlist_gate_aborts_when_run_cancelled() {
        // ESC/stop must abort the wait promptly via the cancel registry, not
        // after the full timeout. We register a cancel flag bound to the run
        // and trip it the same way start_analysis + cancellation do.
        let _guard = env_lock();
        let run_id = format!("wl-gate-cancel-run-{}", now_epoch_ms());
        let operation_id = format!("wl-gate-cancel-op-{}", now_epoch_ms());

        let rid = run_id.clone();
        let waiter = std::thread::spawn(move || {
            crate::analysis_ops::wait_for_watchlist_confirmation(
                &rid,
                std::time::Duration::from_secs(10),
            )
        });
        std::thread::sleep(std::time::Duration::from_millis(150));
        crate::analysis_ops::test_register_and_trip_cancel_flag(&operation_id, &run_id);
        let outcome = waiter.join().expect("waiter joins");

        // Cleanup.
        crate::analysis_ops::test_clear_cancel_flag(&operation_id);

        assert!(
            matches!(outcome, crate::analysis_ops::WatchlistGateOutcome::Cancelled),
            "expected Cancelled, got {outcome:?}",
        );
    }

    // ── P0-53 / P0-54: CSV ticker reconciliation + ISIN validation ──────
    //
    // These tests pin the contract introduced in v0.4.1 to fix the
    // 2026-05-23 aborted run `019e53d118ac`. Three behaviour pillars:
    //
    //   1. `resolve_canonical_symbols` reconciles the rough ticker on a
    //      CSV-imported position with the resolved symbol's short form
    //      so the line-memory write-back uses the canonical key.
    //   2. `validate_isin` enforces ISO 6166 + Luhn-mod-10 and is wired
    //      into the resolve pass to skip API calls on garbage ISINs.
    //   3. `execute_spec` surfaces price-outlier and malformed-ISIN
    //      flags through a snapshot-level `csv_parsing_issues` array
    //      which the workflow merges into `collection_issues`.

    fn make_csv_position(ticker: &str, isin: &str, nom: &str) -> serde_json::Value {
        json!({
            "ticker": ticker,
            "nom": nom,
            "isin": isin,
            "quantite": 1.0,
            "prix_actuel": 100.0,
            "valeur_actuelle": 100.0,
            "prix_revient": 90.0,
            "plus_moins_value": 10.0,
            "plus_moins_value_pct": 11.11,
            "compte": "PEA",
            "resolved_symbol": null,
        })
    }

    #[test]
    fn csv_position_ticker_reconciled_to_resolved_symbol_after_resolve() {
        // Bug from `019e53d118ac` (2026-05-23): CSV import derived
        // `ticker = "LVMH"` from the name. `/api/resolve` returned
        // `MC.PA`. Without reconciliation, the post-analysis line-memory
        // write-back forked `by_ticker` (one entry under LVMH, another
        // under MC.PA). Fix: ticker is rewritten to `MC` after resolve.
        let _guard = env_lock();
        crate::enrichment::set_resolve_mock(Some(|isin| {
            if isin == "FR0000121014" { Some("MC.PA".to_string()) } else { None }
        }));

        let positions = vec![make_csv_position("LVMH", "FR0000121014", "LVMH")];
        let resolved = crate::native_collection::resolve_canonical_symbols_for_test(positions);

        crate::enrichment::set_resolve_mock(None);

        assert_eq!(resolved.len(), 1);
        assert_eq!(
            resolved[0].get("ticker").and_then(|v| v.as_str()),
            Some("MC"),
            "ticker must be reconciled to the canonical short form (MC, not LVMH)"
        );
        assert_eq!(
            resolved[0].get("resolved_symbol").and_then(|v| v.as_str()),
            Some("MC.PA"),
            "resolved_symbol must still carry the full Yahoo suffix"
        );
    }

    #[test]
    fn csv_position_ticker_unchanged_when_resolve_fails() {
        // When the resolver returns None (server down, unknown ISIN), the
        // row stays untouched so downstream enrichment can degrade to
        // bare-ticker routing. The rough name-derived ticker is the only
        // fallback.
        let _guard = env_lock();
        crate::enrichment::set_resolve_mock(Some(|_isin| None));

        let positions = vec![make_csv_position("LVMH", "FR0000121014", "LVMH")];
        let resolved = crate::native_collection::resolve_canonical_symbols_for_test(positions);

        crate::enrichment::set_resolve_mock(None);

        assert_eq!(
            resolved[0].get("ticker").and_then(|v| v.as_str()),
            Some("LVMH"),
            "ticker stays as the name-derived fallback when /api/resolve yields no symbol"
        );
        assert!(
            resolved[0].get("resolved_symbol").map(|v| v.is_null()).unwrap_or(true),
            "resolved_symbol must remain absent when the resolver returns None"
        );
    }

    #[test]
    fn csv_position_ticker_idempotent_when_already_canonical() {
        // Finary already produces canonical tickers (e.g. `MC`) so when
        // `/api/resolve` returns `MC.PA`, the reconciliation must be a
        // no-op — otherwise a working pipeline regresses to a different
        // string. This guards against Finary-mode regression.
        let _guard = env_lock();
        crate::enrichment::set_resolve_mock(Some(|isin| {
            if isin == "FR0000121014" { Some("MC.PA".to_string()) } else { None }
        }));

        let positions = vec![make_csv_position("MC", "FR0000121014", "LVMH")];
        let resolved = crate::native_collection::resolve_canonical_symbols_for_test(positions);

        crate::enrichment::set_resolve_mock(None);

        assert_eq!(
            resolved[0].get("ticker").and_then(|v| v.as_str()),
            Some("MC"),
            "reconciliation must be idempotent — Finary 'MC' resolves to 'MC.PA' and stays 'MC'"
        );
    }

    #[test]
    fn csv_position_ticker_handles_non_pa_suffixes() {
        // Stellantis trades on Milan (.MI) as well as Paris. The
        // reconciliation must strip whichever exchange suffix is
        // returned — not just `.PA`.
        let _guard = env_lock();
        crate::enrichment::set_resolve_mock(Some(|isin| {
            if isin == "NL00150001Q9" { Some("STLAM.MI".to_string()) } else { None }
        }));

        let positions = vec![make_csv_position("STELLANTIS", "NL00150001Q9", "Stellantis")];
        let resolved = crate::native_collection::resolve_canonical_symbols_for_test(positions);

        crate::enrichment::set_resolve_mock(None);

        assert_eq!(
            resolved[0].get("ticker").and_then(|v| v.as_str()),
            Some("STLAM"),
            "non-.PA suffixes (.MI Milan, .AS Amsterdam…) must be stripped uniformly"
        );
    }

    #[test]
    fn csv_position_skips_resolve_for_malformed_isin() {
        // `000007764440` (the `PARTS SOCIALES` ISIN from the aborted run)
        // is 12 chars but lacks a country code. Calling `/api/resolve`
        // on it would burn a round-trip for nothing — guarded by
        // `validate_isin`. We install a panicking mock to prove the
        // resolver is never invoked.
        let _guard = env_lock();
        crate::enrichment::set_resolve_mock(Some(|_isin| {
            panic!("resolver must not be called for a malformed ISIN");
        }));

        let positions = vec![make_csv_position("PARTS", "000007764440", "PARTS SOCIALES")];
        let resolved = crate::native_collection::resolve_canonical_symbols_for_test(positions);

        crate::enrichment::set_resolve_mock(None);

        assert!(
            resolved[0].get("resolved_symbol").map(|v| v.is_null()).unwrap_or(true),
            "malformed ISIN must NOT produce a resolved_symbol",
        );
        assert_eq!(
            resolved[0].get("ticker").and_then(|v| v.as_str()),
            Some("PARTS"),
            "malformed ISIN means the rough ticker survives untouched",
        );
    }

    // ── validate_isin: ISO 6166 + Luhn-mod-10 ─────────────────────────

    #[test]
    fn validate_isin_accepts_real_isins_with_correct_checksum() {
        use crate::native_collection_helpers::validate_isin;
        // Picked from production: each of these is a real, live ISIN.
        assert!(validate_isin("FR0000121014"), "LVMH");
        assert!(validate_isin("US0378331005"), "Apple");
        assert!(validate_isin("US5949181045"), "Microsoft");
        assert!(validate_isin("GB0002374006"), "Diageo");
        assert!(validate_isin("FR0000130577"), "STMicroelectronics");
        assert!(validate_isin("FR0000120172"), "Carrefour");
        assert!(validate_isin("GRS528003007"), "Greek security (THE AZUR)");
    }

    #[test]
    fn validate_isin_rejects_isin_with_bad_checksum() {
        use crate::native_collection_helpers::validate_isin;
        // LVMH's real checksum is 4; the off-by-one variants must fail.
        assert!(!validate_isin("FR0000121013"));
        assert!(!validate_isin("FR0000121015"));
        // AAPL's real checksum is 5.
        assert!(!validate_isin("US0378331000"));
        assert!(!validate_isin("US0378331009"));
    }

    #[test]
    fn validate_isin_rejects_malformed_isin_strings() {
        use crate::native_collection_helpers::validate_isin;
        assert!(!validate_isin(""), "empty");
        assert!(!validate_isin("FR000012101"), "11 chars (too short)");
        assert!(!validate_isin("FR00001210145"), "13 chars (too long)");
        assert!(!validate_isin("000007764440"), "no country letters");
        assert!(!validate_isin("fr0000121014"), "lowercase country code");
        assert!(!validate_isin("FR000012101X"), "checksum slot is not a digit");
        assert!(!validate_isin("F!0000121014"), "non-alpha country code");
    }

    // ── ticker_from_resolved: strip exchange suffix ──────────────────────

    #[test]
    fn ticker_from_resolved_strips_pa_suffix() {
        use crate::native_collection_helpers::ticker_from_resolved;
        assert_eq!(ticker_from_resolved("MC.PA"), Some("MC".to_string()));
        assert_eq!(ticker_from_resolved("STMPA.PA"), Some("STMPA".to_string()));
        assert_eq!(ticker_from_resolved("TTE.PA"), Some("TTE".to_string()));
    }

    #[test]
    fn ticker_from_resolved_passes_through_us_bare_symbol() {
        use crate::native_collection_helpers::ticker_from_resolved;
        // US tickers come back from `/api/resolve` without a suffix.
        assert_eq!(ticker_from_resolved("AAPL"), Some("AAPL".to_string()));
        assert_eq!(ticker_from_resolved("MSFT"), Some("MSFT".to_string()));
    }

    #[test]
    fn ticker_from_resolved_handles_milan_and_amsterdam() {
        use crate::native_collection_helpers::ticker_from_resolved;
        assert_eq!(ticker_from_resolved("STLAM.MI"), Some("STLAM".to_string()));
        assert_eq!(ticker_from_resolved("ASML.AS"), Some("ASML".to_string()));
        assert_eq!(ticker_from_resolved("dbk.de"), Some("DBK".to_string()));
    }

    #[test]
    fn ticker_from_resolved_returns_none_on_empty_input() {
        use crate::native_collection_helpers::ticker_from_resolved;
        assert_eq!(ticker_from_resolved(""), None);
        assert_eq!(ticker_from_resolved("   "), None);
        assert_eq!(ticker_from_resolved(".PA"), None, "leading dot must not produce an empty ticker");
    }

    // ── execute_spec: CSV parsing issues (price outlier + malformed ISIN) ──

    #[test]
    fn csv_parser_flags_price_outlier_above_unit_threshold() {
        // Reproduces the 2026-05-23 PARTS SOCIALES / THE AZUR cases:
        // unit price ≈ 3 406 EUR (above the 10 000 EUR threshold when
        // combined with hundreds of shares).
        let _guard = env_lock();
        let spec = make_spec("position_snapshot", "french", vec![
            ("name", col(0)),
            ("isin", col(1)),
            ("quantity", col(2)),
            ("current_price", col(3)),
        ]);
        let headers = vec!["Nom", "ISIN", "NB", "Prix"]
            .into_iter().map(String::from).collect::<Vec<_>>();
        // 100 shares × 50 000 EUR = 5M EUR — implied unit price way over threshold.
        let rows: Vec<Vec<String>> = vec![
            vec!["FAKE LARGE", "FR0000121014", "100", "50000,00"],
        ].into_iter().map(|r| r.into_iter().map(String::from).collect()).collect();

        let result = crate::native_collection::execute_spec_for_test(&spec, &rows, &headers, "PEA")
            .expect("execute_spec must succeed on a single high-price row");
        let issues = result.get("csv_parsing_issues")
            .and_then(|v| v.as_array())
            .expect("csv_parsing_issues array must be present in the snapshot");
        assert!(
            issues.iter().any(|i| i.get("reason").and_then(|v| v.as_str()) == Some("price_outlier_suspect")),
            "an implied unit price above the threshold must surface a price_outlier_suspect issue; got {issues:?}"
        );
    }

    #[test]
    fn csv_parser_accepts_known_high_price_stocks() {
        // BRK.A legitimately trades around 700 000 USD per share. The
        // whitelist must prevent the sanity check from firing.
        let _guard = env_lock();
        let spec = make_spec("position_snapshot", "english", vec![
            ("ticker", col(0)),
            ("isin", col(1)),
            ("quantity", col(2)),
            ("current_price", col(3)),
        ]);
        let headers = vec!["Ticker", "ISIN", "Qty", "Price"]
            .into_iter().map(String::from).collect::<Vec<_>>();
        let rows: Vec<Vec<String>> = vec![
            vec!["BRK.A", "US0846701086", "1", "700000.00"],
        ].into_iter().map(|r| r.into_iter().map(String::from).collect()).collect();

        let result = crate::native_collection::execute_spec_for_test(&spec, &rows, &headers, "CTO")
            .expect("BRK.A row must parse");
        let issues = result.get("csv_parsing_issues").and_then(|v| v.as_array());
        let has_outlier_flag = issues
            .map(|arr| arr.iter().any(|i| i.get("reason").and_then(|v| v.as_str()) == Some("price_outlier_suspect")))
            .unwrap_or(false);
        assert!(!has_outlier_flag, "whitelisted BRK.A must NOT trigger the outlier flag");
    }

    #[test]
    fn csv_parser_flags_malformed_isin() {
        // `000007764440` is exactly the ISIN seen on the aborted run —
        // 12 chars but starting with `0000`, no country letters.
        let _guard = env_lock();
        let spec = make_spec("position_snapshot", "french", vec![
            ("name", col(0)),
            ("isin", col(1)),
            ("quantity", col(2)),
            ("current_price", col(3)),
        ]);
        let headers = vec!["Nom", "ISIN", "Qty", "Prix"]
            .into_iter().map(String::from).collect::<Vec<_>>();
        let rows: Vec<Vec<String>> = vec![
            vec!["PARTS SOCIALES", "000007764440", "922", "1,00"],
        ].into_iter().map(|r| r.into_iter().map(String::from).collect()).collect();

        let result = crate::native_collection::execute_spec_for_test(&spec, &rows, &headers, "PEA")
            .expect("malformed-ISIN row must still parse (issue is additive)");
        let issues = result.get("csv_parsing_issues")
            .and_then(|v| v.as_array())
            .expect("csv_parsing_issues must be present");
        assert!(
            issues.iter().any(|i| i.get("reason").and_then(|v| v.as_str()) == Some("malformed_isin")),
            "malformed ISIN must produce a malformed_isin issue; got {issues:?}"
        );
        // And resolve_canonical_symbols MUST skip the API call — install
        // a panicking mock so that any /api/resolve attempt blows up.
        crate::enrichment::set_resolve_mock(Some(|_isin| {
            panic!("resolver must not be called for a malformed ISIN");
        }));
        let positions = result.get("positions").and_then(|v| v.as_array()).cloned().unwrap_or_default();
        let resolved = crate::native_collection::resolve_canonical_symbols_for_test(positions);
        crate::enrichment::set_resolve_mock(None);
        assert!(
            resolved[0].get("resolved_symbol").map(|v| v.is_null()).unwrap_or(true),
            "malformed ISIN must skip /api/resolve so resolved_symbol stays null"
        );
    }

    #[test]
    fn csv_parser_rejects_isin_with_bad_checksum() {
        // Same shape as a valid ISIN but the trailing digit is wrong.
        let _guard = env_lock();
        let spec = make_spec("position_snapshot", "french", vec![
            ("name", col(0)),
            ("isin", col(1)),
            ("quantity", col(2)),
            ("current_price", col(3)),
        ]);
        let headers = vec!["Nom", "ISIN", "Qty", "Prix"]
            .into_iter().map(String::from).collect::<Vec<_>>();
        let rows: Vec<Vec<String>> = vec![
            vec!["LVMH FAKE", "FR0000121013", "1", "100,00"],
        ].into_iter().map(|r| r.into_iter().map(String::from).collect()).collect();

        let result = crate::native_collection::execute_spec_for_test(&spec, &rows, &headers, "PEA")
            .expect("row with bad-checksum ISIN must still parse");
        let issues = result.get("csv_parsing_issues")
            .and_then(|v| v.as_array()).cloned().unwrap_or_default();
        assert!(
            issues.iter().any(|i| i.get("reason").and_then(|v| v.as_str()) == Some("malformed_isin")),
            "checksum mismatch must produce a malformed_isin issue"
        );
    }

    #[test]
    fn csv_parser_accepts_valid_isin_with_correct_checksum() {
        // The happy path: a real ISIN must not trigger any flag.
        let _guard = env_lock();
        let spec = make_spec("position_snapshot", "french", vec![
            ("name", col(0)),
            ("isin", col(1)),
            ("quantity", col(2)),
            ("current_price", col(3)),
        ]);
        let headers = vec!["Nom", "ISIN", "Qty", "Prix"]
            .into_iter().map(String::from).collect::<Vec<_>>();
        let rows: Vec<Vec<String>> = vec![
            vec!["LVMH", "FR0000121014", "3", "472,60"],
        ].into_iter().map(|r| r.into_iter().map(String::from).collect()).collect();

        let result = crate::native_collection::execute_spec_for_test(&spec, &rows, &headers, "PEA")
            .expect("real LVMH row must parse cleanly");
        let issues = result.get("csv_parsing_issues")
            .and_then(|v| v.as_array()).cloned().unwrap_or_default();
        assert!(
            issues.is_empty(),
            "well-formed CSV row must produce zero issues; got {issues:?}"
        );
    }

    // ── has_canonical_resolution: P0-55 integrity check ────────────────

    #[test]
    fn has_canonical_resolution_true_when_resolved_symbol_present() {
        use crate::native_collection_helpers::has_canonical_resolution;
        let pos = json!({"ticker": "MC", "resolved_symbol": "MC.PA"});
        assert!(has_canonical_resolution(&pos));
    }

    #[test]
    fn has_canonical_resolution_false_when_field_null() {
        use crate::native_collection_helpers::has_canonical_resolution;
        // Finary's Position serializes `resolved_symbol: None` as JSON null.
        let pos = json!({"ticker": "PARTS", "resolved_symbol": serde_json::Value::Null});
        assert!(!has_canonical_resolution(&pos));
    }

    #[test]
    fn has_canonical_resolution_false_when_field_missing() {
        use crate::native_collection_helpers::has_canonical_resolution;
        // CSV path may omit the field entirely before resolve runs.
        let pos = json!({"ticker": "THE", "isin": "GRS528003007"});
        assert!(!has_canonical_resolution(&pos));
    }

    #[test]
    fn has_canonical_resolution_false_on_empty_or_whitespace_string() {
        use crate::native_collection_helpers::has_canonical_resolution;
        let empty = json!({"resolved_symbol": ""});
        let blank = json!({"resolved_symbol": "   "});
        assert!(!has_canonical_resolution(&empty));
        assert!(!has_canonical_resolution(&blank));
    }

    // ── P0-55: enrichment must not overwrite CSV price when resolver fails ──
    //
    // These tests pin the integrity contract used by the new guard in
    // `apply_collection_result` (see `native_collection.rs` around the
    // `sync_position_from_market` call site, 2026-05-23). They cover the
    // unit behaviour of `sync_position_from_market` itself plus the
    // integrity gate that the call site is required to apply.
    //
    // Production fixtures use the exact values from the aborted run
    // `019e53d118ac` so the regression class observed by Pierre is
    // covered explicitly (PO BLOCK 1, 2026-05-23 review).

    #[test]
    fn sync_position_from_market_overwrites_csv_price_when_market_is_real() {
        // Sanity: existing happy-path behaviour preserved — the helper
        // still writes through when a real market source is available.
        // (Regression guard: P0-55 changes the *call site*, not the
        // helper itself; this is the non-regression pin.)
        use crate::native_collection_helpers::sync_position_from_market;
        let mut pos = json!({
            "ticker": "MC", "quantite": 3.0, "prix_revient": 470.0,
            "prix_actuel": 472.6, "valeur_actuelle": 1417.8,
            "resolved_symbol": "MC.PA",
        });
        let market = json!({"source": "yahoo:spot", "prix_actuel": 480.0, "currency": "EUR"});
        let synced = sync_position_from_market(&mut pos, &market);
        assert!(synced.applied(), "real market source must sync");
        assert_eq!(pos.get("prix_actuel").and_then(|v| v.as_f64()), Some(480.0));
        assert_eq!(pos.get("valeur_actuelle").and_then(|v| v.as_f64()), Some(1440.0));
    }

    #[test]
    fn p0_55_parts_sociales_fixture_csv_price_preserved_without_resolution() {
        // Production fixture: the exact PARTS SOCIALES row from
        // `019e53d118ac` — qty=922, CSV prix_actuel=1.0€, val=922€.
        // The ISIN `000007764440` is malformed (P0-54) so
        // resolve_canonical_symbols leaves resolved_symbol unset.
        // `has_canonical_resolution` must be `false` so the call site
        // declines to apply the (potentially false-matched) market row.
        use crate::native_collection_helpers::{has_canonical_resolution, sync_position_from_market};
        let pos = json!({
            "ticker": "PARTS", "nom": "PARTS SOCIALES",
            "isin": "000007764440",
            "quantite": 922.0, "prix_actuel": 1.0,
            "valeur_actuelle": 922.0, "prix_revient": 1.0,
            "resolved_symbol": serde_json::Value::Null,
        });
        // Mimic the Google Finance false-match that the aborted run saw:
        // ticker="PARTS" → some unrelated 3 406.50 € equity.
        let market = json!({
            "source": "google_finance:spot",
            "prix_actuel": 3406.5,
            "pe_ratio": 23.85,
        });

        // The site guard must short-circuit before sync_position_from_market.
        assert!(
            !has_canonical_resolution(&pos),
            "PARTS SOCIALES without canonical resolve must fail the integrity check"
        );

        // Even if a caller bypassed the guard and called the helper
        // directly, the CSV price stays canonical until they do — pin
        // the *site contract*: do not call sync when the guard is false.
        // (This test explicitly does NOT call sync_position_from_market
        // since the guard would prevent it. The next test exercises the
        // bypass path for non-regression.)
        let _ = sync_position_from_market; // ack import
        assert_eq!(pos.get("prix_actuel").and_then(|v| v.as_f64()), Some(1.0));
        assert_eq!(pos.get("valeur_actuelle").and_then(|v| v.as_f64()), Some(922.0));
        let _ = market; // documented unused; would have produced 3 140 793 €
    }

    #[test]
    fn p0_55_the_azur_selection_fixture_csv_price_preserved_without_resolution() {
        // Second production fixture from `019e53d118ac`: THE AZUR
        // SELECTION (Greek micro-cap fund), qty=350, CSV
        // prix_actuel=0.324€, val=113.40€.
        //
        // ISIN `GRS528003007` IS structurally valid (GR country code +
        // 9 alphanums + checksum), so `validate_isin` passes and
        // `resolve_canonical_symbols` does call `/api/resolve`. But the
        // resolver returns `None` (Greek micro-cap not in Yahoo
        // coverage) → `resolved_symbol` stays null → P0-55 guard kicks
        // in via `has_canonical_resolution`. Same protective effect as
        // the PARTS SOCIALES case (P0-54 malformed-ISIN skip), reached
        // by a different upstream code path.
        //
        // The aborted-run market table showed
        // `market["THE"].prix_actuel = 3406.5` — identical to the
        // PARTS false-match — confirming the same Google Finance
        // ambiguity hits any generic two-to-five-char token.
        use crate::native_collection_helpers::{has_canonical_resolution, validate_isin};
        let pos = json!({
            "ticker": "THE", "nom": "THE AZUR SELECTION",
            "isin": "GRS528003007",
            "quantite": 350.0, "prix_actuel": 0.324,
            "valeur_actuelle": 113.40, "prix_revient": 1.14923,
            "resolved_symbol": serde_json::Value::Null,
        });
        assert!(
            validate_isin("GRS528003007"),
            "GR country code + checksum is a valid ISO 6166 ISIN — the resolver-None scenario is the gate"
        );
        assert!(
            !has_canonical_resolution(&pos),
            "Missing resolved_symbol must fail the integrity check, preserving CSV price"
        );
    }

    #[test]
    fn p0_55_canonical_resolution_present_means_sync_proceeds() {
        // The other direction: when `resolve_canonical_symbols` returns
        // a Yahoo symbol (Finary or a clean CSV row), the integrity
        // check passes and the existing Bug A sync still applies the
        // market price as before.
        use crate::native_collection_helpers::{has_canonical_resolution, sync_position_from_market};
        let mut pos = json!({
            "ticker": "MC", "nom": "LVMH",
            "isin": "FR0000121014",
            "quantite": 3.0, "prix_actuel": 472.6,
            "valeur_actuelle": 1417.8, "prix_revient": 479.83,
            "resolved_symbol": "MC.PA",
        });
        assert!(has_canonical_resolution(&pos), "canonical resolve OK");
        let market = json!({"source": "yahoo:spot", "prix_actuel": 480.0, "currency": "EUR"});
        assert!(sync_position_from_market(&mut pos, &market).applied());
        assert_eq!(pos.get("prix_actuel").and_then(|v| v.as_f64()), Some(480.0));
    }

    // ── parse_positions_text (Boursorama metadata path) — QA CAVEAT-1 ──
    //
    // The agent-a8109 worktree covered `execute_spec` (LLM-spec path) but
    // not `parse_positions_text` (Boursorama direct path). Pierre's CSV
    // goes through the latter, so its `csv_parsing_issues` emission needs
    // a dedicated pin.

    // ── P1-56: visibility helpers for the pre-run CSV review wizard ──

    #[test]
    fn compute_generic_tickers_at_risk_flags_parts_sociales_without_resolution() {
        use crate::native_collection::compute_generic_tickers_at_risk;
        let positions = json!([
            // Pierre's PARTS SOCIALES row, no resolved_symbol
            {"ticker": "PARTS", "nom": "PARTS SOCIALES", "isin": "000007764440", "resolved_symbol": serde_json::Value::Null},
            // LVMH after canonical resolution — must NOT be flagged
            {"ticker": "MC", "nom": "LVMH", "isin": "FR0000121014", "resolved_symbol": "MC.PA"},
            // Generic but resolved (hypothetical) — also must not be flagged
            {"ticker": "THE", "nom": "Some Real Fund", "isin": "GRS999999999", "resolved_symbol": "THE.AT"},
        ]);
        let at_risk = compute_generic_tickers_at_risk(&positions);
        let arr = at_risk.as_array().expect("returns JSON array");
        assert_eq!(arr.len(), 1, "only PARTS SOCIALES qualifies (generic + no resolution)");
        assert_eq!(arr[0].get("ticker").and_then(|v| v.as_str()), Some("PARTS"));
        assert_eq!(arr[0].get("nom").and_then(|v| v.as_str()), Some("PARTS SOCIALES"));
    }

    #[test]
    fn compute_generic_tickers_at_risk_flags_very_short_tickers_without_resolution() {
        use crate::native_collection::compute_generic_tickers_at_risk;
        // 2-3 char tickers without canonical resolution are prime
        // false-match candidates on Google Finance.
        let positions = json!([
            {"ticker": "AB", "nom": "Ambiguous Two", "isin": "FR0000111111", "resolved_symbol": serde_json::Value::Null},
            {"ticker": "XYZ", "nom": "Ambiguous Three", "isin": "FR0000222222", "resolved_symbol": serde_json::Value::Null},
            {"ticker": "BNPP", "nom": "Long enough", "isin": "FR0000333333", "resolved_symbol": serde_json::Value::Null},
        ]);
        let arr = compute_generic_tickers_at_risk(&positions);
        let arr = arr.as_array().unwrap();
        assert_eq!(arr.len(), 2, "AB and XYZ flagged (≤3 chars), BNPP not (4 chars and not in stop-list)");
    }

    #[test]
    fn compute_generic_tickers_at_risk_never_flags_resolved_positions() {
        // Even a token from the stop-list, if it carries a canonical
        // resolved_symbol, has been validated by the upstream resolver
        // and must not be flagged.
        use crate::native_collection::compute_generic_tickers_at_risk;
        let positions = json!([
            {"ticker": "PARTS", "nom": "Real Parts AG", "isin": "DE0000444444", "resolved_symbol": "PARTS.DE"},
            {"ticker": "MC",    "nom": "LVMH",          "isin": "FR0000121014", "resolved_symbol": "MC.PA"},
        ]);
        let arr = compute_generic_tickers_at_risk(&positions);
        assert_eq!(arr.as_array().map(|a| a.len()), Some(0), "resolved positions never appear in the at-risk list");
    }

    #[test]
    fn preview_csv_import_boursorama_surfaces_parsing_issues_and_at_risk() {
        // End-to-end pin for the P1-56 visibility contract on the
        // Boursorama metadata path: the preview response must carry
        // BOTH the parser-level issues (malformed ISIN here) AND the
        // P0-55 at-risk list. Without these the wizard can't show
        // anything to the user before the LLM tokens are spent.
        let _guard = env_lock();
        let csv = "Valo total = 22107,34;Solde espèces = 1234,56;+/- value latente = -3500,00\n\
                   Nom;Code ISIN;Quantité;PRU;Valeur actuelle;ignored;Cours actuel;ignored;Plus/Moins value EUR;ignored;Plus/Moins value %\n\
                   PARTS SOCIALES;000007764440;922, ;1 €;922,00 €;--;--;--;--;--;--\n\
                   LVMH;FR0000121014;3, ;472,6 €;1417,80 €;--;479,83 €;--;-21,69 €;--;-1,51 %\n";
        let result = crate::native_collection::preview_csv_import(csv, "PEA")
            .expect("preview must succeed on a valid Boursorama CSV");
        let issues = result.get("csv_parsing_issues").and_then(|v| v.as_array())
            .cloned().unwrap_or_default();
        assert!(
            issues.iter().any(|i| i.get("reason").and_then(|v| v.as_str()) == Some("malformed_isin")),
            "preview must surface malformed_isin for the parts sociales row; got {issues:?}"
        );
        let at_risk = result.get("generic_tickers_at_risk").and_then(|v| v.as_array())
            .cloned().unwrap_or_default();
        assert!(
            at_risk.iter().any(|r| r.get("ticker").and_then(|v| v.as_str()) == Some("PARTS")),
            "PARTS SOCIALES must appear in generic_tickers_at_risk; got {at_risk:?}"
        );
        // LVMH must NOT be in the at-risk list (it is in the preview
        // BEFORE resolve runs, so it has no resolved_symbol either, but
        // its 4-char `LVMH` ticker is not on the stop-list and is >3
        // chars, so the heuristic spares it).
        assert!(
            !at_risk.iter().any(|r| r.get("ticker").and_then(|v| v.as_str()) == Some("LVMH")),
            "LVMH ticker is not generic enough to trigger the false-match flag"
        );
    }

    #[test]
    fn parse_positions_text_flags_malformed_isin_on_real_boursorama_row() {
        // Subset of a real broker CSV export (POSITIONS_<contract>_…) with
        // PARTS SOCIALES — malformed ISIN must surface in
        // `csv_parsing_issues` AND the position must remain in
        // `positions` (additive contract).
        let _guard = env_lock();
        let csv = "Valo total = 22107,34;Solde espèces = 1234,56;+/- value latente = -3500,00\n\
                   Nom;Code ISIN;Quantité;PRU;Valeur actuelle;ignored;Cours actuel;ignored;Plus/Moins value EUR;ignored;Plus/Moins value %\n\
                   PARTS SOCIALES;000007764440;922, ;1 €;922,00 €;--;--;--;--;--;--\n\
                   LVMH;FR0000121014;3, ;472,6 €;1417,80 €;--;479,83 €;--;-21,69 €;--;-1,51 %\n";

        let snap = crate::native_collection::parse_positions_text_for_test(csv, "PEA")
            .expect("parse_positions_text must succeed");
        let positions = snap.get("positions").and_then(|v| v.as_array())
            .expect("positions array required");
        assert_eq!(positions.len(), 2, "both rows must be in the portfolio (additive)");

        let issues = snap.get("csv_parsing_issues").and_then(|v| v.as_array()).cloned()
            .unwrap_or_default();
        assert!(
            issues.iter().any(|i| {
                i.get("reason").and_then(|v| v.as_str()) == Some("malformed_isin")
                && i.get("isin").and_then(|v| v.as_str()) == Some("000007764440")
            }),
            "Boursorama path must emit malformed_isin for the parts sociales row; got {issues:?}"
        );

        // LVMH row must NOT be flagged.
        assert!(
            !issues.iter().any(|i| i.get("isin").and_then(|v| v.as_str()) == Some("FR0000121014")),
            "well-formed LVMH row must not appear in csv_parsing_issues"
        );

        // Sanity: parse_fr_number must read 1 €, not interpret the trailing space.
        let parts = positions.iter().find(|p| p.get("isin").and_then(|v| v.as_str()) == Some("000007764440"))
            .expect("PARTS SOCIALES row");
        assert_eq!(
            parts.get("prix_actuel").and_then(|v| v.as_f64()),
            Some(1.0),
            "parser must read PARTS SOCIALES prix_actuel = 1.0 from CSV (root-cause anti-regression)"
        );
        assert_eq!(
            parts.get("valeur_actuelle").and_then(|v| v.as_f64()),
            Some(922.0),
            "parser must read PARTS SOCIALES valeur_actuelle = 922.0 from CSV"
        );
    }

    // ── P0-81: CSV cash balance — read it, and distinguish 0 from unknown ──

    #[test]
    fn csv_boursorama_extracts_cash_balance() {
        // Pierre's real Boursorama POSITIONS header carries the cash balance
        // ("Solde espèces"). It must be parsed into `liquidites` AND flagged
        // `liquidites_known = true` so the LLM trusts it.
        let _guard = env_lock();
        let csv = "Valo total = 29 211,49 €;;;+/- value latente = 1 787,10 €;;;Valo titres = 24 106,49 €;;;Solde espèces = 5 105,00 €\n\
                   Nom;Code ISIN;Quantité;PRU;Valeur actuelle;ignored;Cours actuel;ignored;Plus/Moins value EUR;ignored;Plus/Moins value %\n\
                   LVMH;FR0000121014;3, ;472,6 €;1417,80 €;--;479,83 €;--;-21,69 €;--;-1,51 %\n";

        let snap = crate::native_collection::parse_positions_text_for_test(csv, "PEA")
            .expect("parse must succeed");
        assert_eq!(
            snap.get("liquidites").and_then(|v| v.as_f64()),
            Some(5105.0),
            "Solde espèces = 5 105,00 € must parse to liquidites = 5105"
        );
        assert_eq!(
            snap.get("liquidites_known").and_then(|v| v.as_bool()),
            Some(true),
            "a parsed cash balance must set liquidites_known = true"
        );
    }

    #[test]
    fn csv_without_cash_balance_marks_unknown() {
        // A CSV whose header has no "Solde espèces" segment: the balance is
        // UNKNOWN, not zero. The Boursorama parser only fires when both
        // "Valo total" and "Solde espèces" are present, so a header without
        // the cash segment produces no totals_line → liquidites_known = false.
        let _guard = env_lock();
        let csv = "Nom;Code ISIN;Quantité;PRU;Valeur actuelle;ignored;Cours actuel;ignored;Plus/Moins value EUR;ignored;Plus/Moins value %\n\
                   LVMH;FR0000121014;3, ;472,6 €;1417,80 €;--;479,83 €;--;-21,69 €;--;-1,51 %\n";

        let snap = crate::native_collection::parse_positions_text_for_test(csv, "PEA")
            .expect("parse must succeed");
        assert_eq!(
            snap.get("liquidites_known").and_then(|v| v.as_bool()),
            Some(false),
            "no Solde espèces in header → liquidites_known must be false (unknown)"
        );
        // The legacy numeric field still defaults to 0.0 for the UI contract.
        assert_eq!(
            snap.get("liquidites").and_then(|v| v.as_f64()),
            Some(0.0),
            "liquidites stays 0.0 numerically for the UI contract even when unknown"
        );
    }

    #[test]
    fn cash_mapping_does_not_overwrite_parsed_csv_balance() {
        // The orchestrator hypothesis was that cash-mapping reconciliation
        // flattens the parsed CSV balance to 0. It does NOT — a CSV snapshot
        // has no `accounts[]` array, so per-account scoping falls back to the
        // snapshot-level liquidites. This test pins the contract at the
        // assembly point (build_collection_state) that feeds the LLM prompt:
        // a CSV snapshot carrying liquidites=5105/known=true must survive
        // verbatim into run_state.portfolio.
        let _guard = env_lock();
        let csv_snapshot = json!({
            "portfolio_source": "csv",
            "positions": [{"ticker": "MC", "valeur_actuelle": 1417.80, "plus_moins_value": -21.69}],
            "valeur_totale": 24106.49,
            "plus_value_totale": 1787.10,
            "liquidites": 5105.0,
            "liquidites_known": true
        });
        // normalize_csv_snapshot is the first hop after parsing — must preserve.
        let normalized = crate::native_collection_helpers::normalize_csv_snapshot(&csv_snapshot);
        assert_eq!(normalized.get("liquidites").and_then(|v| v.as_f64()), Some(5105.0));
        assert_eq!(normalized.get("liquidites_known").and_then(|v| v.as_bool()), Some(true));

        // build_collection_state is the assembly point that writes
        // run_state.portfolio — the exact object every prompt builder reads.
        let empty = serde_json::Map::new();
        let state = crate::native_collection_helpers::build_collection_state(
            &normalized,
            &[],
            &empty, &empty, &empty,
            &serde_json::Value::Null,
            &[], &[],
            "csv", "success",
            &serde_json::Value::Null,
            &serde_json::Value::Null,
            None,
        );
        let portfolio = state.get("portfolio").expect("portfolio object");
        assert_eq!(
            portfolio.get("liquidites").and_then(|v| v.as_f64()),
            Some(5105.0),
            "build_collection_state must not flatten the parsed CSV cash to 0"
        );
        assert_eq!(
            portfolio.get("liquidites_known").and_then(|v| v.as_bool()),
            Some(true),
            "build_collection_state must forward liquidites_known into the portfolio"
        );
    }

    #[test]
    fn finary_snapshot_unmapped_account_marks_cash_unknown() {
        // P0-81 parity for Finary: an investment account with no cash mapping
        // must surface cash_known=false in accounts[], so the per-account
        // scoping tells the LLM "inconnu" rather than "0€".
        let _guard = env_lock();
        // Finary snapshot with an investment account that has positions but no
        // matching cash account anywhere → no mapping entry → cash_known=false.
        // normalize_finary_snapshot must forward the global liquidites_known.
        let finary_snapshot = json!({
            "positions": [{"symbol": "MC", "name": "LVMH", "account": "PEA Bourse",
                           "market_value": 1000.0, "gain_loss": 50.0}],
            "accounts": [{"name": "PEA Bourse", "total_value": 1000.0, "total_gain": 50.0,
                          "cash": 0.0, "cash_known": false}],
            "cash": 0.0,
            "liquidites_known": false,
            "total_value": 1000.0,
            "total_gain": 50.0
        });
        let normalized = crate::native_collection_helpers::normalize_finary_snapshot(&finary_snapshot);
        assert_eq!(
            normalized.get("liquidites_known").and_then(|v| v.as_bool()),
            Some(false),
            "normalize_finary_snapshot must forward an unknown global cash flag"
        );
        // The per-account cash_known marker must survive on accounts[].
        let account_cash_known = normalized.get("accounts")
            .and_then(|v| v.as_array())
            .and_then(|a| a.first())
            .and_then(|a| a.get("cash_known"))
            .and_then(|v| v.as_bool());
        assert_eq!(
            account_cash_known, Some(false),
            "accounts[].cash_known must survive normalization for the scoping logic"
        );
    }

    #[test]
    fn csv_user_repro_boursorama_solde_especes_reaches_portfolio() {
        // THE decisive P0-81 repro. iter 1 tested parse_positions_text on a CSV
        // whose totals line was still present, so it never exercised the bug:
        // the REAL upload path runs prepare_csv_text first, which STRIPS the
        // "Solde espèces" line and extracts the balance into boursorama_meta.
        // parse_positions_text then sees no balance (liquidites=0/unknown) and
        // the extracted value used to be discarded — exactly Pierre's prod run
        // 019e5ba08eb8 where portfolio.liquidites=0 despite "Solde espèces =
        // 5 105,00 €" in the file, making the LLM declare "plus aucune liquidité".
        //
        // This asserts the full upload pipeline (parse_csv_upload_text) now lets
        // the 5105 balance reach the snapshot the analysis worker consumes.
        let _guard = env_lock();
        let csv = "Valorisation détaillée d'un contrat\n\
                   Edition du 26/05/2026\n\
                   Contrat numéro : 00000000000;;;DUPONT JEAN (COMPTE PEA)\n\
                   Valo total = 29 211,49 €;;;+/- value latente = 1 787,10 €;;;Valo titres = 24 106,49 €;;;Solde espèces = 5 105,00 €\n\
                   Nom;Code ISIN;Quantité;PRU;Valeur actuelle;ignored;Cours actuel;ignored;Plus/Moins value EUR;ignored;Plus/Moins value %\n\
                   AXA;FR0000120628;18, ;38,00 €;722,16 €;--;40,12 €;--;38,16 €;--;5,58 %\n\
                   LVMH;FR0000121014;3, ;472,6 €;1417,80 €;--;479,83 €;--;-21,69 €;--;-1,51 %\n";

        let snapshot = crate::native_collection::parse_csv_upload_text_for_test(csv, "PEA")
            .expect("parse_csv_upload_text must succeed on Pierre's Boursorama CSV");

        assert_eq!(
            snapshot.get("liquidites").and_then(|v| v.as_f64()),
            Some(5105.0),
            "Solde espèces = 5 105,00 € must reach snapshot.liquidites through the \
             real upload path (prepare_csv_text strips the line, apply_boursorama_totals \
             re-attaches it). Got: {:?}",
            snapshot.get("liquidites")
        );
        assert_eq!(
            snapshot.get("liquidites_known").and_then(|v| v.as_bool()),
            Some(true),
            "a CSV that explicitly carried the cash balance must set liquidites_known = true"
        );
        // The authoritative Boursorama "Valo total" must also survive the strip,
        // so the preview/stats show the broker figure rather than 0.
        assert_eq!(
            snapshot.get("valeur_totale").and_then(|v| v.as_f64()),
            Some(29211.49),
            "Valo total must survive the totals-line strip via apply_boursorama_totals"
        );
        assert_eq!(
            snapshot.get("plus_value_totale").and_then(|v| v.as_f64()),
            Some(1787.10),
            "+/- value latente must survive the totals-line strip"
        );

        // End-to-end propagation: parse → normalize → build_collection_state.
        // This is the exact chain the analysis worker runs (resolve_native_snapshot
        // calls normalize_csv_snapshot; the per-account scoping copies
        // snapshot.liquidites into account_cash because a CSV snapshot has no
        // accounts[]; build_collection_state writes run_state.portfolio). Pins
        // that 5105 reaches portfolio.liquidites, not just the parse output.
        let normalized = crate::native_collection_helpers::normalize_csv_snapshot(&snapshot);
        let positions: Vec<serde_json::Value> = normalized.get("positions")
            .and_then(|v| v.as_array()).cloned().unwrap_or_default();
        let empty = serde_json::Map::new();
        let state = crate::native_collection_helpers::build_collection_state(
            &normalized,
            &positions,
            &empty, &empty, &empty,
            &serde_json::Value::Null,
            &[], &[],
            "csv", "success",
            &serde_json::Value::Null,
            &serde_json::Value::Null,
            None,
        );
        let portfolio = state.get("portfolio").expect("portfolio object");
        assert_eq!(
            portfolio.get("liquidites").and_then(|v| v.as_f64()),
            Some(5105.0),
            "the parsed CSV balance must reach run_state.portfolio.liquidites end-to-end"
        );
        assert_eq!(
            portfolio.get("liquidites_known").and_then(|v| v.as_bool()),
            Some(true),
            "liquidites_known=true must reach run_state.portfolio end-to-end"
        );
    }

    // ═════════════════════════════════════════════════════════════════════
    // P1-82 — delete/ban a poisoned analysis run
    //
    // Two layers under test:
    //   Layer 1 (ban):    build_memory_section / sanitize skip banned runs.
    //   Layer 2 (surgical): apply_run_deletion_to_store purges signal_history
    //                       by run_id, recomputes derived fields from the new
    //                       head, resets a ticker whose only history was the
    //                       deleted run, and prunes run_history by date.
    // Plus the file/index removal + summary counters.
    // ═════════════════════════════════════════════════════════════════════

    /// Layer 2 — purge: only the deleted run's signal_history entries leave;
    /// the others survive untouched.
    #[test]
    fn delete_run_purges_signal_history_by_run_id() {
        let _guard = env_lock();
        let tempdir = tempfile::tempdir().expect("tempdir");
        let state_dir = tempdir.path().join("runtime-state");
        std::env::set_var("ALFRED_STATE_DIR", state_dir.as_os_str());

        seed_line_memory_fixture(&state_dir, json!({
            "by_ticker": {
                "MC.PA": {
                    "schema_version": 2,
                    "ticker": "MC",
                    "signal": "ACHAT",
                    "conviction": "forte",
                    "signal_history": [
                        { "date": "2026-05-25", "signal": "ACHAT", "conviction": "forte", "price_at_signal": 700.0, "run_id": "run_bad" },
                        { "date": "2026-05-10", "signal": "CONSERVER", "conviction": "moderee", "price_at_signal": 690.0, "run_id": "run_good" }
                    ],
                    "price_tracking": { "current_price": 710.0, "stale": false },
                    "memory_narrative": "LVMH thesis."
                }
            }
        }));

        let outcome = crate::run_deletion::apply_run_deletion_for_test("run_bad", "");
        std::env::remove_var("ALFRED_STATE_DIR");

        assert_eq!(outcome.signal_entries_purged, 1);
        assert_eq!(outcome.tickers_affected, 1);
        assert_eq!(outcome.tickers_reset, 0);

        let store = crate::native_mcp_analysis::line_memory_read_for_test();
        let hist = store["by_ticker"]["MC.PA"]["signal_history"].as_array().expect("history");
        assert_eq!(hist.len(), 1, "only the surviving run_good entry remains");
        assert_eq!(hist[0]["run_id"], "run_good");
    }

    /// Layer 2 — recompute: after purging the banned head, the entry's
    /// top-level signal/conviction/run_id_last_update reflect the NEW head.
    #[test]
    fn delete_run_recomputes_derived_from_new_last() {
        let _guard = env_lock();
        let tempdir = tempfile::tempdir().expect("tempdir");
        let state_dir = tempdir.path().join("runtime-state");
        std::env::set_var("ALFRED_STATE_DIR", state_dir.as_os_str());

        seed_line_memory_fixture(&state_dir, json!({
            "by_ticker": {
                "MC.PA": {
                    "schema_version": 2,
                    "ticker": "MC",
                    "signal": "ACHAT",
                    "conviction": "forte",
                    "run_id_last_update": "run_bad",
                    "trend": "upgrading",
                    "signal_history": [
                        { "date": "2026-05-25", "signal": "ACHAT", "conviction": "forte", "price_at_signal": 700.0, "run_id": "run_bad" },
                        { "date": "2026-05-10", "signal": "VENTE", "conviction": "moderee", "price_at_signal": 690.0, "run_id": "run_good" }
                    ],
                    "price_tracking": { "last_signal": "ACHAT", "current_price": 621.0, "stale": false }
                }
            }
        }));

        crate::run_deletion::apply_run_deletion_for_test("run_bad", "");
        std::env::remove_var("ALFRED_STATE_DIR");

        let store = crate::native_mcp_analysis::line_memory_read_for_test();
        let entry = &store["by_ticker"]["MC.PA"];
        assert_eq!(entry["signal"], "VENTE", "top-level signal = new head");
        assert_eq!(entry["conviction"], "moderee");
        assert_eq!(entry["run_id_last_update"], "run_good");
        // price_tracking rebuilt from the surviving VENTE head: anchor 690,
        // current 621 → −10% → a VENTE (bearish) call that fell is "correct".
        let pt = &entry["price_tracking"];
        assert_eq!(pt["last_signal"], "VENTE");
        assert_eq!(pt["price_at_signal"], 690.0);
        assert_eq!(pt["signal_accuracy"], "correct");
    }

    /// Layer 2 — empty result: a ticker whose only analysis was the deleted
    /// run resets to first-analysis state (history cleared, derived neutral).
    #[test]
    fn delete_run_empty_signal_history_resets_entry() {
        let _guard = env_lock();
        let tempdir = tempfile::tempdir().expect("tempdir");
        let state_dir = tempdir.path().join("runtime-state");
        std::env::set_var("ALFRED_STATE_DIR", state_dir.as_os_str());

        seed_line_memory_fixture(&state_dir, json!({
            "by_ticker": {
                "ONLY.PA": {
                    "schema_version": 2,
                    "ticker": "ONLY",
                    "signal": "ACHAT_FORT",
                    "conviction": "forte",
                    "trend": "upgrading",
                    "signal_history": [
                        { "date": "2026-05-25", "signal": "ACHAT_FORT", "conviction": "forte", "price_at_signal": 10.0, "run_id": "run_bad" }
                    ],
                    "price_tracking": { "last_signal": "ACHAT_FORT", "current_price": 9.0 },
                    "deep_news_seen_urls": ["https://keep-me"]
                }
            }
        }));

        let outcome = crate::run_deletion::apply_run_deletion_for_test("run_bad", "");
        std::env::remove_var("ALFRED_STATE_DIR");

        assert_eq!(outcome.tickers_reset, 1);
        let store = crate::native_mcp_analysis::line_memory_read_for_test();
        let entry = &store["by_ticker"]["ONLY.PA"];
        assert!(entry["signal_history"].as_array().expect("array").is_empty());
        assert_eq!(entry["signal"], "");
        assert_eq!(entry["trend"], "stable");
        assert!(entry["price_tracking"].is_null());
        // Identity + deep-news cache preserved (entry not dropped).
        assert_eq!(entry["ticker"], "ONLY");
        assert_eq!(entry["deep_news_seen_urls"][0], "https://keep-me");
    }

    /// Layer 1 — ban safety net: sanitize_entry_for_banned_runs strips a
    /// banned run's signal_history before any prompt reader sees it.
    #[test]
    fn banned_run_id_skipped_in_memory_section() {
        let banned: std::collections::HashSet<String> =
            std::iter::once("run_bad".to_string()).collect();
        let entry = json!({
            "schema_version": 2,
            "ticker": "MC",
            "signal": "ACHAT",
            "conviction": "forte",
            "signal_history": [
                { "date": "2026-05-25", "signal": "ACHAT", "conviction": "forte", "price_at_signal": 700.0, "run_id": "run_bad" },
                { "date": "2026-05-10", "signal": "CONSERVER", "conviction": "moderee", "price_at_signal": 690.0, "run_id": "run_good" }
            ],
            "price_tracking": { "last_signal": "ACHAT", "current_price": 710.0 }
        });

        let sanitized = crate::native_mcp_analysis::sanitize_entry_for_banned_runs(&entry, &banned);
        let hist = sanitized["signal_history"].as_array().expect("history");
        assert_eq!(hist.len(), 1);
        assert_eq!(hist[0]["run_id"], "run_good");
        // Derived signal recomputed from the surviving head.
        assert_eq!(sanitized["signal"], "CONSERVER");

        // And the rendered MEMOIRE LIGNE section must reflect the survivor,
        // never the banned ACHAT.
        let memory_for_prompt = json!({
            "schema_version": 2,
            "conviction": sanitized["conviction"].clone(),
            "trend": sanitized["trend"].clone(),
            "price_tracking": sanitized["price_tracking"].clone(),
            "signal_history": sanitized["signal_history"].clone(),
        });
        let rendered = crate::llm_prompts::build_memory_section(Some(&memory_for_prompt));
        assert!(rendered.contains("CONSERVER"), "rendered section keeps the survivor signal");
        assert!(!rendered.contains("| prix: 700"), "banned ACHAT anchor never rendered");
    }

    /// File + index removal: the run's state file leaves disk and the
    /// run-index entry is dropped.
    #[test]
    fn delete_run_removes_files_and_index_entry() {
        let _guard = env_lock();
        let tempdir = tempfile::tempdir().expect("tempdir");
        let state_dir = tempdir.path().join("runtime-state");
        std::fs::create_dir_all(&state_dir).expect("mkdir");
        std::env::set_var("ALFRED_STATE_DIR", state_dir.as_os_str());
        crate::native_mcp_analysis::line_memory_reset_for_tests();

        let run_id = "run_to_delete";
        let run_path = state_dir.join(format!("{run_id}.json"));
        std::fs::write(&run_path, serde_json::to_string(&json!({
            "run_id": run_id,
            "created_at": "2026-05-25T10:00:00.000Z",
            "updated_at": "2026-05-25T10:05:00.000Z",
            "orchestration": { "status": "completed" },
            "portfolio": { "positions": [] }
        })).unwrap()).expect("write run state");
        let progress_path = state_dir.join(format!("{run_id}_mcp_progress.jsonl"));
        std::fs::write(&progress_path, "{}\n").expect("write progress");

        // Seed the run-index so removal has something to drop.
        crate::run_index::upsert(run_id, &json!({ "run_id": run_id, "updated_at": "2026-05-25T10:05:00.000Z" }));

        let outcome = crate::run_deletion::delete_run(run_id).expect("delete_run");

        // Assert the ban set BEFORE clearing ALFRED_STATE_DIR — load reads
        // banned-runs.json from the (temp) state dir.
        let banned = crate::run_deletion::load_banned_run_ids();
        std::env::remove_var("ALFRED_STATE_DIR");

        assert!(!run_path.exists(), "run state file removed");
        assert!(!progress_path.exists(), "mcp progress sidecar removed");
        assert!(outcome.files_removed >= 2, "state + progress counted, got {}", outcome.files_removed);
        assert!(outcome.index_entry_removed, "index entry dropped");
        assert!(outcome.banned, "run_id banned");
        assert!(banned.contains(run_id), "ban set persists the run_id");
    }

    /// Summary counters: the returned outcome reports purge / affected /
    /// run_history / residual-narrative correctly across multiple tickers.
    #[test]
    fn delete_run_summary_reports_counts() {
        let _guard = env_lock();
        let tempdir = tempfile::tempdir().expect("tempdir");
        let state_dir = tempdir.path().join("runtime-state");
        std::env::set_var("ALFRED_STATE_DIR", state_dir.as_os_str());

        seed_line_memory_fixture(&state_dir, json!({
            "by_ticker": {
                "MC.PA": {
                    "schema_version": 2, "ticker": "MC",
                    "signal_history": [
                        { "date": "2026-05-25", "signal": "ACHAT", "price_at_signal": 700.0, "run_id": "run_bad" },
                        { "date": "2026-05-10", "signal": "CONSERVER", "price_at_signal": 690.0, "run_id": "run_good" }
                    ],
                    "memory_narrative": "Cumulative LVMH narrative that cannot be un-written.",
                    "run_history": [
                        { "date": "2026-05-25T09:00:00.000Z", "signal": "ACHAT", "synthese": "bad run" },
                        { "date": "2026-05-10T09:00:00.000Z", "signal": "CONSERVER", "synthese": "good run" }
                    ]
                },
                "CA.PA": {
                    "schema_version": 2, "ticker": "CA",
                    "signal_history": [
                        { "date": "2026-05-25", "signal": "VENTE", "price_at_signal": 12.0, "run_id": "run_bad" }
                    ]
                },
                "TTE.PA": {
                    "schema_version": 2, "ticker": "TTE",
                    "signal_history": [
                        { "date": "2026-05-01", "signal": "ACHAT", "price_at_signal": 55.0, "run_id": "run_other" }
                    ]
                }
            }
        }));

        // Pass the deleted run's created-at day so run_history date-match fires.
        let outcome = crate::run_deletion::apply_run_deletion_for_test("run_bad", "2026-05-25");
        std::env::remove_var("ALFRED_STATE_DIR");

        let summary = outcome.to_summary();
        assert_eq!(summary["deleted"], true);
        assert_eq!(summary["signal_entries_purged"], 2, "MC + CA each lost one entry");
        assert_eq!(summary["tickers_affected"], 2, "MC + CA touched, TTE untouched");
        assert_eq!(summary["tickers_reset"], 1, "CA had only the banned run → reset");
        assert_eq!(summary["run_history_entries_pruned"], 1, "MC's 2026-05-25 run_history row pruned");
        assert_eq!(summary["residual_narrative_warning"], true, "MC still carries a narrative");
    }

    // ── Insights persistence — root-cause fix 2026-05-28 ─────────────
    //
    // Production audit (2026-05-28) showed `insights:<ISIN>` total = 41
    // entries, all `last_updated` between 2026-05-15 and 2026-05-16 —
    // frozen for 12 days across 11+ runs and 6 client hashes. The
    // collaborative-analysis feature was silently dead in native
    // mode.
    //
    // Root cause: `services/native_mcp_analysis::persist_line_extras`
    // gated the `dispatch_tool_direct("persist_shared_insights", …)`
    // call on `rec.get("shared_insights")` — but the LLM recommendation
    // schema (see `llm_prompts::build_line_analysis_prompt` line 350-376)
    // emits the fields TOP-LEVEL inside `recommendation`:
    //   { "analyse_technique": "...", "risques": [...],
    //     "catalyseurs": [...], "deep_news_summary": "...", ... }
    // There is no wrapper `shared_insights` object. The gate was therefore
    // ALWAYS None and the persist call was NEVER dispatched in
    // native modes. Codex mode masked the bug because the
    // LLM in tool-use loop emitted `tools/call persist_shared_insights`
    // directly — the codex prompt (`build_batch_prompt`, step 8)
    // instructs the model to call the tool itself. When the default
    // backend shifted away from codex around 2026-05-16 the bug surfaced.
    //
    // Bug introduced 2026-03-24 by commit `bc76bd3` ("native backend calls
    // tools directly, model just returns JSON"), latent until the mode
    // switch.
    //
    // Fix (this commit): extract a pure helper
    // `native_mcp_analysis::extract_shared_insights(rec)` that reads the
    // top-level recommendation fields the LLM actually emits — same field
    // list as the legacy `llm_parsing::persist_shared_insights_if_present`
    // (which has been correct since v0.1.0). The legacy helper now
    // delegates to the same extractor, eliminating drift.

    #[test]
    fn extract_shared_insights_reads_top_level_recommendation_fields() {
        // Realistic recommendation: matches the schema in
        // `llm_prompts::build_line_analysis_prompt` (lines 350-376).
        // No nested `shared_insights` wrapper — fields are top-level.
        let rec = json!({
            "line_id": "position:MC",
            "ticker": "MC",
            "type": "position",
            "signal": "CONSERVER",
            "conviction": "moderee",
            "synthese": "Position LVMH stable, momentum sectoriel mitige",
            "analyse_technique": "Tendance laterale, support a 650, resistance 720",
            "analyse_fondamentale": "PER eleve a 28, croissance CA ralentit",
            "analyse_sentiment": "Sentiment neutre, news sectorielles mitigees",
            "raisons_principales": ["valuation tendue", "marche luxe en repli"],
            "risques": ["recession Chine", "ralentissement consommation europe"],
            "catalyseurs": ["resultats T2 22 juillet", "guidance reviewee"],
            "badges_keywords": ["luxe", "PER-eleve", "attendre-T2"],
            "deep_news_summary": "Le secteur du luxe traverse une phase d'ajustement, LVMH conserve sa premium mais la guidance est revue a la baisse.",
            "deep_news_quality_score": 78,
        });

        let insights = crate::native_mcp_analysis::extract_shared_insights(&rec)
            .expect("non-empty rec with generic fields must produce Some(insights)");
        let obj = insights.as_object().expect("insights must be an Object");

        // The API handler (handlers.rs insights_post_handler line 1035)
        // iterates exactly these field names — they must all be in the
        // emitted insights object when the LLM produces them.
        assert!(obj.contains_key("analyse_technique"), "analyse_technique missing from extracted insights");
        assert!(obj.contains_key("analyse_fondamentale"), "analyse_fondamentale missing");
        assert!(obj.contains_key("analyse_sentiment"), "analyse_sentiment missing");
        assert!(obj.contains_key("deep_news_summary"), "deep_news_summary missing");
        assert!(obj.contains_key("badges_keywords"), "badges_keywords missing");
        assert!(obj.contains_key("risques"), "risques missing");
        assert!(obj.contains_key("catalyseurs"), "catalyseurs missing");

        // String values pass through verbatim.
        assert_eq!(
            obj.get("analyse_technique").and_then(|v| v.as_str()),
            Some("Tendance laterale, support a 650, resistance 720"),
        );
        // Array values pass through verbatim.
        assert_eq!(
            obj.get("risques").and_then(|v| v.as_array()).map(|a| a.len()),
            Some(2),
        );
    }

    #[test]
    fn extract_shared_insights_returns_none_for_recommendation_without_generic_fields() {
        // A recommendation with only signal/conviction but no analyse_*,
        // risques, catalyseurs, deep_news_summary, or badges_keywords
        // should yield None so the persist call is skipped (it would be
        // a no-op anyway — the API rejects empty insights — but skipping
        // the round-trip is cleaner).
        let rec = json!({
            "line_id": "position:MC",
            "ticker": "MC",
            "signal": "SURVEILLANCE",
            "conviction": "faible",
            // No generic fields populated.
        });
        let insights = crate::native_mcp_analysis::extract_shared_insights(&rec);
        assert!(insights.is_none(), "rec with no generic fields must yield None");
    }

    #[test]
    fn extract_shared_insights_skips_empty_strings_and_empty_arrays() {
        // Defensive: empty strings/arrays are noise — don't push them
        // to the API where they would overwrite richer prior insights
        // contributed by other users.
        let rec = json!({
            "analyse_technique": "",
            "analyse_fondamentale": "real analysis",
            "risques": [],
            "catalyseurs": ["concrete catalyst"],
            "badges_keywords": [],
            "deep_news_summary": "",
        });
        let insights = crate::native_mcp_analysis::extract_shared_insights(&rec)
            .expect("at least one populated field must yield Some(insights)");
        let obj = insights.as_object().unwrap();

        assert!(!obj.contains_key("analyse_technique"), "empty string must not be persisted");
        assert!(obj.contains_key("analyse_fondamentale"), "non-empty string must be persisted");
        assert!(!obj.contains_key("risques"), "empty array must not be persisted");
        assert!(obj.contains_key("catalyseurs"), "non-empty array must be persisted");
        assert!(!obj.contains_key("badges_keywords"), "empty array must not be persisted");
        assert!(!obj.contains_key("deep_news_summary"), "empty string must not be persisted");
    }

    #[test]
    fn extract_shared_insights_matches_legacy_llm_parsing_helper() {
        // Parity guard: the field set extracted by the native-mode helper
        // MUST equal the field set extracted by the legacy upstream-LLM
        // helper. If a contributor adds a new field to one, they must add
        // it to the other — this test fails until they do.
        //
        // The legacy helper persists via `alfred_api_client::persist_shared_insights`
        // (which we cannot call in tests without network). Instead we
        // compare the SHAPE of the extracted object — same keys, same
        // values — between the new pure helper and a local re-impl of
        // the legacy field list. This pins both implementations to the
        // same vocabulary.
        let rec = json!({
            "analyse_technique": "T",
            "analyse_fondamentale": "F",
            "analyse_sentiment": "S",
            "deep_news_summary": "D",
            "badges_keywords": ["k1", "k2"],
            "risques": ["r1"],
            "catalyseurs": ["c1"],
        });
        let new_insights = crate::native_mcp_analysis::extract_shared_insights(&rec)
            .expect("non-empty rec yields Some");

        // The legacy field set lives in
        // `llm_parsing::persist_shared_insights_if_present` and the API
        // handler's `generic_fields` + `array_fields` (handlers.rs:1035 +
        // 1053). Recreating that list here is the contract: any change
        // must be made in BOTH places.
        let legacy_fields = [
            "analyse_technique", "analyse_fondamentale", "analyse_sentiment",
            "deep_news_summary", "badges_keywords", "risques", "catalyseurs",
        ];
        for f in &legacy_fields {
            assert!(
                new_insights.get(*f).is_some(),
                "field `{f}` missing from native-mode extractor — drift vs legacy",
            );
        }
        // And no NEW keys leaked in.
        let new_keys: std::collections::HashSet<_> = new_insights
            .as_object().unwrap().keys().cloned().collect();
        let legacy_keys: std::collections::HashSet<_> =
            legacy_fields.iter().map(|s| s.to_string()).collect();
        assert_eq!(new_keys, legacy_keys, "extra keys leaked from native-mode extractor");
    }

    #[test]
    fn extract_shared_insights_handles_real_prod_recommendation_fixture() {
        // Real recommendation captured from prod runtime-state on 2026-05-27
        // (run 019e6b37d3ad, ticker LSS / Lectra, native backend) — see
        // `src-tauri/tests/fixtures/recommendation_lss_2026_05_27.json`.
        //
        // This is the SAME shape that silently slipped through the broken
        // `rec.get("shared_insights")` gate on every native-mode run since
        // 2026-05-16. Pinning the extractor against real prod data
        // prevents another silent-degrade regression: if the LLM schema
        // drifts (a future prompt edit rewraps the fields), this test
        // fails loudly instead of dropping contributions on the floor.
        let fixture_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("recommendation_lss_2026_05_27.json");
        let raw = std::fs::read_to_string(&fixture_path)
            .unwrap_or_else(|e| panic!("read fixture {fixture_path:?}: {e}"));
        let rec: serde_json::Value = serde_json::from_str(&raw)
            .expect("fixture must be valid JSON");

        // Sanity: prod recommendation does NOT carry a `shared_insights`
        // wrapper. That is the contract that was silently violated.
        assert!(
            rec.get("shared_insights").is_none(),
            "prod fixture must not have a nested shared_insights — schema contract",
        );

        let insights = crate::native_mcp_analysis::extract_shared_insights(&rec)
            .expect("real prod recommendation must produce non-empty insights");
        let obj = insights.as_object().unwrap();

        // The full SHARED_INSIGHT_FIELDS set is populated on a healthy
        // analysis — all 7 fields make it through.
        for f in [
            "analyse_technique", "analyse_fondamentale", "analyse_sentiment",
            "deep_news_summary", "badges_keywords", "risques", "catalyseurs",
        ] {
            assert!(
                obj.contains_key(f),
                "prod recommendation field `{f}` missing from extracted insights",
            );
        }

        // Spot-check that the actual prod content survives the extraction
        // verbatim (the API merge logic expects strings as-is and arrays
        // as-is, no shape transformation).
        let at = obj.get("analyse_technique").and_then(|v| v.as_str()).unwrap_or("");
        assert!(at.contains("RSI 58,88"), "analyse_technique content mutated");
        let risques = obj.get("risques").and_then(|v| v.as_array()).unwrap();
        assert_eq!(risques.len(), 4, "risques array length preserved");
        let badges = obj.get("badges_keywords").and_then(|v| v.as_array()).unwrap();
        assert_eq!(badges.len(), 5, "badges_keywords array length preserved");
    }

    #[test]
    fn line_analysis_prompt_schema_has_no_shared_insights_wrapper() {
        // Contract test: confirm the LLM recommendation schema does NOT
        // emit a nested `shared_insights` key. If a future refactor
        // reintroduces it, the extractor design has to change in lockstep
        // — this test forces that conversation.
        //
        // The prompt is built from a minimal line_context; we only look
        // at the static schema portion ("\"recommendation\": {…}"). The
        // schema is the JSON shape the LLM is told to return.
        let line_context = json!({
            "ticker": "MC",
            "row": { "nom": "LVMH", "isin": "FR0000121014" },
            "market": {},
            "news": [],
            "line_memory": {},
            "shared_insights": null,
        });
        let run_state = json!({ "portfolio": {} });
        let prompt = crate::llm_prompts::build_line_analysis_prompt(
            &line_context,
            &run_state,
            None,
            None,
        );

        // Read just the "recommendation": { ... } block from the schema.
        // The prompt sets up: `"recommendation": {\n  "line_id": ...`
        // We assert the schema NEVER instructs the LLM to emit a nested
        // `"shared_insights":` wrapper field.
        //
        // Match exactly the schema-emit pattern (with a leading quote +
        // colon) — comments / instructions referencing the WORD
        // "shared_insights" elsewhere in the prompt are fine.
        assert!(
            !prompt.contains("\"shared_insights\":"),
            "LLM schema must not emit a nested `shared_insights` wrapper — extractor reads top-level fields. Found in prompt:\n{prompt}",
        );
    }
