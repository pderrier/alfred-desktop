//! Discussions with Alfred: one message, what is kept of a discussion, and
//! where it is stored. The UI names the place of the discussion
//! ([`ChatScope`]); persona and facts come from `chat_context`, the tool limits
//! from `llm_backend::run_text_prompt`. Same behaviour in every LLM mode.

use anyhow::{anyhow, Result};
use serde_json::{json, Value};

use crate::chat_context::{self, ChatScope};
use crate::llm_backend::{run_text_prompt, ToolScope};

/// Time allowed to one answer, in both LLM modes.
const CHAT_TIMEOUT_MS: u64 = 180_000;

/// The user's message to Alfred. `history`: the prior `{ role, content }`
/// messages. Returns `{ "response": "…" }`.
pub fn chat_wizard_send_impl(scope: ChatScope, history: Vec<Value>, user_message: String) -> Result<Value> {
    let context = chat_context::build(&scope)?;
    crate::debug_log(&format!(
        "chat: scope={} via {}, {} history messages, context {} chars",
        scope.kind,
        crate::llm_backend::current_backend_name(),
        history.len(),
        context.chars().count()
    ));
    let prompt = build_chat_prompt(&context, &history, &user_message);
    let response = run_text_prompt(&prompt, CHAT_TIMEOUT_MS, ToolScope::Chat)?;
    Ok(json!({ "response": response }))
}

