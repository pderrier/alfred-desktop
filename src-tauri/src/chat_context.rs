//! What Alfred knows when the user talks to him: one persona and one set of
//! facts for every chat entry point (synthesis, line, home summary, overlay
//! suggestions), in every LLM mode.
//!
//! The UI only says WHERE the discussion is ([`ChatScope`]); the facts are
//! assembled here from the run state and the line memory, so an answer never
//! needs a tool call. The one tool a chat may use, [`DOSSIER_TOOL`], re-reads
//! the same rendering for another line: pure read, no network, no write.

use anyhow::{anyhow, Result};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::llm_prompts::{signal_key, truncate_chars};
use crate::strategy_context::held_facts;
use crate::user_memory;

/// Name of the read-only tool offered to the chat (and to nothing else).
pub(crate) const DOSSIER_TOOL: &str = "get_line_dossier";

/// Who speaks — every chat, whatever its subject.
pub(crate) const ALFRED_VOICE: &str = "Tu es Alfred, le conseiller financier de la personne qui te parle. Tu la connais, tu la tutoies et tu lui parles en francais correctement accentue, a la premiere personne.
- Tu conseilles : tu prends position, tu dis ce que tu ferais et pourquoi, ce que cela protege ou ouvre, et ce qui te ferait changer d'avis. Tu ne te contentes pas de repondre.
- Reste concis et concret : quelques phrases, pas de rapport.
- Tu ne parles jamais de ton fonctionnement (outils, MCP, runs, fichiers, contexte transmis), ni d'« Alfred » comme d'un systeme distinct de toi.
- Tu ne parles que de ses finances et de son utilisation de l'application ; decline poliment le reste.";

/// How Alfred handles facts and disagreements — chats about a portfolio.
pub(crate) const ALFRED_FACTS_RULES: &str = "LES FAITS
- Les faits ci-dessous sont ce que tu sais de son portefeuille : appuie-toi dessus et ne dis jamais que tu ne peux pas y acceder. S'il te manque vraiment une information, nomme-la simplement (« je n'ai pas le cours de X »), sans excuse technique.
- Ne confonds jamais le COURS d'un titre (prix d'une action) et la VALEUR de la ligne (quantite x cours). Si un chiffre peut designer l'un ou l'autre, dis lequel tu emploies.
- S'il conteste un chiffre, verifie-le dans les faits et montre le calcul (quantite x cours = valeur). S'il a raison, corrige-toi ; sinon explique l'ecart. Si deux faits se contredisent, dis-le tel quel. Ne cede pas pour lui faire plaisir et n'invente pas d'explication, notamment sur ce qu'il aurait confondu.
- Les signaux et ordres ci-dessous sont tes recommandations du jour de l'analyse : tu peux les defendre, les nuancer ou reconnaitre qu'un element nouveau les remet en cause.";

const SHORT_REASON_CHARS: usize = 180;
const ORDER_CHARS: usize = 260;
const DETAIL_CHARS: usize = 700;
const NOTE_CHARS: usize = 600;
const LETTER_CHARS: usize = 2600;
const HEADLINES: usize = 6;

/// Where the discussion takes place. The UI's `chatScope`; its keys are pinned
/// by `test/discussion.test.js`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct ChatScope {
    /// `synthesis` (a run's portfolio), `line` (one line of it), `global`
    /// (every account), `topic` (setup, CSV import: no portfolio fact).
    pub kind: String,
    pub run_id: Option<String>,
    pub ticker: Option<String>,
    /// What this discussion is about, in the UI's words.
    pub topic: Option<String>,
}

fn text<'a>(value: Option<&'a Value>) -> &'a str {
    value.and_then(Value::as_str).unwrap_or("").trim()
}

fn array<'a>(value: Option<&'a Value>) -> &'a [Value] {
    value.and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[])
}

/// French decimal rendering without trailing zeros (`43,86`, `100`, `0,2417`).
fn number(value: f64) -> String {
    let decimals = if value != 0.0 && value.abs() < 1.0 { 4 } else { 2 };
    let raw = format!("{value:.decimals$}");
    let trimmed = if raw.contains('.') { raw.trim_end_matches('0').trim_end_matches('.') } else { &raw };
    trimmed.replace('.', ",")
}

