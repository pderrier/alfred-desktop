//! What the user says to Alfred, end to end: saved from a discussion, kept by
//! the next runs, read by the line analyses, the synthesis and the chat, in
//! both LLM modes. Fictional data.

use crate::native_mcp_analysis as nma;
use crate::{chat_context, chat_wizard, llm_prompts, mcp_server, synthesis_letter, user_memory};
use serde_json::{json, Value};

const NOTE: &str = "Ma mise est deja securisee, je vise 2 EUR.";

/// A state directory of its own, for the time of a test.
struct StateDir {
    path: std::path::PathBuf,
    _env: std::sync::MutexGuard<'static, ()>,
}

impl StateDir {
    fn new() -> Self {
        let env = crate::helpers::test_env_lock();
        let path = std::env::temp_dir().join(format!("alfred-discussion-{}", crate::helpers::new_run_id()));
        std::fs::create_dir_all(path.join("runtime-state")).unwrap();
        std::fs::create_dir_all(path.join("history")).unwrap();
        std::env::set_var("ALFRED_STATE_DIR", path.join("runtime-state"));
        std::env::set_var("ALFRED_REPORT_HISTORY_DIR", path.join("history"));
        nma::line_memory_reset_for_tests();
        Self { path, _env: env }
    }

    fn write_run(&self, run: &Value) {
        let file = self.path.join("runtime-state").join(format!("{}.json", run["run_id"].as_str().unwrap()));
        std::fs::write(file, run.to_string()).unwrap();
    }
}