/// The messages as a transcript, one paragraph each.
fn transcript(history: &[Value]) -> String {
    history
        .iter()
        .map(|message| {
            let field = |key: &str| message.get(key).and_then(Value::as_str).unwrap_or("").trim();
            let who = if field("role") == "assistant" { "Alfred" } else { "Utilisateur" };
            format!("{who} : {}", field("content"))
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn build_chat_prompt(context: &str, history: &[Value], user_message: &str) -> String {
    let mut messages = history.to_vec();
    messages.push(json!({ "role": "user", "content": user_message }));
    format!(
        "{context}\n\nCONVERSATION\n{}\n\nReponds a son dernier message, directement, sans annoncer ce que tu vas faire.",
        transcript(&messages)
    )
}

/// What to keep of a discussion, in the user's memory.
const SUMMARY_BRIEF: &str = "Voici une discussion entre Alfred, conseiller financier, et la personne qu'il conseille, a propos de {subject}.
Releve ce qu'il faut en retenir pour les prochaines analyses. Reponds uniquement par ce JSON :
{\"note\": \"…\", \"raisonnement\": \"…\"}
- note : ce que l'UTILISATEUR pense, veut ou a decide (conviction, objectif de prix, fait qu'il a appris a Alfred, limite, decision), a la premiere personne, avec ses chiffres exacts, en une ou deux phrases. Chaine vide s'il n'a rien affirme.
- raisonnement : la conclusion a laquelle la discussion est arrivee et pourquoi, en 2 a 4 phrases. Chaine vide s'il n'y en a pas.
N'y mets ni les questions restees sans reponse, ni une difficulte technique d'Alfred (donnee inaccessible, outil, erreur), ni une proposition d'Alfred que l'utilisateur n'a pas reprise. N'invente rien. Ecris en francais accentue.";

/// What the user said and what was concluded: `{ "note", "reasoning" }`,
/// proposed to him before anything is saved.
pub fn summarize_discussion(subject: &str, history: &[Value]) -> Result<Value> {
    let prompt = format!("{}\n\nDISCUSSION\n{}", SUMMARY_BRIEF.replace("{subject}", subject.trim()), transcript(history));
    parse_summary(&run_text_prompt(&prompt, CHAT_TIMEOUT_MS, ToolScope::NoTools)?)
}

fn parse_summary(answer: &str) -> Result<Value> {
    let kept = crate::llm_parsing::extract_json_object(answer).ok_or_else(|| anyhow!("discussion_summary_invalid"))?;
    let field = |key: &str| kept.get(key).and_then(Value::as_str).unwrap_or("").trim().to_string();
    Ok(json!({ "note": field("note"), "reasoning": field("raisonnement") }))
}

/// The run a discussion is about: it names the line's canonical symbol or the
/// account its memory belongs to.
fn discussed_run(scope: &ChatScope) -> Result<Value> {
    let run_id = scope.run_id.as_deref().map(str::trim).filter(|id| !id.is_empty());
    crate::run_state::load_run_for_view(run_id.ok_or_else(|| anyhow!("discussion_run_id_required"))?)
}

/// What the user already saved about a line or an account, from the live
/// memory: `{ "note", "date", "reworded", "themes", "full_analysis_requested" }`.
pub fn saved_memory(scope: &ChatScope) -> Result<Value> {
    let run_state = discussed_run(scope)?;
    let store = crate::native_mcp_analysis::line_memory_read();
    let entry = match scope.kind.as_str() {
        "line" => chat_context::line_memory(&run_state, &store, scope.ticker.as_deref().unwrap_or_default()),
        "synthesis" => {
            let account = run_state.get("account").and_then(Value::as_str).unwrap_or_default();
            json!({ "user_action": crate::user_memory::account_action(&store, account) })
        }
        other => return Err(anyhow!("discussion_scope_not_saved:{other}")),
    };
    let mut saved = crate::user_memory::current_note(entry.get("user_action"));
    let account = run_state.get("account").and_then(Value::as_str).unwrap_or_default();
    saved["full_analysis_requested"] =
        json!(entry.get(crate::stable_lines::REQUESTS_FIELD).and_then(|r| r.get(account)).is_some());
    saved["themes"] = entry.get("news_themes").filter(|t| t.is_array()).cloned().unwrap_or_else(|| json!([]));
    Ok(saved)
}

/// Store what the user kept of a discussion where its scope says: the line's
/// memory, or that of the analysed account.
pub fn save_discussion(
    scope: &ChatScope,
    note: Option<&str>,
    reasoning: Option<&str>,
    news_themes: Option<Vec<String>>,
) -> Result<()> {
    let run_state = discussed_run(scope)?;
    match scope.kind.as_str() {
        "line" => {
            let ticker = scope.ticker.as_deref().unwrap_or_default();
            let resolved = crate::native_mcp_analysis::lookup_resolved_symbol_from_state_value(&run_state, ticker);
            crate::native_mcp_analysis::save_line_statement(ticker, resolved.as_deref(), note, reasoning, news_themes)
        }
        "synthesis" => {
            let account = run_state.get("account").and_then(Value::as_str).unwrap_or_default();
            crate::native_mcp_analysis::save_account_statement(account, note, reasoning)
        }
        other => Err(anyhow!("discussion_scope_not_saved:{other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_prompt_is_the_context_then_the_conversation_in_order() {
        let history = [
            json!({ "role": "assistant", "content": "Parlons d'Acme." }),
            json!({ "role": "user", "content": "Je vise 45 EUR." }),
        ];
        let prompt = build_chat_prompt("CONTEXTE", &history, "Tu en penses quoi ?");
        assert!(prompt.starts_with("CONTEXTE\n\nCONVERSATION\nAlfred : Parlons d'Acme.\n\nUtilisateur : Je vise 45 EUR.\n\nUtilisateur : Tu en penses quoi ?"), "{prompt}");
    }

    #[test]
    fn a_summary_keeps_the_user_apart_from_the_conclusion() {
        let kept = parse_summary("```json\n{\"note\": \" Je vise 45 EUR. \", \"raisonnement\": \"\"}\n```").unwrap();
        assert_eq!(kept, json!({ "note": "Je vise 45 EUR.", "reasoning": "" }));
        assert!(parse_summary("Desole, je ne peux pas.").is_err());
        assert!(SUMMARY_BRIEF.contains("{subject}"));
    }
}