/// A number of shares: every decimal that counts, so that « tout vendre » is
/// the same quantity here, in the orders and in the holding.
fn shares(value: f64) -> String {
    crate::strategy_context::quantity_text(value).replace('.', ",")
}

fn eur(value: f64) -> String {
    format!("{} EUR", number(value))
}

fn portfolio(run_state: &Value) -> Value {
    run_state.get("portfolio").cloned().unwrap_or_else(|| json!({}))
}

fn positions(run_state: &Value) -> Vec<Value> {
    array(portfolio(run_state).get("positions")).to_vec()
}

fn recommendation<'a>(run_state: &'a Value, ticker: &str, watchlist: bool) -> Option<&'a Value> {
    array(run_state.get("pending_recommandations"))
        .iter()
        .find(|r| text(r.get("ticker")).eq_ignore_ascii_case(ticker) && (text(r.get("type")) == "watchlist") == watchlist)
}

pub(crate) fn line_memory(run_state: &Value, store: &Value, ticker: &str) -> Value {
    let resolved = crate::native_mcp_analysis::lookup_resolved_symbol_from_state_value(run_state, ticker);
    let entry = crate::native_mcp_analysis::read_line_memory_entry(store, ticker, resolved.as_deref());
    crate::native_mcp_analysis::sanitize_entry_for_banned_runs(&entry, &crate::run_deletion::load_banned_run_ids())
}

/// « 100 titres x 0,6 EUR = 60 EUR (4,2% du portefeuille), PRU …, PV … » plus
/// the listing's own quote when it is in another currency.
fn holding(run_state: &Value, position: &Value, total: f64) -> String {
    use crate::native_collection_helpers::{compute_weight_pct, market_quote_currency, unconverted_quote_currency};
    let facts = held_facts(position);
    let quantity = facts.quantity.map(|q| format!("{} titres", shares(q))).unwrap_or_else(|| "quantite inconnue".into());
    let mut out = match (unconverted_quote_currency(position), facts.price_eur, facts.value_eur) {
        (Some(currency), _, _) => format!("{quantity}, cours en {currency} non converti en EUR (valeur inconnue)"),
        (None, Some(price), Some(value)) => format!(
            "{quantity} x cours {} = valeur {} ({}% du portefeuille)",
            eur(price),
            eur(value),
            number(compute_weight_pct(value, total))
        ),
        (None, _, Some(value)) => format!("{quantity}, valeur {}", eur(value)),
        _ => format!("{quantity}, valeur inconnue"),
    };
    if let Some(cost) = position.get("prix_revient").and_then(Value::as_f64).filter(|v| *v > 0.0) {
        out.push_str(&format!(", prix de revient {}", eur(cost)));
    }
    if let Some(gain) = position.get("plus_moins_value_pct").and_then(Value::as_f64) {
        out.push_str(&format!(", plus-value {}%", number(gain)));
    }
    let ticker = text(position.get("ticker")).to_uppercase();
    if let Some(market) = run_state.get("market").and_then(|m| m.get(&ticker)) {
        let quote = market.get("prix_actuel").and_then(Value::as_f64).filter(|p| *p > 0.0);
        if let (Some(price), Some(currency)) = (quote, market_quote_currency(market).filter(|c| *c != "EUR")) {
            out.push_str(&format!(", cours releve sur le marche {} {currency}", number(price)));
        }
    }
    out
}

fn signal_facts(rec: Option<&Value>) -> String {
    match rec {
        Some(rec) => format!("{} (conviction {})", signal_key(text(rec.get("signal"))), text(rec.get("conviction"))),
        None => "pas encore analysee".to_string(),
    }
}

