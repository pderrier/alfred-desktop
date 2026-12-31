//! The portfolio synthesis as a letter from an adviser who knows this person:
//! what the model is asked to write (`SYNTHESIS_BRIEF`), and what it writes it
//! from — the CONCLUSIONS of the per-line analyses and the memory.
//!
//! Single source for BOTH LLM modes (`docs/llm-mode-parity-contract.md`): the
//! codex and native synthesis prompts inject the same constants and the same
//! rendered sections, and the shared `validate_synthesis` tool applies
//! [`letter_length_issue`].
//!
//! Each line analysis has already digested its market data, sector context and
//! news. The synthesis never gets that raw material again: its value is the
//! portfolio-level view no single line can give.
//!
//! Bounds (characters of the rendered prompt sections):
//! * conclusions: every analysed line, one row each — a KEY line gets its
//!   conclusion, reason, risk and catalyst, any other line its conclusion
//!   only. A line that asks for an order or changed signal has room for its
//!   reasons ([`MOVING_SUMMARY_CHARS`]; else [`KEY_SUMMARY_CHARS`] or
//!   [`OTHER_SUMMARY_CHARS`]; [`DETAIL_CHARS`]), and its own order when its
//!   signal asks for one ([`ORDER_CHARS`]);
//! * memory: KEY lines only, at most [`MAX_KEY_LINES`], each statement cut at
//!   [`THESIS_CHARS`] / [`USER_WORDS_CHARS`] (of the thesis, its last sentence);
//! * themes: the [`MAX_THEMES`] heaviest shared by held lines of THIS account.

use serde_json::{json, Value};

use crate::llm_prompts::{cut_at_sentence, last_sentence, signal_change_direction, truncate_chars};
use crate::user_memory;

// ── What the model is asked to write ────────────────────────────────────────

/// Target length told to the model.
pub(crate) const LETTER_TARGET: &str = "1200 a 1800 caracteres";

/// Longest accepted letter: the target's upper bound plus a third, so only a
/// text that is far too long is sent back.
pub(crate) const LETTER_MAX_CHARS: usize = 2400;

/// Who writes and from what — opening of both synthesis prompts.
pub(crate) const SYNTHESIS_ROLE: &str = "Tu es Alfred, le conseiller financier d'un investisseur particulier. Tu le connais, tu le tutoies, et tu le guides : tu prends position, tu dis quoi faire et pourquoi.

REGLE FONDAMENTALE : chaque ligne a deja ete analysee en detail (cours, secteur, actualites). Les signaux et les CONCLUSIONS PAR LIGNE ci-dessous sont des FAITS etablis : tu ne les re-evalues pas, tu ne les contredis pas, tu ne refais pas l'analyse, et tu ne fais ni recherche web ni commande. Ton travail commence la ou elles s'arretent : les mettre en perspective a l'echelle du portefeuille entier.";

/// The `synthese_marche` brief, identical in both modes.
pub(crate) const SYNTHESIS_BRIEF: &str = "synthese_marche — LA LETTRE DE SON CONSEILLER (1200 a 1800 caracteres, 3 ou 4 courts paragraphes, en francais accentue)
Tu lui ecris a la premiere personne et tu le tutoies. Un seul raisonnement suivi, sans titres, listes ni numerotation :
- Commence par ton avis : ce qu'il faut faire (ou ne pas faire) maintenant, et pourquoi. Jamais par un bilan chiffre.
- Dis ce qui motive cet avis a l'echelle du portefeuille : le risque ou le moteur commun a plusieurs lignes, les conclusions qui se renforcent ou se contredisent, ce qui a change depuis ta derniere lettre.
- Developpe au plus trois decisions, enchainees par leur logique (ce que l'une finance ou protege pour l'autre). Les autres tiennent en une seule phrase : le detail est deja dans les actions.
- Parle de sa strategie et de ses souhaits seulement quand ils pesent sur une decision ; si tu t'opposes a un souhait, dis-le franchement. Termine par ce qui te ferait changer d'avis.
CONTEXTE ECONOMIQUE : il sert a justifier une decision, jamais a decorer. Tu ne disposes que du CONTEXTE MACRO (s'il est fourni : une photo d'un jour, sans historique) et de ce que les conclusions par ligne etablissent. N'ecris jamais qu'un indicateur monte, baisse ou a change, et n'ajoute ni inflation, ni banque centrale, ni geopolitique absentes de ces donnees. Si les indicateurs ne changent aucune decision, n'en cite aucun et appuie-toi sur la situation des entreprises et des secteurs telle que les conclusions la decrivent.
Au plus cinq chiffres. Pas d'inventaire ligne par ligne, pas de variations au centime, pas de mecanique d'ordre (limites, quantites, precautions de courtier), rien sur la facon dont la lettre est produite.
Une ligne « verifiee le » n'a rien de neuf : ne presente pas les faits de son analyse comme des nouveautes.
La lettre, `actions_immediates` et `allocation_enveloppe` ne se contredisent jamais.";

