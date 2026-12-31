//! Strategy coherence — the portfolio-level context and rules that make the
//! per-line analysis and the global synthesis follow the investor's stated
//! strategy (run 01a2b270f2fd: 0 buy signal on 36 lines, no allocation of a
//! 14-month cash reserve, a sale contradicting the "keep small lines" rule,
//! and a synthesis complaining it had neither signals nor weights).
//!
//! Single source for BOTH LLM modes (parity contract,
//! `docs/llm-mode-parity-contract.md`):
//!
//! * line level — `line_portfolio_context` is returned by the shared
//!   `get_line_data` tool (codex reads it as JSON, native renders it with
//!   `render_line_portfolio_context`); the schema/rubric lines below are
//!   injected verbatim into every line-prompt builder;
//! * synthesis level — `build_synthesis_decision_context` +
//!   `SYNTHESIS_DECISION_RULES` are injected verbatim into the codex and
//!   native synthesis prompts, and `envelope_allocation_issues` is enforced
//!   by the shared `validate_synthesis` tool.
//!
//! The investor's guidelines are free text: they are passed VERBATIM to the
//! model and never keyword-parsed here. What code checks is structured output
//! the model fills from its own reading of them (`strategie_conformite`,
//! `allocation_enveloppe`).

use serde_json::{json, Value};

use crate::llm_prompts::render_cash_for_prompt;

// ── Line level ──────────────────────────────────────────────────────────────

/// A4 — conviction rubric injected into every line-prompt builder.
pub(crate) const CONVICTION_RUBRIC: &str = "CONVICTION (choisis selon ces criteres, pas par defaut) :
  * forte   = these confirmee par au moins 2 sources independantes parmi technique / fondamentaux / actualites / memoire, donnees fraiches, pas de risque majeur ouvert, et le signal precedent a ete confirme par le marche.
  * moderee = these defendable mais une source manque, est ancienne ou contradictoire, OU un catalyseur incertain est attendu.
  * faible  = donnees partielles ou contradictoires, these non verifiee, ou signal qui contredit le dernier signal sans fait nouveau.
  \"moderee\" n'est PAS la valeur par defaut : si deux lignes ont des dossiers de qualite differente, leurs convictions doivent differer.";

/// A1 — relative attractiveness of a new euro, the ranking key the synthesis
/// uses to allocate the monthly envelope across positions AND watchlist.
pub(crate) const ATTRACTIVENESS_SCHEMA_LINE: &str = "attractivite_nouvel_euro: entier 0-100 = interet d'y placer un euro NOUVEAU aujourd'hui, compare au reste du portefeuille et a la strategie de l'investisseur (0 = aucun, 50 = neutre, 100 = meilleure destination). Independant du signal de detention : une ligne CONSERVER peut valoir 70 si elle est la meilleure destination du prochain versement. attractivite_raison: une phrase concrete (prix d'entree, rendement, potentiel asymetrique, adequation a la strategie).";

/// A3 — structured self-check of a sale/trim against the investor's strategy.
pub(crate) const STRATEGY_CONFORMITY_SCHEMA_LINE: &str = "strategie_conformite (OBLIGATOIRE si signal = VENTE ou ALLEGEMENT et que des DIRECTIVES INVESTISSEUR existent): \"conforme\" si la vente/allegement respecte les directives, sinon \"derogation\" + strategie_justification (fait concret qui justifie de deroger : these cassee, risque de perte definitive, besoin de liquidite...). Exemple : les directives demandent de garder les petites lignes au potentiel asymetrique → vendre une telle ligne est une derogation a justifier.";

/// The strategy and key-level rules as rendered in the `llm_prompts` line builders
/// (line analysis + repair); the codex batch and native builders render the
/// same constants (parity pinned by `line_builders_carry_strategy_rules`).
pub(crate) fn line_strategy_rules() -> String {
    format!(
        "- {ATTRACTIVENESS_SCHEMA_LINE}\n- {}\n- {STRATEGY_CONFORMITY_SCHEMA_LINE}\n{CONVICTION_RUBRIC}",
        crate::card_figures::KEY_LEVEL_SCHEMA_LINE
    )
}

/// Signals that sell or trim a held line.
const DISPOSAL_SIGNALS: [&str; 2] = ["VENTE", "ALLEGEMENT"];

/// Minimum length of a `strategie_justification` (a reason, not a word).
const MIN_JUSTIFICATION_CHARS: usize = 30;

fn text<'a>(value: Option<&'a Value>) -> &'a str {
    value.and_then(|v| v.as_str()).unwrap_or("").trim()
}

fn positions(run_state: &Value) -> Vec<Value> {
    run_state
        .get("portfolio")
        .and_then(|p| p.get("positions"))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default()
}

/// « non valorisee (cours USD non converti en EUR) » — a line whose only
/// quote is in another currency has no EUR value and no weight.
fn unconverted_label(currency: &str) -> String {
    format!("non valorisee (cours {currency} non converti en EUR)")
}

/// Portfolio frame of one line, returned by `get_line_data` (additive field
/// `portfolio_context`): the investor's strategy verbatim, the cash, and the
/// line's weight — so a line is judged against the strategy and the money
/// available, not in isolation. Weights are over the valued lines only
/// (`native_collection_helpers::position_eur_value`).
pub(crate) fn line_portfolio_context(run_state: &Value, ticker: &str) -> Value {
    use crate::native_collection_helpers::{compute_weight_pct, position_eur_value, unconverted_quote_currency, valued_positions_total};
    let portfolio = run_state.get("portfolio").cloned().unwrap_or_else(|| json!({}));
    let rows = positions(run_state);
    let total = valued_positions_total(&rows);
    let row = rows.iter().find(|p| text(p.get("ticker")).eq_ignore_ascii_case(ticker));
    let weight = row
        .and_then(position_eur_value)
        .map(|value| compute_weight_pct(value, total));
    json!({
        "strategie_investisseur": text(run_state.get("agent_guidelines")),
        "liquidites": render_cash_for_prompt(&portfolio),
        "valeur_portefeuille_eur": portfolio.get("valeur_totale").cloned().unwrap_or(Value::Null),
        "poids_ligne_pct": weight,
        "devise_non_convertie": row.and_then(unconverted_quote_currency),
    })
}