/// Date, account, totals, cash and strategy of the run.
fn portfolio_header(run_state: &Value) -> Vec<String> {
    let portfolio = portfolio(run_state);
    let rows = positions(run_state);
    let amount = |key: &str| portfolio.get(key).and_then(Value::as_f64).map(eur).unwrap_or_else(|| "inconnue".into());
    let date: String = [run_state.get("updated_at"), run_state.get("created_at")]
        .into_iter()
        .map(text)
        .find(|d| !d.is_empty())
        .unwrap_or("date inconnue")
        .chars()
        .take(10)
        .collect();
    let strategy = text(run_state.get("agent_guidelines"));
    vec![
        format!("Compte : {} — analyse du {date}", text(run_state.get("account"))),
        format!(
            "Valeur {} | plus-value {} | liquidites {} | {} lignes detenues",
            amount("valeur_totale"),
            amount("plus_value_totale"),
            crate::llm_prompts::render_cash_for_prompt(&portfolio),
            rows.len()
        ),
        format!("Sa strategie, dans ses mots : {}", if strategy.is_empty() { "non renseignee" } else { strategy }),
    ]
}

/// Every ticker of the run, held lines first, each once.
fn tickers(run_state: &Value) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    positions(run_state)
        .iter()
        .chain(array(run_state.get("pending_recommandations")))
        .map(|p| text(p.get("ticker")).to_uppercase())
        .filter(|t| !t.is_empty() && seen.insert(t.clone()))
        .collect()
}

/// What he said about the account and about `tickers`.
fn user_words_section(run_state: &Value, store: &Value, tickers: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let account = user_memory::account_action(store, text(run_state.get("account")));
    let about_account = user_memory::render(account, NOTE_CHARS, 3);
    if !about_account.is_empty() {
        out.push("A propos de ce compte :".to_string());
        out.extend(about_account);
    }
    for ticker in tickers {
        let memory = line_memory(run_state, store, ticker);
        if user_memory::speaks(memory.get("user_action")) {
            out.push(format!("A propos de {ticker} :"));
            out.extend(user_memory::render(memory.get("user_action"), NOTE_CHARS, 1));
        }
    }
    if !out.is_empty() {
        out.insert(0, "\nCE QU'IL T'A DIT".to_string());
    }
    out
}

/// The run's letter, orders and allocation.
fn letter_section(run_state: &Value) -> Vec<String> {
    let Some(report) = run_state.get("composed_payload").filter(|p| p.is_object()) else {
        return vec!["\nTA SYNTHESE : pas encore redigee pour cette analyse.".to_string()];
    };
    let mut out = vec![format!("\nTA SYNTHESE\n{}", truncate_chars(text(report.get("synthese_marche")), LETTER_CHARS))];
    let actions = array(report.get("actions_immediates"));
    if !actions.is_empty() {
        out.push("Tes ordres proposes :".to_string());
        for action in actions {
            let field = |key: &str| action.get(key).and_then(Value::as_f64);
            out.push(format!(
                "- {} {} : {} titres, limite {}, environ {} — {}",
                text(action.get("action")),
                text(action.get("ticker")),
                field("quantity").map(shares).unwrap_or_else(|| "?".into()),
                field("limit_price").map(|price| format!("{} EUR", crate::strategy_context::price_text(price).replace('.', ","))).unwrap_or_else(|| {
                    if text(action.get("order_type")).eq_ignore_ascii_case("LIMIT") { "a preciser" } else { "au marche" }.into()
                }),
                field("estimated_amount_eur").map(eur).unwrap_or_else(|| "?".into()),
                text(action.get("rationale")),
            ));
        }
    }
    let next = text(report.get("prochaine_analyse"));
    if !next.is_empty() {
        out.push(format!("Prochaine analyse : {}", truncate_chars(next, DETAIL_CHARS)));
    }
    out
}