/// The other fields of the synthesis, identical in both modes.
pub(crate) const OTHER_FIELDS_BRIEF: &str = "actions_immediates (tableau JSON, 5 actions au plus) — schema par action :
  {\"ticker\": \"MC\", \"nom\": \"LVMH\", \"action\": \"ACHAT|VENTE|RENFORCEMENT|ALLEGEMENT\", \"order_type\": \"MARKET|LIMIT\", \"limit_price\": 512.0, \"quantity\": 3, \"estimated_amount_eur\": 1536.0, \"priority\": 1, \"rationale\": \"phrase courte et concrete\"}
  - UNIQUEMENT les tickers dont le signal par ligne est ACHAT, ACHAT_FORT, VENTE, ALLEGEMENT ou RENFORCEMENT, et dans le sens de ce signal. CONSERVER ou SURVEILLANCE : PAS d'action, meme si tu penses le contraire. Des que des lignes ont un signal actionnable, le tableau n'est pas vide.
  - quantity > 0 ; priorites de 1 a 5, toutes differentes.
  - LIMIT : limit_price OBLIGATOIRE, repris de la rationale si elle nomme un prix (« Vendre 10 titres a 12,09 EUR » : 12.09). MARKET : limit_price = null.
  - estimated_amount_eur OBLIGATOIRE = quantity x prix de l'ordre.
  - Liquidites a 0 (montant connu) : uniquement VENTE ou ALLEGEMENT. Liquidites inconnues : aucune supposition sur la capacite d'achat, raisonne sur les merites de chaque ligne.

prochaine_analyse : quand refaire le point et ce qui justifie cette date (ex: \"Relance après le 15 avril : résultats T1 Schneider et LVMH\").

opportunites_watchlist : les 2 ou 3 meilleures opportunites de la watchlist, chaine vide s'il n'y en a pas. Une ligne de la watchlist n'est pas detenue : ne la presente jamais comme telle.

Tous les textes que tu rediges (rationale, prochaine_analyse, opportunites_watchlist, justification_cash) s'adressent a lui avec « tu ».";

/// The issue sent back for a letter that is far too long (`None`: fine).
pub(crate) fn letter_length_issue(letter: &str) -> Option<String> {
    let chars = letter.chars().count();
    (chars > LETTER_MAX_CHARS).then(|| {
        format!(
            "synthese_marche_too_long: {chars} caracteres (maximum {LETTER_MAX_CHARS}, vise {LETTER_TARGET}) — \
             garde le raisonnement d'ensemble et les decisions, retire les inventaires de lignes et les chiffres \
             qui ne portent pas l'argument"
        )
    })
}

// ── What it is written from ─────────────────────────────────────────────────

/// Lines whose memory is rendered.
pub(crate) const MAX_KEY_LINES: usize = 12;
/// Heaviest held lines that are always key.
const HEAVIEST_LINES: usize = 6;
/// Conclusion of a line that asks for an order or whose signal changed.
const MOVING_SUMMARY_CHARS: usize = 420;
const KEY_SUMMARY_CHARS: usize = 220;
const OTHER_SUMMARY_CHARS: usize = 120;
const DETAIL_CHARS: usize = 80;
const ORDER_CHARS: usize = 260;
const THESIS_CHARS: usize = 220;
pub(crate) const USER_WORDS_CHARS: usize = 400;
const MAX_THEMES: usize = 8;
/// Held lines a theme must link to be a portfolio-level fact.
const MIN_THEME_LINES: usize = 3;

/// How to read the shared themes, under their heading.
const THEMES_RULE: &str = "Ce sont des etiquettes brutes : ne parle d'un theme que s'il designe un vrai risque ou moteur economique commun.";

/// Signals that ask for an order.
const ACTIONABLE: [&str; 7] =
    ["ACHAT_FORT", "ACHAT", "RENFORCEMENT", "VENTE", "ALLEGEMENT", "ENTRER", "ACHAT_SUR_REPLI"];

fn text<'a>(value: Option<&'a Value>) -> &'a str {
    value.and_then(Value::as_str).unwrap_or("").trim()
}