/// Native rendering of `line_portfolio_context` (codex reads the same object
/// from the `get_line_data` tool output).
pub(crate) fn render_line_portfolio_context(context: Option<&Value>) -> String {
    let Some(ctx) = context.filter(|c| c.is_object()) else {
        return String::new();
    };
    let strategy = text(ctx.get("strategie_investisseur"));
    let unconverted = text(ctx.get("devise_non_convertie"));
    let weight = match ctx.get("poids_ligne_pct").and_then(|v| v.as_f64()) {
        Some(w) => format!("{w:.1}% du portefeuille"),
        None if !unconverted.is_empty() => unconverted_label(unconverted),
        None => "non detenue".to_string(),
    };
    format!(
        "CONTEXTE PORTEFEUILLE (juge la ligne par rapport a la strategie et a l'argent disponible):\n\
         - Strategie de l'investisseur: {}\n\
         - Liquidites: {}\n\
         - Poids de cette ligne: {weight}",
        if strategy.is_empty() { "non renseignee" } else { strategy },
        text(ctx.get("liquidites")),
    )
}

/// A1 — out-of-range attractiveness is a hard issue; a missing one a
/// warning (the synthesis then ranks the line on signal/conviction only).
pub(crate) fn attractiveness_issues(rec: &Value) -> (Option<String>, Option<String>) {
    match rec.get("attractivite_nouvel_euro") {
        None | Some(Value::Null) => (None, Some("attractivite_missing".to_string())),
        Some(v) => match v.as_f64() {
            Some(score) if (0.0..=100.0).contains(&score) => (None, None),
            _ => (Some("invalid_attractivite_nouvel_euro".to_string()), None),
        },
    }
}

/// A3 — a VENTE/ALLEGEMENT on a run with investor guidelines must carry the
/// model's own conformity verdict; a `derogation` needs a concrete reason.
/// Returns the hard issue to send back to the model.
pub(crate) fn strategy_conformity_issue(rec: &Value, has_guidelines: bool) -> Option<String> {
    let signal = text(rec.get("signal")).to_ascii_uppercase();
    if !has_guidelines || !DISPOSAL_SIGNALS.contains(&signal.as_str()) {
        return None;
    }
    match text(rec.get("strategie_conformite")).to_ascii_lowercase().as_str() {
        "conforme" => None,
        "derogation" => (text(rec.get("strategie_justification")).chars().count() < MIN_JUSTIFICATION_CHARS)
            .then(|| "strategie_derogation_unjustified".to_string()),
        _ => Some("strategie_conformite_missing".to_string()),
    }
}

// ── Synthesis level ─────────────────────────────────────────────────────────

/// Buy-allowing signals an envelope allocation may target (held lines and
/// watchlist proposals).
const BUY_SIGNALS: [&str; 5] = ["ACHAT_FORT", "ACHAT", "RENFORCEMENT", "ENTRER", "ACHAT_SUR_REPLI"];

/// Max recent account operations rendered (token budget).
const MAX_OPERATIONS: usize = 10;

/// The envelope cap, one sentence shared by the rules, the schema and the
/// validator's issue (a macro so the prompt constants can `concat!` it).
macro_rules! envelope_cap_rule {
    () => {
        "l'enveloppe est plafonnee par les liquidites disponibles maintenant : le versement mensuel prevu par la strategie s'investit une fois arrive en liquidites, jamais avant"
    };
}

/// A2 — the envelope cap (see `envelope_allocation_issues`).
pub(crate) const ENVELOPE_CAP_RULE: &str = envelope_cap_rule!();