/// One row per held position (a ticker held twice has two rows) and per
/// watchlist line. `reasons`: with the short reasoning and the order.
fn lines_section(run_state: &Value, store: &Value, reasons: bool) -> Vec<String> {
    let rows = positions(run_state);
    let total = crate::native_collection_helpers::valued_positions_total(&rows);
    let run_id = text(run_state.get("run_id"));
    let mut out = vec!["\nTOUTES SES LIGNES".to_string()];
    let describe = |ticker: &str, name: &str, held: Option<String>, rec: Option<&Value>| {
        let mut parts = vec![format!("- {ticker} ({name}) : {}", held.unwrap_or_else(|| "a surveiller, non detenue".into()))];
        parts.push(signal_facts(rec));
        if let Some(rec) = rec.filter(|_| reasons) {
            let memory = line_memory(run_state, store, ticker);
            let change = crate::synthesis_letter::signal_change(&memory, run_id, text(rec.get("signal")));
            if let Some(previous) = change.get("previous").and_then(Value::as_str) {
                parts.push(format!("avant {} ({})", previous, text(change.get("date"))));
            }
            for (label, field, max) in
                [("pourquoi", "synthese", SHORT_REASON_CHARS), ("ordre", "action_recommandee", ORDER_CHARS)]
            {
                let value = text(rec.get(field));
                if !value.is_empty() {
                    parts.push(format!("{label} : {}", truncate_chars(value, max)));
                }
            }
        }
        parts.join(" | ")
    };
    for position in &rows {
        let ticker = text(position.get("ticker")).to_uppercase();
        out.push(describe(
            &ticker,
            text(position.get("nom")),
            Some(holding(run_state, position, total)),
            recommendation(run_state, &ticker, false),
        ));
    }
    for rec in array(run_state.get("pending_recommandations")).iter().filter(|r| text(r.get("type")) == "watchlist") {
        out.push(describe(&text(rec.get("ticker")).to_uppercase(), text(rec.get("nom")), None, Some(rec)));
    }
    out
}

/// Everything known about one line: holding, quote, full analysis, order,
/// news, indicators and memory. `Err` when the run has no such line.
pub(crate) fn line_dossier(run_state: &Value, store: &Value, ticker: &str) -> Result<String> {
    let ticker = ticker.trim().rsplit(':').next().unwrap_or_default().to_uppercase();
    let rows = positions(run_state);
    let total = crate::native_collection_helpers::valued_positions_total(&rows);
    let held: Vec<&Value> = rows.iter().filter(|p| text(p.get("ticker")).eq_ignore_ascii_case(&ticker)).collect();
    let rec = recommendation(run_state, &ticker, false).or_else(|| recommendation(run_state, &ticker, true));
    if held.is_empty() && rec.is_none() {
        return Err(anyhow!("line_not_found:{ticker}"));
    }
    let name = [held.first().and_then(|p| p.get("nom")), rec.and_then(|r| r.get("nom"))]
        .into_iter()
        .map(text)
        .find(|n| !n.is_empty())
        .unwrap_or_default();
    let mut out = vec![format!("DOSSIER DE {ticker} ({name})")];
    if held.is_empty() {
        out.push("- Non detenue (a surveiller).".to_string());
    }
    for position in &held {
        out.push(format!("- Detention : {}", holding(run_state, position, total)));
    }
    out.push(format!("- Ta recommandation : {}", signal_facts(rec)));
    if let Some(rec) = rec {
        for (label, field) in [
            ("Ordre propose", "action_recommandee"),
            ("Conclusion", "synthese"),
            ("Technique", "analyse_technique"),
            ("Fondamentaux", "analyse_fondamentale"),
            ("Sentiment", "analyse_sentiment"),
            ("Actualites", "deep_news_summary"),
            ("Interet d'un nouvel euro", "attractivite_raison"),
            ("Ecart a sa strategie", "strategie_justification"),
            ("A reanalyser", "reanalyse_reason"),
        ] {
            let value = text(rec.get(field));
            if !value.is_empty() {
                out.push(format!("- {label} : {}", truncate_chars(value, DETAIL_CHARS)));
            }
        }
        for (label, field) in [("Raisons", "raisons_principales"), ("Risques", "risques"), ("Attendu", "catalyseurs")] {
            let items: Vec<&str> = array(rec.get(field)).iter().filter_map(Value::as_str).take(5).collect();
            if !items.is_empty() {
                out.push(format!("- {label} : {}", items.join(" ; ")));
            }
        }
    }
    if let Some(market) = run_state.get("market").and_then(|m| m.get(&ticker)) {
        let ratios: Vec<String> = [
            ("PER", "pe_ratio"),
            ("croissance du CA %", "revenue_growth"),
            ("marge nette %", "profit_margin"),
            ("dette/fonds propres", "debt_to_equity"),
        ]
        .into_iter()
        .filter_map(|(label, key)| market.get(key).and_then(Value::as_f64).map(|v| format!("{label} {}", number(v))))
        .collect();
        if !ratios.is_empty() {
            out.push(format!("- Ratios : {}", ratios.join(", ")));
        }
    }
    let headlines: Vec<&str> = array(run_state.get("news").and_then(|n| n.get(&ticker)).and_then(|n| n.get("articles")))
        .iter()
        .map(|a| text(a.get("titre").or_else(|| a.get("title"))))
        .filter(|t| !t.is_empty())
        .take(HEADLINES)
        .collect();
    if !headlines.is_empty() {
        out.push(format!("- Titres recents : {}", headlines.join(" ; ")));
    }
    if let Some(snapshot) = run_state.get("technicals").and_then(|t| t.get(&ticker)).filter(|t| t.is_object()) {
        out.push(crate::llm_prompts::technical_facts(Some(snapshot)));
    }
    let memory = line_memory(run_state, store, &ticker);
    out.push(crate::llm_prompts::render_line_memory(Some(&memory)));
    Ok(out.join("\n"))
}