fn first_text(value: Option<&Value>) -> String {
    match value {
        Some(Value::Array(items)) => text(items.first()).to_string(),
        other => text(other).to_string(),
    }
}

/// One analysed line of the run with what the memory says about it.
struct Line<'a> {
    ticker: String,
    rec: &'a Value,
    watchlist: bool,
    weight: Option<f64>,
    memory: Value,
    /// `(previous signal, its date, direction)` — computed, never asked of the
    /// model.
    change: Option<(String, String, &'static str)>,
}

impl Line<'_> {
    fn actionable(&self) -> bool {
        ACTIONABLE.contains(&crate::llm_prompts::signal_key(text(self.rec.get("signal"))).as_str())
    }
    fn user_spoke(&self) -> bool {
        user_memory::speaks(self.memory.get("user_action"))
    }
}

/// The line's signal in the last run before `run_id`, from its signal history
/// (newest first; the current run is already in it once merged).
pub(crate) fn previous_signal(memory: &Value, run_id: &str) -> Option<(String, String)> {
    memory
        .get("signal_history")
        .and_then(Value::as_array)?
        .iter()
        .find(|entry| text(entry.get("run_id")) != run_id && !text(entry.get("signal")).is_empty())
        .map(|entry| (text(entry.get("signal")).to_string(), text(entry.get("date")).to_string()))
}

/// Every analysed line, held lines by weight then the watchlist.
fn lines<'a>(run_state: &'a Value, store: &Value) -> Vec<Line<'a>> {
    use crate::native_collection_helpers::{compute_weight_pct, position_eur_value, valued_positions_total};
    let run_id = text(run_state.get("run_id"));
    let positions = run_state
        .get("portfolio")
        .and_then(|p| p.get("positions"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let total = valued_positions_total(&positions);
    let banned = crate::run_deletion::load_banned_run_ids();
    let mut out: Vec<Line<'a>> = run_state
        .get("pending_recommandations")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|rec| !text(rec.get("ticker")).is_empty())
        .map(|rec| {
            let ticker = text(rec.get("ticker")).to_uppercase();
            let watchlist = text(rec.get("type")) == "watchlist";
            let resolved = crate::native_mcp_analysis::lookup_resolved_symbol_from_state_value(run_state, &ticker);
            let entry = crate::native_mcp_analysis::read_line_memory_entry(store, &ticker, resolved.as_deref());
            let memory = crate::native_mcp_analysis::sanitize_entry_for_banned_runs(&entry, &banned);
            let weight = (!watchlist)
                .then(|| {
                    positions
                        .iter()
                        .filter(|p| text(p.get("ticker")).eq_ignore_ascii_case(&ticker))
                        .filter_map(position_eur_value)
                        .reduce(|a, b| a + b)
                })
                .flatten()
                .map(|value| compute_weight_pct(value, total));
            let change = previous_signal(&memory, run_id).and_then(|(signal, date)| {
                let direction = signal_change_direction(&signal, text(rec.get("signal")))?;
                Some((signal, date, direction))
            });
            Line { ticker, rec, watchlist, weight, memory, change }
        })
        .collect();
    out.sort_by(|a, b| {
        a.watchlist
            .cmp(&b.watchlist)
            .then_with(|| b.weight.unwrap_or(-1.0).total_cmp(&a.weight.unwrap_or(-1.0)))
    });
    out
}