impl Drop for StateDir {
    fn drop(&mut self) {
        std::env::remove_var("ALFRED_STATE_DIR");
        std::env::remove_var("ALFRED_REPORT_HISTORY_DIR");
        nma::line_memory_reset_for_tests();
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn recommendation() -> Value {
    json!({
        "ticker": "ACME", "line_id": "position:ACME", "type": "position", "nom": "Acme SA",
        "signal": "ALLEGEMENT", "conviction": "moderee", "synthese": "La marge recule.",
        "memory_narrative": "These du run.", "action_recommandee": "Vendre 4 titres a 41 EUR.",
    })
}

fn run(run_id: &str, account: &str) -> Value {
    json!({
        "run_id": run_id, "account": account, "status": "completed",
        "agent_guidelines": "Des revenus reguliers.",
        "portfolio": { "liquidites": 0.0, "liquidites_known": true, "valeur_totale": 420.0, "positions": [
            { "ticker": "ACME", "nom": "Acme SA", "resolved_symbol": "ACME.PA", "quantite": 10.5,
              "prix_actuel": 40.0, "valeur_actuelle": 420.0 },
        ] },
        "pending_recommandations": [recommendation()],
    })
}

fn sync(run_id: &str) {
    nma::sync_line_memory_for_test(run_id, "ACME", Some("ACME.PA"), &recommendation(), Some((40.0, false)));
}

fn entry() -> Value {
    nma::read_line_memory_entry(&nma::line_memory_read(), "ACME", Some("ACME.PA"))
}

fn today() -> String {
    chrono::Utc::now().format("%Y-%m-%d").to_string()
}

fn scope(kind: &str, run_id: &str) -> chat_context::ChatScope {
    chat_context::ChatScope { kind: kind.into(), run_id: Some(run_id.into()), ticker: Some("ACME".into()), topic: None }
}

fn synthesis_prompts(run: &Value) -> [String; 2] {
    [
        nma::build_synthesis_prompt_from_state(run["run_id"].as_str().unwrap(), run),
        llm_prompts::build_report_prompt(run),
    ]
}

#[test]
fn a_note_saved_from_a_chat_survives_runs_and_reaches_every_prompt() {
    let dir = StateDir::new();
    let first = run("run-1", "Compte Demo A");
    dir.write_run(&first);
    sync("run-1");

    // The chat knows the broker ticker only.
    chat_wizard::save_discussion(&scope("line", "run-1"), Some(NOTE), Some("On garde le reste."), None).unwrap();
    assert!(nma::line_memory_read()["by_ticker"].get("ACME").is_none(), "no second entry under the bare ticker");

    sync("run-2");
    let kept = entry();
    assert_eq!(kept["user_action"]["note"], NOTE);
    assert_eq!(kept["user_action"]["date"], today());
    assert_eq!(kept["user_action"]["reasoning"], "On garde le reste.");
    assert_eq!(kept["memory_narrative"], "These du run.", "the thesis stays the run's");

    // Line analysis: native prompt section, codex tool view.
    assert!(llm_prompts::build_memory_section(Some(&kept)).contains(NOTE));
    assert_eq!(crate::line_memory_view::llm_view(&kept)["user_action"]["note"], NOTE);
    let batch = nma::build_batch_prompt(
        "run-2",
        &[nma::BatchLine { ticker: "ACME".into(), nom: "Acme SA".into(), line_type: "position".into(), data: json!({}) }],
    );
    assert!(batch.contains("line_memory.user_action") && batch.contains(user_memory::USER_WORDS_RULE));
    // Synthesis, both modes; chat about the line and about the portfolio.
    let second = run("run-2", "Compte Demo A");
    dir.write_run(&second);
    for prompt in synthesis_prompts(&second) {
        assert!(prompt.contains(&format!("({}): {NOTE}", today())), "{prompt}");
    }
    for kind in ["line", "synthesis"] {
        let context = chat_context::build(&scope(kind, "run-2")).unwrap();
        assert!(context.contains(NOTE), "{kind}: {context}");
        assert!(context.contains("10,5 titres x cours 40 EUR = valeur 420 EUR"), "{kind}: {context}");
    }
}

#[test]
fn a_new_note_is_dated_today_and_the_old_one_is_kept() {
    let dir = StateDir::new();
    dir.write_run(&run("run-1", "Compte Demo A"));
    nma::line_memory_patch(|store| {
        store["by_ticker"]["ACME.PA"] = json!({
            "schema_version": 2, "ticker": "ACME", "signal_history": [{ "signal": "ACHAT" }],
            "user_action": { "note": "Je garde.", "date": "2026-04-17" } });
    });
    chat_wizard::save_discussion(&scope("line", "run-1"), Some(NOTE), None, None).unwrap();
    let action = entry()["user_action"].clone();
    assert_eq!((&action["note"], &action["date"]), (&json!(NOTE), &json!(today())));
    assert_eq!(action["previous_notes"], json!([{ "date": "2026-04-17", "note": "Je garde." }]));
}

#[test]
fn a_remark_about_an_account_stays_in_that_account() {
    let dir = StateDir::new();
    let (a, b) = (run("run-a", "Compte Demo A"), run("run-b", "Compte Demo B"));
    dir.write_run(&a);
    dir.write_run(&b);
    // The former shared entry is never read.
    nma::line_memory_patch(|store| {
        store["by_ticker"]["_PORTFOLIO"] = json!({ "user_action": { "note": "Remarque melangee.", "date": "2026-04-17" } });
    });
    chat_wizard::save_discussion(&scope("synthesis", "run-a"), Some("Ici je prends peu de risque."), None, None).unwrap();
    for (run, expected) in [(&a, true), (&b, false)] {
        for text in synthesis_prompts(run)
            .into_iter()
            .chain([chat_context::build(&scope("synthesis", run["run_id"].as_str().unwrap())).unwrap()])
        {
            assert_eq!(text.contains("Ici je prends peu de risque."), expected, "{text}");
            assert!(!text.contains("Remarque melangee."), "{text}");
        }
    }
}

/// Two securities can share a broker ticker (one line per exchange).
#[test]
fn another_security_with_the_same_ticker_keeps_its_own_memory() {
    let _dir = StateDir::new();
    let rec = recommendation();
    nma::sync_line_memory_for_test("run-0", "ACME", Some("ACME"), &rec, Some((9.0, false)));
    nma::save_line_statement("ACME", Some("ACME"), Some("Note sur l'autre societe."), None, None).unwrap();
    sync("run-1");
    let store = nma::line_memory_read();
    assert_eq!(store["by_ticker"]["ACME"]["user_action"]["note"], "Note sur l'autre societe.", "not deleted");
    assert!(!entry().to_string().contains("l'autre societe"), "not merged: {}", entry());
}

/// A note on a line the run could not resolve to a symbol is still found.
#[test]
fn an_unresolved_line_still_gets_the_users_note() {
    let _dir = StateDir::new();
    sync("run-1");
    nma::save_line_statement("acme", None, Some(NOTE), None, None).unwrap();
    assert_eq!(entry()["user_action"]["note"], NOTE, "written to the line's only entry");
    let unresolved = nma::read_line_memory_entry(&nma::line_memory_read(), "ACME", None);
    let section = llm_prompts::build_memory_section(Some(&unresolved));
    assert!(section.starts_with("MEMOIRE LIGNE: premiere analyse") && section.contains(NOTE), "{section}");
}

#[test]
fn synthesis_prompts_share_the_letter_brief_and_its_material() {
    let _dir = StateDir::new();
    sync("run-1");
    let run = run("run-2", "Compte Demo A");
    let input = synthesis_letter::synthesis_input(&run);
    for expected in [
        synthesis_letter::SYNTHESIS_ROLE,
        "- ACME | 10.5 titres a 40€ |",
        "ordre: Vendre 4 titres a 41 EUR.",
        "=== MEMOIRE",
    ] {
        assert!(input.contains(expected), "missing `{expected}`:\n{input}");
    }
    for prompt in synthesis_prompts(&run) {
        assert!(prompt.contains(&input), "same material in both modes:\n{prompt}");
        assert!(prompt.contains(synthesis_letter::SYNTHESIS_BRIEF));
        // The instructions the brief replaces are gone, not stacked under it.
        for removed in ["minimum 300 caracteres", "Sois concret: chiffres", "Vous avez trop mis", "Si ecart strategie"] {
            assert!(!prompt.contains(removed), "contradictory instruction left: {removed}");
        }
    }
}

#[test]
fn validate_synthesis_sends_back_a_far_too_long_letter_but_never_loses_the_report() {
    let dir = StateDir::new();
    dir.write_run(&run("run-1", "Compte Demo A"));
    let validate = |letter: String, quantity: f64| {
        let actions = json!([{ "ticker": "ACME", "nom": "Acme SA", "action": "ALLEGEMENT", "order_type": "LIMIT",
            "limit_price": 41.0, "quantity": quantity, "estimated_amount_eur": 41.0 * quantity, "priority": 1,
            "rationale": "Proteger le gain." }]);
        mcp_server::dispatch_tool_direct(&dir.path, "validate_synthesis", &json!({
            "run_id": "run-1", "synthese_marche": letter, "actions_immediates": actions.to_string(),
            "prochaine_analyse": "", "opportunites_watchlist": "",
        }))
    };
    let issues = |result: &Value| result["issues"].to_string();
    let too_long = "Phrase. ".repeat(400);
    for _ in 0..2 {
        let result = validate(too_long.clone(), 4.0);
        assert_eq!(result["ok"], false, "{result}");
        assert!(issues(&result).contains("synthese_marche_too_long"), "{result}");
    }
    let accepted = validate(too_long.clone(), 4.0);
    assert_eq!(accepted["ok"], true, "length alone never costs the report: {accepted}");
    assert!(accepted["warnings"].to_string().contains("synthese_marche_too_long"), "{accepted}");
    // The budget starts afresh for the next synthesis of the run.
    assert_eq!(validate(too_long, 4.0)["ok"], false);
    // Selling more than held is refused, whatever the number of attempts.
    let letter = "Phrase. ".repeat(180);
    for _ in 0..4 {
        let oversold = validate(letter.clone(), 11.0);
        assert!(issues(&oversold).contains("action_0_ACME_quantity_exceeds_holding"), "{oversold}");
    }
    assert_eq!(validate(letter, 10.5)["ok"], true);
}

#[test]
fn the_dossier_tool_reads_a_note_saved_by_another_process() {
    let dir = StateDir::new();
    dir.write_run(&run("run-1", "Compte Demo A"));
    sync("run-1");
    nma::line_memory_flush_now();
    // Written behind this process' cache.
    let file = dir.path.join("runtime-state/line-memory.json");
    let mut store: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    store["by_ticker"]["ACME.PA"]["user_action"] = json!({ "note": NOTE, "date": "2026-05-04" });
    std::fs::write(&file, store.to_string()).unwrap();
    let out = mcp_server::dispatch_tool_direct(
        &dir.path, chat_context::DOSSIER_TOOL, &json!({ "run_id": "run-1", "ticker": "ACME" }));
    assert!(out["dossier"].as_str().is_some_and(|d| d.contains(NOTE)), "{out}");
}