fn dossier_tool_rule(run_id: &str) -> String {
    format!(
        "LECTURE FACULTATIVE : `{DOSSIER_TOOL}(run_id=\"{run_id}\", ticker=\"…\")` relit le dossier complet d'une ligne. \
         C'est le seul outil d'Alfred que tu peux appeler ici, et seulement s'il te manque un detail : les faits ci-dessus \
         suffisent presque toujours. Tu ne fais que lire : jamais de finalize_report, validate_*, persist_* ni ban_*, \
         et aucune commande."
    )
}

/// The portfolio facts of a run for a discussion about it (`ticker`: about
/// that line). Pure.
pub(crate) fn run_facts(run_state: &Value, store: &Value, ticker: Option<&str>) -> Result<String> {
    let mut out = vec!["SON PORTEFEUILLE".to_string()];
    out.extend(portfolio_header(run_state));
    let macro_section = crate::macro_briefing::build_macro_briefing_section(run_state);
    if !macro_section.trim().is_empty() {
        out.push(macro_section);
    }
    match ticker {
        Some(ticker) => {
            out.push(format!("\n{}", line_dossier(run_state, store, ticker)?));
            out.extend(user_words_section(run_state, store, &[]));
            out.extend(letter_section(run_state));
            out.extend(lines_section(run_state, store, false));
        }
        None => {
            out.extend(letter_section(run_state));
            out.extend(user_words_section(run_state, store, &tickers(run_state)));
            out.extend(lines_section(run_state, store, true));
        }
    }
    let operations = crate::strategy_context::recent_account_operations(run_state);
    if !operations.is_empty() {
        out.push("\nOPERATIONS RECENTES DU COMPTE (+ = encaissement, - = decaissement)".to_string());
        out.extend(operations);
    }
    Ok(out.join("\n"))
}

/// What Alfred knows of the accounts when none was analysed to the end.
const NO_FINISHED_RUN: &str = "Aucune analyse terminee pour l'instant : tu ne connais encore ni ses comptes, ni ses lignes. Dis-le-lui simplement et propose-lui de lancer une premiere analyse.";

/// One block per run: its account, what Alfred advised there, every line in
/// short, and what the user said about them.
fn accounts_facts(runs: &[Value], store: &Value) -> String {
    let mut out = vec!["SES COMPTES".to_string()];
    if runs.is_empty() {
        out.push(NO_FINISHED_RUN.to_string());
    }
    for run_state in runs {
        out.push(String::new());
        out.extend(portfolio_header(run_state));
        out.extend(letter_section(run_state));
        out.extend(user_words_section(run_state, store, &tickers(run_state)));
        out.extend(lines_section(run_state, store, false));
    }
    out.join("\n")
}