/// Indices of the lines that matter for the letter: carrying the user's
/// words, then actionable or with a changed signal, then the heaviest.
/// At most [`MAX_KEY_LINES`].
fn key_lines(lines: &[Line]) -> Vec<usize> {
    let mut ranked: Vec<(u8, usize)> = lines
        .iter()
        .enumerate()
        .filter_map(|(i, line)| {
            let rank = if line.user_spoke() {
                0
            } else if !line.watchlist && (line.actionable() || line.change.is_some()) {
                1
            } else if !line.watchlist && i < HEAVIEST_LINES {
                2
            } else if line.actionable() {
                3
            } else {
                return None;
            };
            Some((rank, i))
        })
        .collect();
    ranked.sort();
    ranked.truncate(MAX_KEY_LINES);
    let mut keys: Vec<usize> = ranked.into_iter().map(|(_, i)| i).collect();
    keys.sort_unstable();
    keys
}

fn conclusion(line: &Line, key: bool) -> String {
    let name = truncate_chars(text(line.rec.get("nom")), 40);
    let head = if name.is_empty() { line.ticker.clone() } else { format!("{} ({name})", line.ticker) };
    let max = if line.actionable() || line.change.is_some() {
        MOVING_SUMMARY_CHARS
    } else if key {
        KEY_SUMMARY_CHARS
    } else {
        OTHER_SUMMARY_CHARS
    };
    let mut parts = vec![format!("- {head}: {}", cut_at_sentence(text(line.rec.get("synthese")), max))];
    if key {
        for (label, field) in [("raison", "raisons_principales"), ("risque", "risques"), ("attendu", "catalyseurs")] {
            let value = first_text(line.rec.get(field));
            if !value.is_empty() {
                parts.push(format!("{label}: {}", cut_at_sentence(&value, DETAIL_CHARS)));
            }
        }
    }
    // Card kept from an earlier full analysis (`services/stable_lines.rs`).
    let analysed = text(line.rec.pointer("/analyse_complete/date"));
    let check = &line.rec["verification"];
    if !text(check.get("date")).is_empty() {
        parts.push(format!(
            "analyse complete du {analysed}, verifiee le {}: {} {}",
            text(check.get("date")),
            text(check.get("raison")),
            cut_at_sentence(text(check.get("constat")), DETAIL_CHARS)
        ).trim_end().to_string());
    }
    let order = text(line.rec.get("action_recommandee"));
    if line.actionable() && !order.is_empty() {
        parts.push(format!("ordre: {}", cut_at_sentence(order, ORDER_CHARS)));
    }
    parts.join(" | ")
}

fn memory_lines(line: &Line) -> Vec<String> {
    let mut out = Vec::new();
    if let Some((previous, date, direction)) = &line.change {
        let direction = match *direction {
            "upgrade" => "plus favorable",
            "downgrade" => "moins favorable",
            _ => "change de nature",
        };
        out.push(format!(
            "- Signal: {previous} ({date}) -> {} ({direction})",
            text(line.rec.get("signal"))
        ));
    }
    let thesis = [line.rec.get("memory_narrative"), line.memory.get("memory_narrative")]
        .into_iter()
        .map(text)
        .find(|t| !t.is_empty())
        .unwrap_or_default();
    if !thesis.is_empty() {
        out.push(format!("- These en cours: {}", cut_at_sentence(last_sentence(thesis), THESIS_CHARS)));
    }
    out.extend(user_memory::render(line.memory.get("user_action"), USER_WORDS_CHARS, 1));
    let after = text(line.rec.get("reanalyse_after"));
    let reason = text(line.rec.get("reanalyse_reason"));
    if !after.is_empty() || !reason.is_empty() {
        let after: String = after.chars().take(10).collect();
        out.push(format!("- Prochain rendez-vous: {after} {}", cut_at_sentence(reason, DETAIL_CHARS)).trim_end().to_string());
    }
    out
}