/// A2 — rules injected verbatim in both synthesis prompts.
pub(crate) const SYNTHESIS_DECISION_RULES: &str = concat!("REGLES DE DECISION (obligatoires) :
1. STRATEGIE D'ABORD : chaque decision de la synthese respecte la STRATEGIE DE L'INVESTISSEUR. Si une recommandation par ligne la contredit (colonne strategie = derogation), dis-le et explique ton arbitrage.
2. ENVELOPPE DU MOIS : les liquidites disponibles sont a investir selon la strategie ; ", envelope_cap_rule!(), ". Classe les CANDIDATS (lignes detenues ET watchlist dont le signal permet l'achat : ACHAT_FORT, ACHAT, RENFORCEMENT, ENTRER, ACHAT_SUR_REPLI) par attractivite x conviction x adequation a la strategie, puis repartis l'enveloppe en ordres concrets (montant, prix limite) dans `allocation_enveloppe`. Si aucun candidat ne le justifie, garde le cash et justifie-le precisement dans `allocation_enveloppe.justification_cash` (pourquoi, et quel declencheur fera investir).
3. PONDERATION : hierarchise par impact = poids de la ligne x conviction. Une petite ligne ne passe pas devant une ligne lourde sans raison explicite.
4. Les signaux, poids, convictions, attractivites et operations recentes sont dans le CONTEXTE DE DECISION ci-dessus : ne dis jamais qu'ils te manquent. Les poids du CONTEXTE DE DECISION font foi : ne reprends pas un pourcentage different cite dans une conclusion.
5. ORDRES : une action immediate reprend la quantite et la limite de l'ordre de la ligne (`ordre:` dans les CONCLUSIONS PAR LIGNE). Tu ne t'en ecartes que pour une raison de portefeuille, que tu donnes dans `rationale`. Une vente ne depasse jamais la quantite detenue (colonne detenu).");

/// A2 — schema of the structured envelope allocation (both prompts).
pub(crate) const ALLOCATION_SCHEMA: &str = concat!("allocation_enveloppe (objet JSON, OBLIGATOIRE si des liquidites sont disponibles) :
  {\"enveloppe_eur\": 300.0, \"lignes\": [{\"ticker\": \"MC\", \"montant_eur\": 300.0, \"limit_price\": 512.0}], \"justification_cash\": \"\"}
  - enveloppe_eur : montant a investir maintenant selon la strategie ; ", envelope_cap_rule!(), ".
  - lignes : achats/renforcements chiffres sur des CANDIDATS (signal ACHAT_FORT, ACHAT, RENFORCEMENT, ENTRER, ACHAT_SUR_REPLI), nommes par leur ticker ; la somme des montant_eur couvre l'enveloppe.
  - justification_cash : obligatoire si la somme des lignes est inferieure a l'enveloppe (pourquoi garder le cash, quel declencheur).");

/// Fraction of the envelope an allocation must cover unless the model
/// justifies holding the rest in cash.
const ALLOCATION_COVERAGE: f64 = 0.9;

/// Minimum length of a `justification_cash`.
const MIN_CASH_JUSTIFICATION_CHARS: usize = 40;

fn known_cash(run_state: &Value) -> Option<f64> {
    let portfolio = run_state.get("portfolio")?;
    let known = portfolio.get("liquidites_known").and_then(|v| v.as_bool()).unwrap_or(false);
    known.then(|| portfolio.get("liquidites").and_then(|v| v.as_f64()).unwrap_or(0.0))
}

/// Every name a recommended line can be given by the model: its ticker, its
/// line id (`position:MC`), its canonical symbol (the run's
/// `resolved_symbol`, keyed by `canonical_line_memory_key`) and its ISIN.
/// Upper-cased.
fn line_identities(run_state: &Value, rec: &Value) -> Vec<String> {
    let ticker = text(rec.get("ticker")).to_uppercase();
    let resolved = crate::native_mcp_analysis::lookup_resolved_symbol_from_state_value(run_state, &ticker);
    let position_isin = positions(run_state)
        .iter()
        .find(|p| text(p.get("ticker")).eq_ignore_ascii_case(&ticker))
        .map(|p| text(p.get("isin")).to_string())
        .unwrap_or_default();
    [
        ticker.clone(),
        text(rec.get("line_id")).to_string(),
        crate::native_mcp_analysis::canonical_line_memory_key(&ticker, resolved.as_deref()),
        text(rec.get("isin")).to_string(),
        position_isin,
    ]
    .into_iter()
    .map(|id| id.to_uppercase())
    .filter(|id| !id.is_empty())
    .collect()
}

/// The recommendation an allocation line targets, by any of its identities
/// (the line's `ticker` and/or `line_id`).
fn allocation_target<'a>(run_state: &Value, recs: &'a [Value], line: &Value) -> Option<&'a Value> {
    let names: Vec<String> = ["ticker", "line_id"]
        .iter()
        .map(|k| text(line.get(*k)).to_uppercase())
        .filter(|n| !n.is_empty())
        .collect();
    recs.iter().find(|r| line_identities(run_state, r).iter().any(|id| names.contains(id)))
}

/// A2 — issues of the `allocation_enveloppe` the model sent to
/// `validate_synthesis`. Enforced only when the cash is known and positive:
/// the envelope must be allocated to buy-allowing candidates (with limit
/// prices) or the shortfall justified, and it is capped by the cash
/// ([`ENVELOPE_CAP_RULE`], stated in the rules and the schema too).
pub(crate) fn envelope_allocation_issues(run_state: &Value, allocation: Option<&Value>) -> Vec<String> {
    let Some(cash) = known_cash(run_state).filter(|c| *c > 0.0) else {
        return Vec::new();
    };
    let Some(allocation) = allocation.filter(|a| a.is_object()) else {
        return vec!["allocation_enveloppe_missing".to_string()];
    };
    let mut issues = Vec::new();
    let envelope = allocation.get("enveloppe_eur").and_then(|v| v.as_f64()).unwrap_or(-1.0);
    if envelope < 0.0 {
        issues.push("allocation_enveloppe_amount_invalid".to_string());
    } else if envelope > cash + 1.0 {
        issues.push(format!(
            "allocation_enveloppe_exceeds_cash: enveloppe_eur {envelope:.0} > liquidites disponibles {cash:.0} — \
             plafonne enveloppe_eur a {cash:.0} ({ENVELOPE_CAP_RULE})"
        ));
    }
    let recs = run_state
        .get("pending_recommandations")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut allocated = 0.0;
    for line in allocation.get("lignes").and_then(|v| v.as_array()).into_iter().flatten() {
        let ticker = [text(line.get("ticker")), text(line.get("line_id"))]
            .into_iter()
            .find(|n| !n.is_empty())
            .unwrap_or_default()
            .to_ascii_uppercase();
        let amount = line.get("montant_eur").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let limit = line.get("limit_price").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let signal = allocation_target(run_state, &recs, line)
            .map(|r| crate::llm_prompts::signal_key(text(r.get("signal"))))
            .unwrap_or_default();
        if !BUY_SIGNALS.contains(&signal.as_str()) {
            issues.push(format!("allocation_{ticker}_signal_not_buy"));
        }
        if amount <= 0.0 || limit <= 0.0 {
            issues.push(format!("allocation_{ticker}_amount_or_limit_missing"));
        }
        allocated += amount.max(0.0);
    }
    if allocated > cash + 1.0 {
        issues.push(format!(
            "allocation_exceeds_cash: somme des montant_eur {allocated:.0} > liquidites disponibles {cash:.0}"
        ));
    }
    let justified =
        text(allocation.get("justification_cash")).chars().count() >= MIN_CASH_JUSTIFICATION_CHARS;
    if envelope > 0.0 && allocated < envelope * ALLOCATION_COVERAGE && !justified {
        issues.push("allocation_enveloppe_not_allocated_nor_justified".to_string());
    }
    if envelope == 0.0 && !justified {
        issues.push("allocation_enveloppe_not_allocated_nor_justified".to_string());
    }
    issues
}

/// Quantity, EUR price and EUR value of a position row, each `None` when
/// unknown (a line whose quote is not converted to EUR has no EUR price).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct HeldFacts {
    pub quantity: Option<f64>,
    pub price_eur: Option<f64>,
    pub value_eur: Option<f64>,
}

pub(crate) fn held_facts(position: &Value) -> HeldFacts {
    use crate::native_collection_helpers::{position_eur_value, unconverted_quote_currency};
    let number = |key: &str| position.get(key).and_then(|v| v.as_f64()).filter(|v| v.is_finite());
    let quantity = number("quantite").filter(|q| *q >= 0.0);
    if unconverted_quote_currency(position).is_some() {
        return HeldFacts { quantity, price_eur: None, value_eur: None };
    }
    let value_eur = position_eur_value(position);
    let price_eur = number("prix_actuel")
        .filter(|p| *p > 0.0)
        .or_else(|| Some(value_eur? / quantity.filter(|q| *q > 0.0)?));
    HeldFacts { quantity, price_eur, value_eur }
}

/// A price without trailing zeros (`43.86`, `10.5`, `0.2417`).
fn plain(value: f64) -> String {
    let decimals = if value != 0.0 && value.abs() < 1.0 { 4 } else { 2 };
    let raw = format!("{value:.decimals$}");
    raw.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// The price of an order or a level, to the smallest step a share is quoted in.
pub(crate) fn price_text(value: f64) -> String {
    let raw = format!("{value:.4}");
    raw.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// Decimals of a printed quantity: finer than any broker's fractions, so a
/// printed holding stands for the whole holding ([`QUANTITY_TOLERANCE`]).
const QUANTITY_DECIMALS: usize = 6;

/// Gap accepted per held row between a printed quantity and the stored one.
const QUANTITY_TOLERANCE: f64 = 1e-6;

/// A number of shares as told to the model (`120`, `2.3456`).
pub(crate) fn quantity_text(value: f64) -> String {
    let raw = format!("{value:.QUANTITY_DECIMALS$}");
    raw.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// « 120 titres a 43.86€ » — the `detenu` column.
fn held_cell(position: &Value) -> String {
    let facts = held_facts(position);
    match (facts.quantity, facts.price_eur) {
        (Some(quantity), Some(price)) => format!("{} titres a {}€", quantity_text(quantity), plain(price)),
        (Some(quantity), None) => format!("{} titres", quantity_text(quantity)),
        _ => "—".to_string(),
    }
}

/// Actions selling more shares of a line than the account holds (all rows of
/// the line together, all sales of the draft together). A line whose
/// quantity is unknown is not checked.
pub(crate) fn oversold_action_issues(run_state: &Value, actions: &[Value]) -> Vec<String> {
    let rows = positions(run_state);
    let mut sold: std::collections::HashMap<String, f64> = std::collections::HashMap::new();
    let mut issues = Vec::new();
    for (i, action) in actions.iter().enumerate() {
        let name = text(action.get("ticker")).to_uppercase();
        let quantity = action.get("quantity").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let order = crate::llm_prompts::canonical_line_signal(text(action.get("action")), false);
        if name.is_empty() || !order.is_some_and(|order| DISPOSAL_SIGNALS.contains(&order)) {
            continue;
        }
        let held: Option<Vec<f64>> = rows
            .iter()
            .filter(|p| ["ticker", "resolved_symbol", "isin"].iter().any(|key| text(p.get(*key)).eq_ignore_ascii_case(&name)))
            .map(|p| held_facts(p).quantity)
            .collect();
        let Some(held_rows) = held.filter(|quantities| !quantities.is_empty()) else {
            continue;
        };
        let held: f64 = held_rows.iter().sum();
        let total = sold.entry(name.clone()).or_insert(0.0);
        *total += quantity;
        if *total > held + QUANTITY_TOLERANCE * held_rows.len() as f64 {
            issues.push(format!(
                "action_{i}_{name}_quantity_exceeds_holding: vente de {} titres pour {} detenus — reprends la \
                 quantite de l'ordre de la ligne",
                quantity_text(*total),
                quantity_text(held)
            ));
        }
    }
    issues
}

/// `actions` without those that would sell more than the account holds (see
/// [`oversold_action_issues`]); the earlier sale of a line keeps its place.
pub(crate) fn drop_oversold_actions(run_state: &Value, actions: Vec<Value>) -> Vec<Value> {
    let mut kept: Vec<Value> = Vec::with_capacity(actions.len());
    for action in actions {
        kept.push(action);
        if let Some(issue) = oversold_action_issues(run_state, &kept).pop() {
            crate::debug_log(&format!("report: action dropped: {issue}"));
            kept.pop();
        }
    }
    kept
}

fn fmt_eur(value: Option<f64>) -> String {
    value.map(|v| format!("{v:.0}€")).unwrap_or_else(|| "—".to_string())
}

fn rec_cell(rec: Option<&Value>, key: &str) -> String {
    let value = rec.map(|r| text(r.get(key))).unwrap_or("");
    if value.is_empty() { "—".to_string() } else { value.to_string() }
}

fn attractiveness_cell(rec: Option<&Value>) -> String {
    rec.and_then(|r| r.get("attractivite_nouvel_euro"))
        .and_then(|v| v.as_f64())
        .map(|s| format!("{s:.0}"))
        .unwrap_or_else(|| "—".to_string())
}

/// Key level of a line: its card's `niveau_cle`, when it is a share price of
/// the line. Never read from the card's prose: the first amount of a numbered
/// action is what the line is worth.
fn key_level(run_state: &Value, rec: Option<&Value>) -> String {
    use crate::card_figures::{checked_level, KeyLevel, LineFigures};
    match rec.map(|r| checked_level(&LineFigures::of(run_state, text(r.get("ticker"))), r)) {
        Some(KeyLevel::Price(level, currency)) if currency.is_empty() || currency == "EUR" => format!("{}€", price_text(level)),
        Some(KeyLevel::Price(level, currency)) => format!("{} {currency}", price_text(level)),
        _ => "—".to_string(),
    }
}

fn strategy_cell(rec: Option<&Value>) -> &'static str {
    match rec.map(|r| text(r.get("strategie_conformite")).to_ascii_lowercase()) {
        Some(v) if v == "derogation" => " | strategie: derogation",
        _ => "",
    }
}

/// Recent operations of the analysed account (Finary transactions), newest
/// first, fees excluded.
pub(crate) fn recent_account_operations(run_state: &Value) -> Vec<String> {
    let account = text(run_state.get("account")).to_lowercase();
    let mut rows: Vec<(String, String)> = run_state
        .get("transactions")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter(|tx| {
            let tx_account = tx
                .get("account")
                .and_then(|a| a.get("display_name").or_else(|| a.get("name")))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_lowercase();
            (account.is_empty() || tx_account.contains(&account))
                && text(tx.get("transaction_type")) != "market_fee"
        })
        .map(|tx| {
            let date = text(tx.get("display_date").or_else(|| tx.get("date"))).chars().take(10).collect::<String>();
            let amount = crate::finary_valuation::transaction_amount_text(tx);
            let name: String = text(tx.get("name")).chars().take(48).collect();
            (date.clone(), format!("- {date} | {amount} | {name}"))
        })
        .collect();
    rows.sort_by(|a, b| b.0.cmp(&a.0));
    rows.into_iter().take(MAX_OPERATIONS).map(|(_, line)| line).collect()
}

/// A2/Bug 2 — the compact decision context both synthesis prompts carry:
/// portfolio + cash, the investor's strategy verbatim, one row per held line
/// (weight-sorted: weight, signal, conviction, attractiveness, P&L, key
/// level), the watchlist verdicts, and the account's recent operations.
pub(crate) fn build_synthesis_decision_context(run_state: &Value) -> String {
    let portfolio = run_state.get("portfolio").cloned().unwrap_or_else(|| json!({}));
    let recs = run_state
        .get("pending_recommandations")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut rows = positions(run_state);
    rows.retain(|row| !crate::native_collection_helpers::is_sold_line(row));
    let total = crate::native_collection_helpers::valued_positions_total(&rows);
    // Unconverted foreign lines (no EUR value) sort last.
    let value_of = |p: &Value| crate::native_collection_helpers::position_eur_value(p).unwrap_or(-1.0);
    rows.sort_by(|a, b| value_of(b).total_cmp(&value_of(a)));

    let strategy = text(run_state.get("agent_guidelines"));
    let mut out = vec![
        "=== CONTEXTE DE DECISION ===".to_string(),
        format!(
            "PORTEFEUILLE: valeur {} | plus-value {} | liquidites {}",
            fmt_eur(portfolio.get("valeur_totale").and_then(|v| v.as_f64())),
            fmt_eur(portfolio.get("plus_value_totale").and_then(|v| v.as_f64())),
            render_cash_for_prompt(&portfolio),
        ),
    ];
    let unconverted = crate::native_collection_helpers::unconverted_positions(&rows);
    if !unconverted.is_empty() {
        let names: Vec<String> = unconverted.iter().map(|(t, c)| format!("{t} ({c})")).collect();
        out.push(format!(
            "LIGNES NON VALORISEES (cours en devise etrangere non converti, hors valeur et poids): {}",
            names.join(", ")
        ));
    }
    out.extend([
        format!(
            "STRATEGIE DE L'INVESTISSEUR (a respecter): {}",
            if strategy.is_empty() { "non renseignee" } else { strategy }
        ),
        String::new(),
        "LIGNES DETENUES (poids decroissant) — ticker | detenu | poids | signal | conviction | attractivite nouvel euro | PV | niveau cle".to_string(),
    ]);
    for p in &rows {
        let ticker = text(p.get("ticker")).to_ascii_uppercase();
        let rec = recs.iter().find(|r| {
            text(r.get("ticker")).eq_ignore_ascii_case(&ticker)
                && text(r.get("type")) != "watchlist"
        });
        let (weight, pnl) = match crate::native_collection_helpers::unconverted_quote_currency(p) {
            Some(currency) => (unconverted_label(currency), "—".to_string()),
            None => (
                format!("{:.1}%", crate::native_collection_helpers::compute_weight_pct(value_of(p), total)),
                p.get("plus_moins_value_pct")
                    .and_then(|v| v.as_f64())
                    .map(|v| format!("{v:+.1}%"))
                    .unwrap_or_else(|| "—".to_string()),
            ),
        };
        out.push(format!(
            "- {ticker} | {} | {weight} | {} | {} | {} | {pnl} | {}{}",
            held_cell(p),
            rec_cell(rec, "signal"),
            rec_cell(rec, "conviction"),
            attractiveness_cell(rec),
            key_level(run_state, rec),
            strategy_cell(rec),
        ));
    }
    let watchlist: Vec<&Value> = recs.iter().filter(|r| text(r.get("type")) == "watchlist").collect();
    if !watchlist.is_empty() {
        out.push(String::new());
        out.push("WATCHLIST (non detenue) — ticker | verdict | conviction | attractivite nouvel euro | niveau cle".to_string());
        for rec in watchlist {
            out.push(format!(
                "- {} | {} | {} | {} | {}",
                text(rec.get("ticker")).to_ascii_uppercase(),
                rec_cell(Some(rec), "signal"),
                rec_cell(Some(rec), "conviction"),
                attractiveness_cell(Some(rec)),
                key_level(run_state, Some(rec)),
            ));
        }
    }
    let operations = recent_account_operations(run_state);
    out.push(String::new());
    if operations.is_empty() {
        out.push("OPERATIONS RECENTES DU COMPTE: aucune operation disponible".to_string());
    } else {
        out.push("OPERATIONS RECENTES DU COMPTE (+ = encaissement, - = decaissement):".to_string());
        out.extend(operations);
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_state() -> Value {
        json!({
            "account": "PEA Demo",
            "agent_guidelines": "Investir environ 250 euros par mois, orientation revenus.",
            "portfolio": {
                "valeur_totale": 10000.0, "plus_value_totale": 500.0,
                "liquidites": 2000.0, "liquidites_known": true,
                "positions": [
                    { "ticker": "SML", "valeur_actuelle": 200.0, "plus_moins_value_pct": -12.5 },
                    { "ticker": "BIG", "quantite": 200.0, "prix_actuel": 39.0, "valeur_actuelle": 7800.0, "plus_moins_value_pct": 8.0 },
                    { "ticker": "OUT", "quantite": 0.0, "valeur_actuelle": 0.0, "ligne_soldee": true }
                ],
            },
            "pending_recommandations": [
                { "ticker": "BIG", "type": "position", "signal": "RENFORCEMENT", "conviction": "forte",
                  "attractivite_nouvel_euro": 80, "niveau_cle": 41.5,
                  "action_recommandee": "Conserver 200 titres valant 7800 EUR. Renforcer de 2 titres a 41,50 EUR." },
                { "ticker": "SML", "type": "position", "signal": "VENTE", "conviction": "faible",
                  "strategie_conformite": "derogation", "action_recommandee": "Vendre tout." },
                { "ticker": "WWW", "type": "watchlist", "signal": "ENTRER", "conviction": "moderee",
                  "attractivite_nouvel_euro": 65 },
            ],
            "transactions": [
                { "account": {"name": "PEA Demo"}, "display_date": "2026-01-10", "value": -250.0,
                  "name": "ACHAT COMPTANT - BIG", "transaction_type": "market_order" },
                { "account": {"name": "PEA Demo"}, "display_date": "2026-01-10", "value": -1.0,
                  "name": "FRAIS", "transaction_type": "market_fee" },
                { "account": {"name": "Autre compte"}, "display_date": "2026-01-11", "value": 99.0,
                  "name": "AUTRE", "transaction_type": "market_order" },
            ],
        })
    }

    #[test]
    fn decision_context_carries_weights_signals_strategy_cash_and_history() {
        let ctx = build_synthesis_decision_context(&run_state());
        assert!(ctx.contains("Investir environ 250 euros par mois"), "{ctx}");
        assert!(ctx.contains("2000€"), "cash rendered: {ctx}");
        let big = ctx.find("- BIG | 200 titres a 39€ | 97.5% | RENFORCEMENT | forte | 80 | +8.0% | 41.5€").expect(&ctx);
        let sml = ctx.find("- SML | — | 2.5% | VENTE | faible | — | -12.5% | — | strategie: derogation").expect(&ctx);
        assert!(big < sml, "rows sorted by weight");
        assert!(!ctx.contains("OUT"), "a sold line is not held: {ctx}");
        assert!(ctx.contains("- WWW | ENTRER | moderee | 65 | —"), "{ctx}");
        assert!(ctx.contains("ACHAT COMPTANT - BIG"), "account operations: {ctx}");
        assert!(!ctx.contains("FRAIS") && !ctx.contains("AUTRE"), "fees and other accounts excluded");
    }

    #[test]
    fn envelope_allocation_enforced_when_cash_available() {
        let rs = run_state();
        assert_eq!(envelope_allocation_issues(&rs, None), vec!["allocation_enveloppe_missing"]);
        let ok = json!({"enveloppe_eur": 250.0, "lignes": [
            {"ticker": "BIG", "montant_eur": 150.0, "limit_price": 41.5},
            {"ticker": "WWW", "montant_eur": 100.0, "limit_price": 12.0}]});
        assert!(envelope_allocation_issues(&rs, Some(&ok)).is_empty());
        let wrong_target = json!({"enveloppe_eur": 250.0, "lignes": [
            {"ticker": "SML", "montant_eur": 250.0, "limit_price": 1.0}]});
        assert!(envelope_allocation_issues(&rs, Some(&wrong_target))
            .contains(&"allocation_SML_signal_not_buy".to_string()));
        let unallocated = json!({"enveloppe_eur": 250.0, "lignes": []});
        assert_eq!(
            envelope_allocation_issues(&rs, Some(&unallocated)),
            vec!["allocation_enveloppe_not_allocated_nor_justified"]
        );
        let justified = json!({"enveloppe_eur": 250.0, "lignes": [],
            "justification_cash": "Aucun candidat sous son prix d'entree ; investir des que BIG repasse sous 40 EUR."});
        assert!(envelope_allocation_issues(&rs, Some(&justified)).is_empty());
        let mut unknown_cash = run_state();
        unknown_cash["portfolio"]["liquidites_known"] = json!(false);
        assert!(envelope_allocation_issues(&unknown_cash, None).is_empty(), "no check on unknown cash");
    }

    /// The rules, the schema and the validator say the same thing: the
    /// envelope is capped by the cash available now; the monthly deposit is
    /// invested once it has landed as cash.
    #[test]
    fn envelope_cap_is_the_same_in_rules_schema_and_validator() {
        assert!(SYNTHESIS_DECISION_RULES.contains(ENVELOPE_CAP_RULE), "{SYNTHESIS_DECISION_RULES}");
        assert!(ALLOCATION_SCHEMA.contains(ENVELOPE_CAP_RULE), "{ALLOCATION_SCHEMA}");
        assert!(!SYNTHESIS_DECISION_RULES.contains("le versement mensuel prevu par la strategie doivent etre investis"));

        // The model adds the 250 € monthly deposit on top of the 2000 € cash.
        let rs = run_state();
        let above_cash = json!({"enveloppe_eur": 2250.0, "lignes": [
            {"ticker": "BIG", "montant_eur": 2250.0, "limit_price": 41.5}]});
        let issues = envelope_allocation_issues(&rs, Some(&above_cash));
        let cap = issues.iter().find(|i| i.starts_with("allocation_enveloppe_exceeds_cash")).expect(&format!("{issues:?}"));
        assert!(cap.contains("2250") && cap.contains("2000"), "{cap}");
        assert!(cap.contains("plafonne enveloppe_eur a 2000"), "tells the model the cap: {cap}");
        assert!(cap.contains(ENVELOPE_CAP_RULE), "{cap}");
        let sum = issues.iter().find(|i| i.starts_with("allocation_exceeds_cash")).expect(&format!("{issues:?}"));
        assert!(sum.contains("2250") && sum.contains("2000"), "{sum}");
        // Within the cash: accepted.
        let at_cash = json!({"enveloppe_eur": 2000.0, "lignes": [
            {"ticker": "BIG", "montant_eur": 2000.0, "limit_price": 41.5}]});
        assert!(envelope_allocation_issues(&rs, Some(&at_cash)).is_empty());
        // A negative or missing amount is still invalid (not a cap issue).
        let negative = json!({"enveloppe_eur": -5.0, "lignes": [], "justification_cash": "x".repeat(50)});
        assert_eq!(envelope_allocation_issues(&rs, Some(&negative)), vec!["allocation_enveloppe_amount_invalid"]);
    }

    /// The model may name an allocation target by its canonical symbol,
    /// line id, ISIN or in another case — it is the same line, with the same
    /// buy-allowing signal.
    #[test]
    fn allocation_target_matches_the_line_by_any_of_its_identities() {
        let mut rs = run_state();
        rs["portfolio"]["positions"][1]["resolved_symbol"] = json!("BIG.PA");
        rs["portfolio"]["positions"][1]["isin"] = json!("FR0000000001");
        rs["pending_recommandations"][0]["line_id"] = json!("position:BIG");
        for alias in ["BIG", "big", "BIG.PA", "position:BIG", "FR0000000001"] {
            let allocation = json!({"enveloppe_eur": 250.0, "lignes": [
                {"ticker": alias, "montant_eur": 250.0, "limit_price": 41.5}]});
            let issues = envelope_allocation_issues(&rs, Some(&allocation));
            assert!(issues.is_empty(), "{alias}: {issues:?}");
        }
        // A target given by line_id only is matched too.
        let by_line_id = json!({"enveloppe_eur": 250.0, "lignes": [
            {"line_id": "position:BIG", "montant_eur": 250.0, "limit_price": 41.5}]});
        assert!(envelope_allocation_issues(&rs, Some(&by_line_id)).is_empty());
        // Another line stays another line.
        let other = json!({"enveloppe_eur": 250.0, "lignes": [
            {"ticker": "SML.PA", "montant_eur": 250.0, "limit_price": 1.0}]});
        assert!(envelope_allocation_issues(&rs, Some(&other))
            .contains(&"allocation_SML.PA_signal_not_buy".to_string()));
    }

    #[test]
    fn disposal_needs_strategy_conformity_when_guidelines_exist() {
        let sell = json!({"signal": "VENTE"});
        assert_eq!(strategy_conformity_issue(&sell, true).as_deref(), Some("strategie_conformite_missing"));
        assert_eq!(strategy_conformity_issue(&sell, false), None, "no guidelines → nothing to conform to");
        let derog = json!({"signal": "ALLEGEMENT", "strategie_conformite": "derogation", "strategie_justification": "court"});
        assert_eq!(strategy_conformity_issue(&derog, true).as_deref(), Some("strategie_derogation_unjustified"));
        let justified = json!({"signal": "ALLEGEMENT", "strategie_conformite": "derogation",
            "strategie_justification": "These cassee : la societe a perdu son unique client."});
        assert_eq!(strategy_conformity_issue(&justified, true), None);
        assert_eq!(strategy_conformity_issue(&json!({"signal": "CONSERVER"}), true), None);
    }

    #[test]
    fn a_sale_never_exceeds_the_holding() {
        let mut rs = run_state();
        rs["portfolio"]["positions"].as_array_mut().unwrap().push(
            json!({ "ticker": "BIG", "resolved_symbol": "BIG.PA", "quantite": 50.0, "prix_actuel": 39.0, "valeur_actuelle": 1950.0 }));
        let sell = |ticker: &str, quantity: f64| json!({ "ticker": ticker, "action": "VENTE", "quantity": quantity });
        // Held twice: the rows add up.
        assert!(oversold_action_issues(&rs, &[sell("BIG", 250.0)]).is_empty());
        let issues = oversold_action_issues(&rs, &[sell("big", 251.0)]);
        assert!(issues[0].starts_with("action_0_BIG_quantity_exceeds_holding: vente de 251 titres pour 250 detenus"), "{issues:?}");
        // Two sales of the same line add up too.
        let sales = [sell("BIG", 200.0), sell("BIG", 100.0), sell("BIG", 50.0)];
        assert_eq!(oversold_action_issues(&rs, &sales[..2]).len(), 1);
        // The report keeps the sales that still fit, in order.
        assert_eq!(drop_oversold_actions(&rs, sales.to_vec()), vec![sales[0].clone(), sales[2].clone()]);
        let verb = json!({ "ticker": "BIG", "action": "Vendre", "quantity": 900.0 });
        assert_eq!(oversold_action_issues(&rs, &[verb]).len(), 1, "order verbs are sales too");
        // Unknown quantity, unknown line, purchase: nothing to check.
        let buy = json!({ "ticker": "BIG", "action": "RENFORCEMENT", "quantity": 900.0 });
        assert!(oversold_action_issues(&rs, &[sell("SML", 9.0), sell("NOPE", 9.0), buy]).is_empty());
    }

    /// The quantity the model reads in the `detenu` cell can always be sold in
    /// full: the cell never states more than the check accepts.
    #[test]
    fn a_full_sale_of_a_fractional_holding_is_accepted() {
        for quantity in [2.3456, 0.242_17, 0.000_123_456, 12.999_999_7, 0.1 + 0.2, 1234.0] {
            let position = json!({ "ticker": "FRAC", "quantite": quantity, "prix_actuel": 40.0, "valeur_actuelle": quantity * 40.0 });
            let printed: f64 = held_cell(&position).split(' ').next().unwrap().parse().unwrap();
            assert!((printed - quantity).abs() <= 5.1e-7, "{quantity} printed {printed}");
            let rs = json!({ "portfolio": { "positions": [position] } });
            let sale = json!({ "ticker": "FRAC", "nom": "Frac", "action": "VENTE", "order_type": "LIMIT", "limit_price": 40.0,
                "quantity": printed, "estimated_amount_eur": printed * 40.0, "priority": 1, "rationale": "Sortie complete." });
            assert_eq!(oversold_action_issues(&rs, std::slice::from_ref(&sale)), Vec::<String>::new());
            assert_eq!(crate::report::validate_immediate_actions(&[sale]).0, Vec::<String>::new(), "fractions are valid orders");
        }
        assert_eq!(quantity_text(2.3456), "2.3456");
        assert_eq!(quantity_text(120.0), "120");
    }

    #[test]
    fn held_facts_never_give_an_unconverted_quote_as_an_eur_price() {
        let facts = held_facts(&json!({ "quantite": 10.0, "prix_actuel": 4.0, "valeur_actuelle": 40.0 }));
        assert_eq!(facts, HeldFacts { quantity: Some(10.0), price_eur: Some(4.0), value_eur: Some(40.0) });
        assert_eq!(held_facts(&json!({ "quantite": 10.0, "valeur_actuelle": 40.0 })).price_eur, Some(4.0));
        let rs = with_unconverted_line();
        let usx = rs["portfolio"]["positions"].as_array().unwrap().last().unwrap();
        assert_eq!(held_facts(usx), HeldFacts { quantity: Some(10.0), price_eur: None, value_eur: None });
    }

    #[test]
    fn attractiveness_range_is_validated() {
        assert_eq!(attractiveness_issues(&json!({"attractivite_nouvel_euro": 70})), (None, None));
        assert_eq!(attractiveness_issues(&json!({})).1.as_deref(), Some("attractivite_missing"));
        assert_eq!(
            attractiveness_issues(&json!({"attractivite_nouvel_euro": 140})).0.as_deref(),
            Some("invalid_attractivite_nouvel_euro")
        );
    }

    #[test]
    fn line_portfolio_context_gives_strategy_cash_and_weight() {
        let ctx = line_portfolio_context(&run_state(), "sml");
        assert_eq!(ctx["poids_ligne_pct"], json!(2.5));
        assert_eq!(ctx["liquidites"], "2000€");
        let rendered = render_line_portfolio_context(Some(&ctx));
        assert!(rendered.contains("Investir environ 250 euros par mois"), "{rendered}");
        assert!(rendered.contains("2.5% du portefeuille"), "{rendered}");
        let watch = line_portfolio_context(&run_state(), "WWW");
        assert!(render_line_portfolio_context(Some(&watch)).contains("non detenue"));
    }

    /// A CSV foreign holding left unpriced (USD quote, no conversion) is out
    /// of the weights — never a 0 % line — and named as such, at line and
    /// synthesis level.
    fn with_unconverted_line() -> Value {
        let mut rs = run_state();
        let mut usx = json!({
            "ticker": "USX", "quantite": 10.0, "prix_revient": 50.0, "valeur_actuelle": 0.0,
            "plus_moins_value_pct": 0.0,
        });
        usx[crate::native_collection_helpers::UNCONVERTED_QUOTE_FIELD] = json!("USD");
        rs["portfolio"]["positions"].as_array_mut().unwrap().push(usx);
        rs
    }

    #[test]
    fn unconverted_foreign_line_is_out_of_the_weights_and_named() {
        let rs = with_unconverted_line();
        let ctx = build_synthesis_decision_context(&rs);
        assert!(ctx.contains("- BIG | 200 titres a 39€ | 97.5% |"), "weights over the valued lines only: {ctx}");
        assert!(ctx.contains("- USX | 10 titres | non valorisee (cours USD non converti en EUR) |"), "{ctx}");
        assert!(!ctx.contains("USX | 10 titres | 0.0%"), "{ctx}");
        assert!(ctx.contains("LIGNES NON VALORISEES (cours en devise etrangere non converti, hors valeur et poids): USX (USD)"), "{ctx}");
        assert!(!build_synthesis_decision_context(&run_state()).contains("NON VALORISEES"), "absent when every line is valued");

        let line = line_portfolio_context(&rs, "usx");
        assert_eq!(line["poids_ligne_pct"], Value::Null);
        assert_eq!(line["devise_non_convertie"], json!("USD"));
        let rendered = render_line_portfolio_context(Some(&line));
        assert!(rendered.contains("non valorisee (cours USD non converti en EUR)"), "{rendered}");
        assert_eq!(line_portfolio_context(&rs, "BIG")["poids_ligne_pct"], json!(97.5));
    }
}