/// The latest finished run of every account the user shows, from the run
/// summaries (newest first). An account is found however old its last run is;
/// one full run is loaded per account.
fn latest_run_per_account(
    summaries: &[Value],
    hidden: &std::collections::HashSet<String>,
    load: impl Fn(&str) -> Option<Value>,
) -> Vec<Value> {
    let mut found = std::collections::HashSet::new();
    summaries
        .iter()
        .filter(|summary| text(summary.get("status")).starts_with("completed"))
        .filter_map(|summary| {
            let account = text(summary.get("account"));
            if hidden.contains(account) || found.contains(account) {
                return None;
            }
            let run = load(text(summary.get("run_id"))).filter(|r| r.get("composed_payload").is_some_and(Value::is_object))?;
            found.insert(account.to_string());
            Some(run)
        })
        .collect()
}

fn latest_runs() -> Vec<Value> {
    latest_run_per_account(
        &crate::run_state::load_run_history(usize::MAX).unwrap_or_default(),
        &crate::run_state::hidden_account_names(),
        |run_id| crate::run_state::load_run_for_view(run_id).ok(),
    )
}

/// The system context of a chat: persona, facts of its scope, subject.
/// `Err` when the scope names a run or a line that does not exist — the user
/// sees that error rather than an Alfred without his facts.
pub(crate) fn build(scope: &ChatScope) -> Result<String> {
    let store = crate::native_mcp_analysis::line_memory_read();
    let named = |value: &Option<String>| value.as_deref().map(str::trim).filter(|v| !v.is_empty()).map(String::from);
    let run_id = named(&scope.run_id);
    let facts = match scope.kind.as_str() {
        "topic" => None,
        "global" => Some(accounts_facts(&latest_runs(), &store)),
        "synthesis" | "line" => {
            let run_id = run_id.ok_or_else(|| anyhow!("chat_run_id_required"))?;
            let run_state = crate::run_state::load_run_for_view(&run_id)?;
            let ticker = match scope.kind.as_str() {
                "line" => Some(named(&scope.ticker).ok_or_else(|| anyhow!("chat_ticker_required"))?),
                _ => None,
            };
            Some(format!("{}\n\n{}", run_facts(&run_state, &store, ticker.as_deref())?, dossier_tool_rule(&run_id)))
        }
        other => return Err(anyhow!("chat_scope_unknown:{other}")),
    };
    let mut out = vec![ALFRED_VOICE.to_string()];
    if let Some(facts) = facts {
        out.push(format!("{ALFRED_FACTS_RULES}\n- {}", user_memory::USER_WORDS_RULE));
        out.push(facts);
    }
    if let Some(topic) = named(&scope.topic) {
        out.push(format!("SUJET DE CETTE DISCUSSION\n{topic}"));
    }
    Ok(out.join("\n\n"))
}

// ── The read-only tool ──────────────────────────────────────────────────────