/// « THEMES COMMUNS »: what links the held lines of this account, with their
/// combined weight — heaviest first. Empty when nothing links them.
fn shared_themes(lines: &[Line]) -> Vec<String> {
    let mut themes: std::collections::BTreeMap<String, Vec<&Line>> = std::collections::BTreeMap::new();
    for line in lines.iter().filter(|line| !line.watchlist) {
        let own: std::collections::BTreeSet<String> = line
            .memory
            .get("news_themes")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|theme| text(Some(theme)).to_lowercase())
            .filter(|theme| !theme.is_empty())
            .collect();
        for theme in own {
            themes.entry(theme).or_default().push(line);
        }
    }
    let mut shared: Vec<(f64, String, Vec<&Line>)> = themes
        .into_iter()
        .filter(|(_, linked)| linked.len() >= MIN_THEME_LINES)
        .map(|(theme, linked)| (linked.iter().filter_map(|line| line.weight).sum(), theme, linked))
        .collect();
    shared.sort_by(|a, b| b.0.total_cmp(&a.0));
    shared
        .into_iter()
        .take(MAX_THEMES)
        .map(|(weight, theme, linked)| {
            let tickers: Vec<&str> = linked.iter().map(|line| line.ticker.as_str()).collect();
            format!("- {theme}: {} lignes, {weight:.1}% ({})", linked.len(), tickers.join(", "))
        })
        .collect()
}

/// « CONCLUSIONS PAR LIGNE » + « THEMES COMMUNS » + « MEMOIRE », the letter's
/// material, from the run state and the line-memory store.
pub(crate) fn build_letter_material(run_state: &Value, store: &Value) -> String {
    let lines = lines(run_state, store);
    let keys = key_lines(&lines);
    let mut out = Vec::new();
    if !lines.is_empty() {
        out.push("=== CONCLUSIONS PAR LIGNE (deja etablies par l'analyse de chaque ligne) ===".to_string());
        for (i, line) in lines.iter().enumerate() {
            out.push(conclusion(line, keys.contains(&i)));
        }
        out.push(String::new());
    }

    let themes = shared_themes(&lines);
    if !themes.is_empty() {
        out.push("=== THEMES COMMUNS A PLUSIEURS LIGNES DETENUES (poids cumule) ===".to_string());
        out.push(THEMES_RULE.to_string());
        out.extend(themes);
        out.push(String::new());
    }

    out.push("=== MEMOIRE (ce qu'Alfred sait de cette personne et de ses lignes) ===".to_string());
    out.push(user_memory::USER_WORDS_RULE.to_string());
    let account = text(run_state.get("account"));
    let about_account = user_memory::render(user_memory::account_action(store, account), USER_WORDS_CHARS, 2);
    if !about_account.is_empty() {
        out.push("A propos de ce compte:".to_string());
        out.extend(about_account);
    }
    for &i in &keys {
        let memory = memory_lines(&lines[i]);
        if !memory.is_empty() {
            out.push(format!("{}:", lines[i].ticker));
            out.extend(memory);
        }
    }
    let moved: Vec<String> = lines
        .iter()
        .enumerate()
        .filter(|(i, line)| line.change.is_some() && !keys.contains(i))
        .map(|(_, line)| line.ticker.clone())
        .collect();
    if !moved.is_empty() {
        out.push(format!("Autres lignes dont le signal a change: {}", moved.join(", ")));
    }
    out.join("\n")
}

/// Everything the letter is written from, identical in both modes: role, the
/// figures and rules of the decision, the lines' conclusions, their shared
/// themes and the memory, then the context around the portfolio (macro
/// briefing before the other accounts, previous letters). A section without data renders as nothing.
pub(crate) fn synthesis_input(run_state: &Value) -> String {
    let material = build_letter_material(run_state, &crate::native_mcp_analysis::line_memory_read());
    [
        SYNTHESIS_ROLE.to_string(),
        crate::strategy_context::build_synthesis_decision_context(run_state),
        material,
        crate::strategy_context::SYNTHESIS_DECISION_RULES.to_string(),
        crate::macro_briefing::build_macro_briefing_section(run_state),
        crate::native_mcp_analysis::build_cross_account_section_with_themes(run_state),
        crate::llm_prompts::build_previous_syntheses_section(run_state),
    ]
    .iter()
    .map(|section| section.trim())
    .filter(|section| !section.is_empty())
    .collect::<Vec<_>>()
    .join("\n\n")
}

/// Facts of the letter material reused by the chat: per line, the signal
/// change since the previous run, or `Null`.
pub(crate) fn signal_change(memory: &Value, run_id: &str, current: &str) -> Value {
    previous_signal(memory, run_id)
        .and_then(|(signal, date)| {
            signal_change_direction(&signal, current).map(|d| json!({ "previous": signal, "date": date, "direction": d }))
        })
        .unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(ticker: &str, kind: &str, signal: &str) -> Value {
        json!({
            "ticker": ticker, "nom": format!("{ticker} SA"), "type": kind, "signal": signal, "conviction": "moderee",
            "synthese": format!("Conclusion {ticker}. {}", "detail ".repeat(80)),
            "raisons_principales": [format!("Raison {ticker}"), "seconde raison"],
            "risques": [format!("Risque {ticker}")], "catalyseurs": [format!("Catalyseur {ticker}")],
            "memory_narrative": format!("These {ticker}."),
            "reanalyse_after": "2026-06-01T00:00:00Z", "reanalyse_reason": format!("Resultats {ticker}"),
            "action_recommandee": format!("Ordre {ticker}: vendre 4 titres a 41 EUR."),
            "deep_news_summary": "ARTICLE BRUT", "sector_analysis": "COT BRUT",
        })
    }

    fn fixture() -> (Value, Value) {
        let run_state = json!({
            "run_id": "r2", "account": "Compte Demo A",
            "portfolio": { "positions": [
                { "ticker": "AAA", "valeur_actuelle": 700.0, "resolved_symbol": "AAA.PA" },
                { "ticker": "BBB", "valeur_actuelle": 200.0 },
                { "ticker": "CCC", "valeur_actuelle": 100.0 },
            ] },
            "pending_recommandations": [
                rec("CCC", "position", "CONSERVER"), rec("AAA", "position", "ALLEGEMENT"),
                rec("BBB", "position", "CONSERVER"), rec("WWW", "watchlist", "SURVEILLER"),
            ],
        });
        let store = json!({
            "by_ticker": {
                "AAA.PA": {
                    "ticker": "AAA",
                    "signal_history": [
                        { "run_id": "r2", "date": "2026-05-10", "signal": "ALLEGEMENT" },
                        { "run_id": "r1", "date": "2026-05-01", "signal": "CONSERVER" },
                    ],
                    "user_action": { "note": "Je vise 2 EUR sur AAA.", "date": "2026-05-05" },
                },
                "CCC": { "ticker": "CCC", "signal_history": [
                    { "run_id": "r2", "date": "2026-05-10", "signal": "CONSERVER" },
                    { "run_id": "r1", "date": "2026-05-01", "signal": "CONSERVER" } ] },
                "_PORTFOLIO": { "user_action": { "note": "Remarque d'un autre compte.", "date": "2026-04-17" } },
            },
            "account_memory": {
                "Compte Demo A": { "user_action": { "note": "Je veux des revenus.", "date": "2026-05-02" } },
                "Compte Demo B": { "user_action": { "note": "Ici je joue.", "date": "2026-05-03" } },
            },
        });
        (run_state, store)
    }

    #[test]
    fn material_carries_conclusions_thesis_user_words_and_computed_change() {
        let (run_state, store) = fixture();
        let material = build_letter_material(&run_state, &store);
        for expected in [
            "- AAA (AAA SA): Conclusion AAA.",
            "raison: Raison AAA | risque: Risque AAA | attendu: Catalyseur AAA | ordre: Ordre AAA: vendre 4 titres a 41 EUR.",
            "- Signal: CONSERVER (2026-05-01) -> ALLEGEMENT (moins favorable)",
            "- These en cours: These AAA.",
            "- Note de l'utilisateur (2026-05-05): Je vise 2 EUR sur AAA.",
            "- Prochain rendez-vous: 2026-06-01 Resultats AAA",
            "- Note de l'utilisateur (2026-05-02): Je veux des revenus.",
        ] {
            assert!(material.contains(expected), "missing `{expected}`:\n{material}");
        }
        assert!(material.find("- AAA").unwrap() < material.find("- BBB").unwrap(), "held lines by weight");
        // Another account's remark and the legacy mixed entry never leak in.
        assert!(!material.contains("Ici je joue") && !material.contains("autre compte"), "{material}");
        // Conclusions only: nothing of the raw material the lines digested.
        assert!(!material.contains("BRUT"), "{material}");
        assert!(!material.contains("raison: Raison WWW"), "a non-key line gets its conclusion only");
        assert!(!material.contains("Ordre BBB"), "no order for a line that asks for none");
    }

    #[test]
    fn a_conclusion_keeps_its_reasons_and_the_thesis_its_last_word() {
        let (mut run_state, store) = fixture();
        let reasoned = "La marge recule pour le deuxieme trimestre. La dette, elle, monte encore, ce qui pese sur le dividende. \
            Le carnet reste plein a 12.5 milliards. La valorisation integre deja une reprise que rien ne confirme a ce stade.";
        for rec in run_state["pending_recommandations"].as_array_mut().unwrap() {
            rec["synthese"] = json!(reasoned);
            rec["memory_narrative"] = json!("Entree en 2024. Le rebond est acquis depuis mai.");
        }
        let material = build_letter_material(&run_state, &store);
        assert!(material.contains(&format!("- AAA (AAA SA): {reasoned} |")), "an actionable line keeps it all: {material}");
        assert!(
            material.contains("- WWW (WWW SA): La marge recule pour le deuxieme trimestre. La dette, elle, monte encore, ce qui pese sur le dividende.\n"),
            "cut at the end of a sentence: {material}"
        );
        assert!(material.contains("- These en cours: Le rebond est acquis depuis mai."), "{material}");
        assert!(!material.contains("Entree en 2024"), "{material}");
    }

    #[test]
    fn themes_are_those_shared_by_the_held_lines_of_this_account() {
        let (run_state, mut store) = fixture();
        let themes = |list: &[&str]| json!({ "news_themes": list });
        store["by_ticker"]["AAA.PA"]["news_themes"] = json!(["Energie", "energie", "Solo"]);
        store["by_ticker"]["BBB"] = themes(&["energie", "Solo"]);
        store["by_ticker"]["CCC"]["news_themes"] = json!(["Energie"]);
        // Watchlist and lines this account does not hold: never counted.
        for other in ["WWW", "XXX", "YYY"] {
            store["by_ticker"][other] = themes(&["energie", "solo", "ailleurs"]);
        }
        let material = build_letter_material(&run_state, &store);
        assert!(material.contains(&format!("{THEMES_RULE}\n- energie: 3 lignes, 100.0% (AAA, BBB, CCC)")), "{material}");
        assert!(!material.contains("- solo") && !material.contains("- ailleurs"), "{material}");
    }

    #[test]
    fn material_is_bounded_on_a_large_portfolio() {
        let mut positions = Vec::new();
        let mut recs = Vec::new();
        let mut by_ticker = serde_json::Map::new();
        for i in 0..45 {
            let ticker = format!("T{i:02}");
            positions.push(json!({ "ticker": ticker, "valeur_actuelle": 100.0 + i as f64 }));
            let mut r = rec(&ticker, "position", "ALLEGEMENT");
            r["memory_narrative"] = json!("these ".repeat(300));
            r["action_recommandee"] = json!("ordre ".repeat(300));
            recs.push(r);
            by_ticker.insert(ticker, json!({ "user_action": { "note": "note ".repeat(300), "date": "2026-05-05" } }));
        }
        let run_state = json!({ "run_id": "r", "portfolio": { "positions": positions }, "pending_recommandations": recs });
        let material = build_letter_material(&run_state, &json!({ "by_ticker": by_ticker }));
        let bound = MAX_KEY_LINES * (3 * DETAIL_CHARS + THESIS_CHARS + USER_WORDS_CHARS + DETAIL_CHARS + 300)
            + 45 * (MOVING_SUMMARY_CHARS + 60 + ORDER_CHARS + 12)
            + 800;
        assert!(material.chars().count() < bound, "{} >= {bound}", material.chars().count());
        assert_eq!(material.matches("- These en cours").count(), MAX_KEY_LINES);
        assert_eq!(material.matches(" SA): Conclusion").count(), 45, "every line keeps its conclusion");
    }

    #[test]
    fn only_a_far_too_long_letter_is_sent_back() {
        assert!(letter_length_issue(&"é".repeat(LETTER_MAX_CHARS)).is_none(), "characters, not bytes");
        let issue = letter_length_issue(&"a".repeat(LETTER_MAX_CHARS + 1)).unwrap();
        assert!(issue.starts_with("synthese_marche_too_long: 2401"), "{issue}");
        assert!(SYNTHESIS_BRIEF.contains(LETTER_TARGET), "brief and validator state the same target");
    }
}