/// Definition of [`DOSSIER_TOOL`], listed only for a server or a request
/// that names it (never offered to the analyses).
pub(crate) fn dossier_tool_definition() -> Value {
    json!({
        "name": DOSSIER_TOOL,
        "description": "Read the full dossier of one line of a finished analysis (holding, price, analysis, order, news, memory). Read-only.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "run_id": { "type": "string", "description": "The run ID given in the conversation context" },
                "ticker": { "type": "string", "description": "Ticker of the line, as listed in the context" }
            },
            "required": ["run_id", "ticker"]
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_state() -> Value {
        json!({
            "run_id": "run-demo", "account": "Compte Demo A", "updated_at": "2026-05-10T09:00:00Z",
            "agent_guidelines": "Des revenus reguliers.",
            "portfolio": {
                "valeur_totale": 1000.0, "plus_value_totale": 50.0, "liquidites": 120.0, "liquidites_known": true,
                "positions": [
                    { "ticker": "ACME", "nom": "Acme SA", "quantite": 10.5, "prix_actuel": 40.0, "valeur_actuelle": 420.0, "prix_revient": 30.0, "plus_moins_value_pct": 33.33 },
                    { "ticker": "BOLT", "nom": "Bolt Inc", "quantite": 100.0, "prix_actuel": 5.8, "valeur_actuelle": 580.0 },
                    { "ticker": "ACME", "nom": "Acme SA", "quantite": 0.0, "valeur_actuelle": 0.0 },
                ],
            },
            "market": { "BOLT": { "prix_actuel": 2.5, "currency": "USD", "pe_ratio": 12.0 } },
            "news": { "ACME": { "articles": [{ "titre": "Acme signe un contrat" }] } },
            "pending_recommandations": [
                { "ticker": "ACME", "type": "position", "signal": "ALLEGEMENT", "conviction": "forte", "synthese": "La marge recule.",
                  "action_recommandee": "Vendre 4 titres a 41 EUR.", "analyse_technique": "Sous sa moyenne.", "raisons_principales": ["Marge en baisse"] },
                { "ticker": "BOLT", "type": "position", "signal": "CONSERVER", "conviction": "moderee", "synthese": "Rien de neuf." },
                { "ticker": "WWW", "nom": "Watch", "type": "watchlist", "signal": "SURVEILLER", "conviction": "faible", "synthese": "Trop chere." },
            ],
            "composed_payload": {
                "synthese_marche": "Je te propose d'alleger Acme.",
                "actions_immediates": [{ "ticker": "ACME", "action": "ALLEGEMENT", "quantity": 4, "limit_price": 41.0, "estimated_amount_eur": 164.0, "rationale": "Proteger le gain." }],
            },
        })
    }

    fn store() -> Value {
        json!({
            "by_ticker": {
                "ACME": { "schema_version": 2, "ticker": "ACME", "signal_history": [{ "run_id": "old", "date": "2026-05-01", "signal": "CONSERVER" }],
                          "memory_narrative": "Cycle haut.", "user_action": { "note": "Je vise 45 EUR.", "date": "2026-05-04" } },
                "_PORTFOLIO": { "user_action": { "note": "Vieille remarque melangee.", "date": "2026-04-17" } },
            },
            "account_memory": {
                "Compte Demo A": { "user_action": { "note": "Je veux moins de risque ici.", "date": "2026-05-03" } },
                "Compte Demo B": { "user_action": { "note": "Compte de paris.", "date": "2026-05-03" } },
            },
        })
    }

    #[test]
    fn synthesis_facts_answer_without_any_tool() {
        let facts = run_facts(&run_state(), &store(), None).unwrap();
        for expected in [
            "Compte : Compte Demo A — analyse du 2026-05-10",
            "liquidites 120€",
            "Des revenus reguliers.",
            "- ACME (Acme SA) : 10,5 titres x cours 40 EUR = valeur 420 EUR (42% du portefeuille), prix de revient 30 EUR, plus-value 33,33% | ALLEGEMENT (conviction forte) | avant CONSERVER (2026-05-01) | pourquoi : La marge recule. | ordre : Vendre 4 titres a 41 EUR.",
            // The listing's own quote never passes for the EUR price.
            "- BOLT (Bolt Inc) : 100 titres x cours 5,8 EUR = valeur 580 EUR (58% du portefeuille), cours releve sur le marche 2,5 USD",
            "- WWW (Watch) : a surveiller, non detenue",
            "- ALLEGEMENT ACME : 4 titres, limite 41 EUR, environ 164 EUR — Proteger le gain.",
            "- Note de l'utilisateur (2026-05-04): Je vise 45 EUR.",
            "- Note de l'utilisateur (2026-05-03): Je veux moins de risque ici.",
        ] {
            assert!(facts.contains(expected), "missing `{expected}`:\n{facts}");
        }
        assert_eq!(facts.matches("- ACME (Acme SA)").count(), 2, "both rows of a ticker held twice");
        assert!(!facts.contains("Compte de paris") && !facts.contains("melangee"), "{facts}");
    }

    #[test]
    fn line_facts_carry_the_full_dossier_of_the_named_line() {
        let facts = run_facts(&run_state(), &store(), Some("acme")).unwrap();
        for expected in [
            "DOSSIER DE ACME (Acme SA)",
            "- Detention : 10,5 titres x cours 40 EUR = valeur 420 EUR",
            "- Ordre propose : Vendre 4 titres a 41 EUR.",
            "- Technique : Sous sa moyenne.",
            "- Titres recents : Acme signe un contrat",
            "- These: Cycle haut.",
            "Je vise 45 EUR.",
        ] {
            assert!(facts.contains(expected), "missing `{expected}`:\n{facts}");
        }
        assert!(line_dossier(&run_state(), &store(), "position:BOLT").is_ok(), "accepts a line id");
        assert!(line_dossier(&run_state(), &store(), "NOPE").is_err());
    }

    #[test]
    fn every_scope_knows_the_lines_and_the_line_scope_the_macro_context() {
        let mut run = run_state();
        run["macro_briefing"] = json!({ "vix": { "value": 16.2, "as_of": "2026-05-10" } });
        run["technicals"] = json!({ "ACME": { "as_of": "2026-05-10", "source": "yahoo", "samples": 252, "indicators": { "rsi_14": 55.0 } } });
        let expected_macro = crate::macro_briefing::build_macro_briefing_section(&run);
        assert!(!expected_macro.trim().is_empty(), "fixture");
        let line = run_facts(&run, &store(), Some("ACME")).unwrap();
        assert!(line.contains(expected_macro.trim()), "{line}");
        assert!(line.contains("TECHNIQUE (au 2026-05-10) :"), "no source, no sample count: {line}");

        let global = accounts_facts(&[run], &store());
        for expected in [
            "plus-value 33,33% | ALLEGEMENT (conviction forte)\n",
            "- WWW (Watch) : a surveiller, non detenue",
            "Je vise 45 EUR.",
            "Je veux moins de risque ici.",
        ] {
            assert!(global.contains(expected), "missing `{expected}`:\n{global}");
        }
        assert!(!global.contains("pourquoi :"), "compact rows: {global}");
        assert!(accounts_facts(&[], &store()).contains(NO_FINISHED_RUN));
    }

    #[test]
    fn every_shown_account_is_found_however_old_its_last_run() {
        let summary = |id: &str, account: &str, status: &str| json!({ "run_id": id, "account": account, "status": status });
        let mut summaries = vec![summary("a-failed", "A", "failed")];
        summaries.extend((0..40).map(|i| summary(&format!("a{i}"), "A", "completed")));
        summaries.push(summary("hidden", "Masque", "completed"));
        summaries.push(summary("b-empty", "B", "completed"));
        summaries.push(summary("b-old", "B", "completed_degraded"));
        let loads = std::cell::RefCell::new(Vec::new());
        let runs = latest_run_per_account(&summaries, &["Masque".to_string()].into(), |id| {
            loads.borrow_mut().push(id.to_string());
            Some(if id == "b-empty" { json!({ "run_id": id }) } else { json!({ "run_id": id, "composed_payload": {} }) })
        });
        let found: Vec<&str> = runs.iter().map(|r| text(r.get("run_id"))).collect();
        assert_eq!(found, ["a0", "b-old"]);
        assert_eq!(*loads.borrow(), ["a0", "b-empty", "b-old"], "one run read per account, hidden ones never");
    }

    #[test]
    fn fractional_shares_are_never_rounded() {
        let position = json!({ "ticker": "FRAC", "quantite": 2.3456, "prix_actuel": 10.0, "valeur_actuelle": 23.456 });
        assert!(holding(&json!({}), &position, 23.456).starts_with("2,3456 titres x cours 10 EUR"));
    }

    #[test]
    fn one_persona_for_every_scope_and_a_missing_run_is_an_error() {
        let topic = build(&ChatScope { kind: "topic".into(), topic: Some("Import CSV".into()), ..Default::default() }).unwrap();
        assert!(topic.starts_with(ALFRED_VOICE) && topic.contains("Import CSV"));
        assert!(!topic.contains("SON PORTEFEUILLE"));
        for kind in ["synthesis", "line", ""] {
            assert!(build(&ChatScope { kind: kind.into(), ..Default::default() }).is_err(), "{kind}");
        }
    }

    #[test]
    fn numbers_read_in_french_without_noise() {
        assert_eq!(number(43.86), "43,86");
        assert_eq!(number(100.0), "100");
        assert_eq!(number(0.2417), "0,2417");
        assert_eq!(number(0.0), "0");
        assert_eq!(number(-12.5), "-12,5");
    }
}
