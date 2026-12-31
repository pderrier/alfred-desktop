//! LLM prompt builders — report, line analysis, watchlist, repair.
//!
//! Structured prompts inspired by pea-agent POC: clear sections with headers,
//! explicit data quality hints, strict JSON schemas, and deterministic rules.

use serde_json::{json, Value};

/// P1-61 — verbatim schema line for `target_weight_pct` injected into the
/// three line-analysis prompt builders (`build_line_analysis_prompt`,
/// `build_repair_prompt`, and `native_mcp_analysis::build_native_line_prompt`).
///
/// Single source per the parity contract — see
/// `docs/llm-mode-parity-contract.md`. The test
/// `recommandation_schema_parity_across_three_line_builders` pins
/// byte-equality across all three sites.
///
/// Voice: FR no-accent, matching the rest of the prompts.
pub(crate) const TARGET_WEIGHT_PCT_SCHEMA_LINE: &str =
    "target_weight_pct: float 0-100 ou null (taille cible de cette ligne dans le portefeuille apres execution de tes recos). Mets null si signal=CONSERVER ou SURVEILLANCE. Plafond : 30 % par ligne sauf justification explicite dans synthese.";

// ── Watchlist line verdict vocabulary (Watchlist Curation v2 — D1) ──────────
//
// A watchlist line is NOT a held position: it is an LLM *proposal* of an
// opportunity that is not necessarily valid. The line analysis must VALIDATE
// or REJECT that proposal — it does not pretend the ticker is held (no PRU/PV,
// no "renforcer/alléger"). The verdict vocabulary below is the single source
// of truth shared by ALL line-prompt builders (codex / native /
// repair) so the three LLM modes render identically — see
// `docs/llm-mode-parity-contract.md` and the parity test
// `watchlist_verdict_schema_parity_across_line_builders`.
//
//   * ENTRER          — proposition validée, entrée immédiate justifiée.
//   * ACHAT_SUR_REPLI — intérêt confirmé mais entrée conditionnée à un repli.
//   * SURVEILLER      — pas encore le moment, garder sous observation.
//   * ECARTER         — proposition invalidée : ne PAS entrer.

/// Signals of a held position (`position:` lines).
pub(crate) const HELD_SIGNALS: [&str; 7] = [
    "ACHAT_FORT", "ACHAT", "RENFORCEMENT", "CONSERVER", "ALLEGEMENT", "VENTE", "SURVEILLANCE",
];

/// Verdicts of a watchlist proposal (`watchlist:` lines).
pub(crate) const WATCHLIST_SIGNALS: [&str; 4] = ["ENTRER", "ACHAT_SUR_REPLI", "SURVEILLER", "ECARTER"];

/// The `signal` enum line injected into a held-position line prompt schema
/// (`HELD_SIGNALS` joined by `|`, pinned by `signal_enum_strings_match_signal_sets`).
pub(crate) const HELD_SIGNAL_ENUM: &str =
    "ACHAT_FORT|ACHAT|RENFORCEMENT|CONSERVER|ALLEGEMENT|VENTE|SURVEILLANCE";

/// The `signal` enum line injected into a watchlist line prompt schema
/// (`WATCHLIST_SIGNALS` joined by `|`).
pub(crate) const WATCHLIST_SIGNAL_ENUM: &str =
    "ENTRER|ACHAT_SUR_REPLI|SURVEILLER|ECARTER";

/// Line kind of a `line_id` (`<type>:<ticker>`): `true` for a watchlist
/// proposal. Single rule shared by the prompt builders and the validator.
pub(crate) fn is_watchlist_line_id(line_id: &str) -> bool {
    line_id.starts_with("watchlist:")
}

/// The signals a line of this kind may carry: the set every line prompt
/// renders (via `LineSchemaFrame`) and `validate_recommendation` accepts.
pub(crate) fn line_signals(is_watchlist: bool) -> &'static [&'static str] {
    if is_watchlist {
        &WATCHLIST_SIGNALS
    } else {
        &HELD_SIGNALS
    }
}

/// The `verdict_validation` a watchlist signal implies (1:1 mapping).
pub(crate) fn watchlist_verdict_for_signal(signal: &str) -> Option<&'static str> {
    match signal {
        "ENTRER" | "ACHAT_SUR_REPLI" => Some("valide"),
        "SURVEILLER" => Some("a_surveiller"),
        "ECARTER" => Some("ecartee"),
        _ => None,
    }
}

/// Upper-case, accent-free, `_`-joined key of a raw signal (« Allègement » →
/// `ALLEGEMENT`, « achat fort » → `ACHAT_FORT`). Same rule as the UI's
/// `signalKey` (signal-view.js), pinned by the shared contract fixture
/// `test/fixtures/signal-vocabulary-contract.json`.
pub(crate) fn signal_key(raw: &str) -> String {
    raw.trim()
        .chars()
        .map(|c| match c {
            'à' | 'â' | 'ä' | 'À' | 'Â' | 'Ä' => 'A',
            'é' | 'è' | 'ê' | 'ë' | 'É' | 'È' | 'Ê' | 'Ë' => 'E',
            'î' | 'ï' | 'Î' | 'Ï' => 'I',
            'ô' | 'ö' | 'Ô' | 'Ö' => 'O',
            'ù' | 'û' | 'ü' | 'Ù' | 'Û' | 'Ü' => 'U',
            'ç' | 'Ç' => 'C',
            ' ' | '-' => '_',
            other => other.to_ascii_uppercase(),
        })
        .collect()
}

/// The one "watch" word of each line kind. Both kinds mean the same stance
/// (keep under observation, no move); only the vocabulary differs (held
/// `SURVEILLANCE`, watchlist verdict `SURVEILLER`). A model mixing the two is
/// a synonym, not a different signal.
const WATCH_SYNONYMS: [&str; 2] = ["SURVEILLANCE", "SURVEILLER"];

/// Order verbs a model writes in place of the held-signal noun.
const HELD_VERB_SYNONYMS: [(&str, &str); 4] = [
    ("ALLEGER", "ALLEGEMENT"),
    ("VENDRE", "VENTE"),
    ("RENFORCER", "RENFORCEMENT"),
    ("ACHETER", "ACHAT"),
];

/// Canonical signal of a line of this kind, or `None` when the value is not a
/// signal of that kind (the validator rejects it). Folds case/accents, the
/// cross-kind watch word and the held order verbs onto the canonical enum.
pub(crate) fn canonical_line_signal(raw: &str, is_watchlist: bool) -> Option<&'static str> {
    let key = signal_key(raw);
    let allowed = line_signals(is_watchlist);
    if let Some(signal) = allowed.iter().find(|s| **s == key) {
        return Some(signal);
    }
    if WATCH_SYNONYMS.contains(&key.as_str()) {
        return Some(if is_watchlist { "SURVEILLER" } else { "SURVEILLANCE" });
    }
    if is_watchlist {
        return None;
    }
    HELD_VERB_SYNONYMS
        .iter()
        .find(|(verb, _)| *verb == key)
        .map(|(_, signal)| *signal)
}

/// Rewrite a recommendation's `signal` to its canonical value for its line
/// kind (from `line_id`). Returns `false` when the signal is not one of that
/// kind (left untouched so the validator reports `invalid_signal`).
pub(crate) fn canonicalize_recommendation_signal(rec: &mut Value) -> bool {
    let is_watchlist = rec
        .get("line_id")
        .and_then(|v| v.as_str())
        .map(is_watchlist_line_id)
        .unwrap_or(false);
    let raw = rec.get("signal").and_then(|v| v.as_str()).unwrap_or("").to_string();
    match (canonical_line_signal(&raw, is_watchlist), rec.as_object_mut()) {
        (Some(signal), Some(obj)) => {
            obj.insert("signal".to_string(), Value::String(signal.to_string()));
            true
        }
        _ => false,
    }
}

/// Stance of a signal on one ordinal scale shared by both line kinds (1 =
/// exit … 7 = strong buy). The single ordering used to call a signal change
/// an upgrade or a downgrade (run diff); `None` for an unknown value.
/// Every signal of `HELD_SIGNALS` and `WATCHLIST_SIGNALS` has a stance
/// (pinned by the Rust↔JS contract fixture).
pub(crate) fn signal_stance(raw: &str) -> Option<u8> {
    match signal_key(raw).as_str() {
        "VENTE" | "ECARTER" => Some(1),
        "ALLEGEMENT" => Some(2),
        "SURVEILLANCE" | "SURVEILLER" => Some(3),
        "CONSERVER" => Some(4),
        "RENFORCEMENT" | "ACHAT_SUR_REPLI" => Some(5),
        "ACHAT" | "ENTRER" => Some(6),
        "ACHAT_FORT" => Some(7),
        _ => None,
    }
}

/// How a line's signal moved between two runs: `None` when it did not change
/// (same stance — e.g. a legacy `SURVEILLANCE` on a watchlist line followed by
/// today's `SURVEILLER`), else `"upgrade"` / `"downgrade"` by stance, or
/// `"changed"` when either side is not a known signal.
pub(crate) fn signal_change_direction(prev: &str, curr: &str) -> Option<&'static str> {
    match (signal_stance(prev), signal_stance(curr)) {
        (Some(p), Some(c)) if p == c => None,
        (Some(p), Some(c)) if c > p => Some("upgrade"),
        (Some(_), Some(_)) => Some("downgrade"),
        _ if signal_key(prev) == signal_key(curr) => None,
        _ => Some("changed"),
    }
}

/// The `verdict_validation` enum line injected into a watchlist line prompt
/// schema. Maps 1:1 to the signal: ENTRER/ACHAT_SUR_REPLI => "valide",
/// SURVEILLER => "a_surveiller", ECARTER => "ecartee".
pub(crate) const WATCHLIST_VERDICT_VALIDATION_ENUM: &str =
    "valide|a_surveiller|ecartee";

/// Reframing intro for a watchlist line — replaces the held-position framing.
/// Single source so all builders open the watchlist task identically.
pub(crate) const WATCHLIST_FRAMING_INTRO: &str =
    "Tu VALIDES une proposition d'opportunite NON DETENUE. Elle n'est pas forcement \
pertinente — confirme l'interet d'une ENTREE (ENTRER / ACHAT_SUR_REPLI), garde-la \
en observation (SURVEILLER), ou ECARTE-la si la these ne tient pas (ECARTER). \
Ne raisonne PAS comme sur une ligne detenue : pas de PRU, pas de plus-value, \
pas de \"renforcer/alleger\".";

/// The `action_recommandee` rule line for a watchlist verdict. For an entry
/// verdict it is an entry plan; for ECARTER it is an explicit non-entry reason.
pub(crate) const WATCHLIST_ACTION_RULE_LINE: &str =
    "action_recommandee: pour ENTRER/ACHAT_SUR_REPLI => plan d'ENTREE chiffre (prix d'entree cible, taille initiale en titres ou en €). Pour SURVEILLER => niveau/condition a surveiller. Pour ECARTER => \"ne pas entrer\" + raison concrete.";

/// Per-line schema fragments that differ between a held position and a
/// watchlist proposal. Computed once from `is_watchlist` and threaded into
/// every line-prompt builder so the watchlist verdict frame renders
/// identically across codex / native / repair.
///
/// `held` mirrors the legacy held-position schema verbatim — extending the
/// frame here must never change what a held line sees (parity guard).
pub(crate) struct LineSchemaFrame {
    /// The `signal` enum string for the schema (no key, value list only).
    pub signal_enum: &'static str,
    /// The schema line for `verdict_validation` including the leading comma +
    /// newline + indentation, or `""` for held positions. Inserted directly
    /// after the `signal` line in the JSON schema block.
    pub verdict_validation_schema_line: &'static str,
    /// The `action_recommandee` rule sentence used in the "Regles" list.
    pub action_rule_line: &'static str,
    /// A leading paragraph injected at the top of the task framing (watchlist
    /// reframing), or `""` for held positions.
    pub framing_intro: &'static str,
    /// The "insufficient data" fallback rule. Held lines fall back to
    /// SURVEILLANCE; watchlist proposals fall back to SURVEILLER (or ECARTER
    /// when the thesis itself is unsupported).
    pub insufficient_data_rule: &'static str,
    /// Extra coherence rule pinning the signal<->verdict_validation mapping.
    /// `""` for held positions.
    pub verdict_coherence_rule: &'static str,
}

impl LineSchemaFrame {
    pub(crate) fn for_line(is_watchlist: bool) -> Self {
        if is_watchlist {
            LineSchemaFrame {
                signal_enum: WATCHLIST_SIGNAL_ENUM,
                verdict_validation_schema_line:
                    ",\n    \"verdict_validation\": \"valide|a_surveiller|ecartee\"",
                action_rule_line: WATCHLIST_ACTION_RULE_LINE,
                framing_intro: WATCHLIST_FRAMING_INTRO,
                insufficient_data_rule:
                    "Si donnees insuffisantes pour confirmer l'opportunite: signal = SURVEILLER (ou ECARTER si la these ne tient pas), avec explication.",
                verdict_coherence_rule:
                    "verdict_validation DOIT etre coherent avec signal: ENTRER/ACHAT_SUR_REPLI => \"valide\", SURVEILLER => \"a_surveiller\", ECARTER => \"ecartee\". ECARTER invalide la proposition (ne pas entrer).",
            }
        } else {
            LineSchemaFrame {
                signal_enum: HELD_SIGNAL_ENUM,
                verdict_validation_schema_line: "",
                action_rule_line:
                    "action_recommandee: TOUJOURS chiffree (nb titres, montant €, prix si pertinent)",
                framing_intro: "",
                insufficient_data_rule:
                    "Si donnees insuffisantes: signal = SURVEILLANCE avec explication",
                verdict_coherence_rule: "",
            }
        }
    }
}

/// P0-81 — single source of truth for how the cash balance is described to the
/// LLM, across every prompt builder (parity contract). The three states must be
/// rendered distinctly:
///
///   * `known && cash > 0`  → `"5105€"`
///   * `known && cash == 0`  → `"0€ (aucune liquidite disponible)"`
///   * `!known`              → `"inconnu ..."` with an explicit instruction NOT
///                             to assume 0 and NOT to reason about buying power.
///
/// The `liquidites_known` flag is the parallel field added by the collection
/// pipeline (see `native_collection.rs` / `docs/finary-snapshot-schema.md`).
/// When it is absent we render "inconnu" — the safe stance — so an older
/// run_state never makes the LLM believe the portfolio holds 0€.
pub(crate) fn render_cash_for_prompt(portfolio: &Value) -> String {
    let known = portfolio
        .get("liquidites_known")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if !known {
        return "inconnu (non disponible dans les donnees — NE PAS supposer 0, \
ne raisonne PAS sur la capacite d'achat ni la liquidite disponible)"
            .to_string();
    }
    let cash = portfolio.get("liquidites").and_then(|v| v.as_f64()).unwrap_or(0.0);
    if cash <= 0.0 {
        "0€ (aucune liquidite disponible)".to_string()
    } else {
        format!("{cash:.0}€")
    }
}

// ── Previous syntheses loader ───────────────────────────────────

/// Load the last N global syntheses from report history for narrative continuity.
/// When `account` is non-empty, only artifacts matching that account are included.
/// `current_run_id`: never the run being written (its synthesis may be retried).
fn load_previous_syntheses(limit: usize, account: &str, current_run_id: &str) -> Vec<(String, String)> {
    let history_dir = crate::paths::resolve_report_history_dir();
    if !history_dir.exists() { return Vec::new(); }

    let filter_active = !account.is_empty();
    let mut entries: Vec<(String, String, String)> = Vec::new(); // (date, run_id, synthese)

    if let Ok(dir) = std::fs::read_dir(&history_dir) {
        for entry in dir.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") { continue; }
            let filename = entry.file_name().to_string_lossy().to_string();
            let date = filename.get(..8).unwrap_or("?").to_string();

            if let Ok(text) = std::fs::read_to_string(&path) {
                if let Ok(artifact) = serde_json::from_str::<Value>(&text) {
                    if artifact.get("run_id").and_then(|v| v.as_str()).is_some_and(|id| id == current_run_id) {
                        continue;
                    }
                    if filter_active {
                        let artifact_account = artifact.get("account").and_then(|v| v.as_str()).unwrap_or("");
                        if artifact_account != account { continue; }
                    }
                    let synthese = artifact.get("payload")
                        .and_then(|p| p.get("synthese_marche"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    if !synthese.is_empty() {
                        entries.push((filename.clone(), date, synthese.to_string()));
                    }
                }
            }
        }
    }

    // Sort by filename desc (most recent first), deduplicate by date prefix
    entries.sort_by(|a, b| b.0.cmp(&a.0));
    let mut seen_dates = std::collections::HashSet::new();
    entries.into_iter()
        .filter(|(_, date, _)| seen_dates.insert(date.clone()))
        .take(limit)
        .map(|(_, date, synthese)| (date, synthese))
        .collect()
}

/// Characters kept of the previous letters, latest first: the last one whole
/// (a letter is at most `synthesis_letter::LETTER_MAX_CHARS`, older and longer
/// ones lose their tail), the one before as a reminder. Cut at 600 they were
/// only their opening figures, which taught the model to open with figures.
const PREVIOUS_LETTER_CHARS: usize = 900;

/// The account's previous letter, for a story that goes on (both modes).
pub(crate) fn build_previous_syntheses_section(run_state: &Value) -> String {
    let field = |key: &str| run_state.get(key).and_then(|v| v.as_str()).unwrap_or("");
    let previous = load_previous_syntheses(1, field("account"), field("run_id"));
    let Some((date, letter)) = previous.first() else { return String::new() };
    format!(
        "TES LETTRES PRECEDENTES (la derniere, l'histoire que tu poursuis):\n[{}-{}-{}] {}\n\n\
         Consigne: poursuis cette histoire au lieu de la recommencer. Dis ce qui a change depuis, si ton avis d'alors tient \
         toujours et ce que sont devenus tes conseils. N'imite ni leur forme, ni leur vouvoiement, ni leurs inventaires de chiffres.",
        &date[..4],
        &date[4..6],
        &date[6..8],
        cut_at_sentence(letter, PREVIOUS_LETTER_CHARS)
    )
}

pub(crate) fn build_report_prompt(run_state: &Value) -> String {
    format!(
        r#"{synthesis_input}
---

Produis un JSON avec exactement ces champs:

{{
  "synthese_marche": "string (la lettre decrite ci-dessous)",
  "actions_immediates": [action objects],
  "prochaine_analyse": "string",
  "opportunites_watchlist": "string",
  "allocation_enveloppe": {{ "enveloppe_eur": 0.0, "lignes": [], "justification_cash": "" }},
  "recommandations": []
}}

{synthesis_brief}

{other_fields}

{allocation_schema}

Reponds uniquement en JSON valide."#,
        synthesis_input = crate::synthesis_letter::synthesis_input(run_state),
        synthesis_brief = crate::synthesis_letter::SYNTHESIS_BRIEF,
        other_fields = crate::synthesis_letter::OTHER_FIELDS_BRIEF,
        allocation_schema = crate::strategy_context::ALLOCATION_SCHEMA,
    )
}

// ── Line analysis prompt ─────────────────────────────────────────

pub(crate) fn build_line_analysis_prompt(
    line_context: &Value,
    run_state: &Value,
    agent_guidelines: Option<&str>,
    calibration_stats: Option<&crate::signal_accuracy::SignalAccuracyStats>,
) -> String {
    let portfolio = run_state.get("portfolio").cloned().unwrap_or_else(|| json!({}));
    let guidelines = agent_guidelines.unwrap_or_default();
    let ticker = line_context
        .get("ticker")
        .and_then(|v| v.as_str())
        .unwrap_or("UNKNOWN");
    let line_type = line_context
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("position");
    let is_watchlist = line_type == "watchlist";

    // ── Sections ──
    let section_position = build_position_section(line_context.get("row"), is_watchlist);
    let section_market = build_market_section(line_context.get("market"));
    let section_news = build_news_section(line_context.get("news"));
    let section_shared = build_shared_insights_section(line_context.get("shared_insights"));
    let section_memory = build_memory_section(line_context.get("line_memory"));
    let section_technical = build_technical_section(line_context.get("technical_snapshot"));
    let section_sector_cot = build_sector_cot_section(line_context.get("sector_cot"));
    let section_activity = build_activity_section(line_context.get("activity"));
    let section_data_quality = build_data_quality_section(line_context.get("market"));

    // P1-59 follow-up: cross-portfolio conviction calibration block. The
    // shared `build_conviction_calibration_section` helper renders the
    // block (`""` under 5 signals or all-empty tiers — see cold-start
    // cutoff). When the block is empty, we also skip the INSTRUCTIONS
    // reference sentence to avoid pointing the LLM at a missing section.
    // Re-uses the same helper as `build_native_line_prompt` to satisfy
    // BINDING `product_llm_mode_parity_2026_04` — both LLM modes must
    // see identical calibration rendering.
    let section_calibration: String = calibration_stats
        .map(build_conviction_calibration_section)
        .unwrap_or_default();
    let calibration_instruction: &str = if section_calibration.is_empty() {
        ""
    } else {
        "\n- Considere la section CALIBRATION CONVICTION ci-dessus quand tu fixes ta conviction (tu ne peux pas etre \"forte\" si ta tier \"forte\" est durablement <50 %)."
    };

    let guidelines_section = if guidelines.is_empty() {
        String::new()
    } else {
        format!("\nDIRECTIVES INVESTISSEUR:\n{guidelines}\n")
    };

    let mcp_suffix = mcp_validation_suffix(run_state);

    // Watchlist Curation v2 (D1): swap the verdict vocabulary + schema for
    // watchlist proposals. Single source via `LineSchemaFrame` so codex /
    // native / repair stay byte-identical for the same line.
    let frame = LineSchemaFrame::for_line(is_watchlist);
    let watchlist_framing = if frame.framing_intro.is_empty() {
        String::new()
    } else {
        format!("\n{}\n", frame.framing_intro)
    };

    format!(
        r#"Tu es un analyste financier qui s'adresse a un investisseur particulier non-expert. Sois factuel, concret et base sur les donnees fournies.

MEMOIRE LIGNE = accountability de nos analyses precedentes (signaux et theses Alfred). TECHNIQUE = etat marche actuel calcule sur ~250 jours OHLC (independant des runs). Les deux se completent : la memoire dit ce qu'on a annonce, la technique dit ce que dit le marche.
{watchlist_framing}
VALEUR ANALYSEE: {nom} ({ticker})
{section_position}
{section_market}
{section_data_quality}
{section_news}
{section_shared}
{section_sector_cot}
{section_activity}
{section_memory}

{section_calibration}

{section_technical}

CONTEXTE PORTEFEUILLE:
- Valeur totale: {total_value:.0}€
- Liquidites: {cash_display}
- Plus/moins-value totale: {total_gain:+.0}€
{guidelines_section}
---

Produis ton analyse en JSON UNIQUEMENT avec cette structure exacte:

{{
  "recommendation": {{
    "line_id": "{line_type}:{ticker_lower}",
    "ticker": "{ticker}",
    "type": "{line_type}",
    "signal": "{signal_enum}"{verdict_validation_schema_line},
    "conviction": "forte|moderee|faible",
    "target_weight_pct": null,
    "synthese": "4-6 phrases: actualite cle, indicateurs determinants, plan court et moyen terme",
    "analyse_technique": "3-4 phrases sur la tendance du prix",
    "analyse_fondamentale": "3-4 phrases sur la sante de l'entreprise",
    "analyse_sentiment": "2-3 phrases sur les actualites et le sentiment",
    "raisons_principales": ["raison 1", "raison 2", "raison 3"],
    "risques": ["risque concret 1", "risque concret 2"],
    "catalyseurs": ["catalyseur 1", "catalyseur 2"],
    "badges_keywords": ["mot-cle-1", "mot-cle-2", "mot-cle-3"],
    "action_recommandee": "instruction CHIFFREE (voir regle action_recommandee ci-dessous)",
    "reanalyse_after": "YYYY-MM-DD",
    "reanalyse_reason": "prochain catalyseur",
    "deep_news_summary": "synthese 100-500 chars des actualites les plus impactantes pour cet investissement",
    "deep_news_quality_score": 75,
    "deep_news_relevance": "high|medium|low",
    "deep_news_staleness": "fresh|recent|stale",
    "sector_analysis": "2-3 phrases sur le positionnement sectoriel (COT, tendances, risques macro)"{extracted_fundamentals_field}
  }}
}}

Regles strictes:
- synthese: minimum 150 caracteres, explique comme a un ami
- {action_rule_line}
- {target_weight_rule_line}
{strategy_rules}
- badges_keywords: 3-8 mots courts, specifiques, orientes decision (pas de signal/conviction/secteur seul)
  - au moins 1 badge "fait d'actualite" (ex: "restructuration en cours")
  - au moins 1 badge "risque/chiffre" (ex: "PER 35x eleve")
  - au moins 1 badge "plan/trigger" (ex: "attendre resultats T1")

DEEP NEWS — process:
- Evalue la qualite des actualites avec un score 0-100 (deep_news_quality_score):
  - recence (0-35): articles des derniers jours = score eleve
  - pertinence (0-35): lien direct avec la societe, contenu actionnable
  - diversite sources (0-20): plusieurs sources credibles > source unique
  - utilite signal (0-10): catalyseurs/risques concrets > bruit
- deep_news_summary: ta PROPRE analyse des actualites (100-500 chars), pas une copie.
  Les articles avec "RESUME APPROFONDI (cache)" fournissent du contexte — synthetise-les
  avec les nouvelles infos pour produire une analyse FRAICHE et actionnelle.
  Ne copie PAS le cache tel quel — ajoute ton interpretation et les implications pour l'investisseur.
- BUDGET WEB: maximum 1 recherche web par ligne, uniquement si le score < 30 et les
  donnees fournies sont vraiment insuffisantes pour une analyse. Prefere toujours
  analyser avec les donnees disponibles plutot que chercher sur le web.
- Si tu lis un article en profondeur via web, appelle persist_deep_news pour enrichir
  le cache collectif (les prochains runs beneficieront du resume).
- deep_news_relevance: "high" si directement actionnable, "medium" si contextuel, "low" si marginal
- deep_news_staleness: "fresh" si <3 jours, "recent" si <7 jours, "stale" si >7 jours
- Si des analyses precedentes contiennent une "Synthese news precedentes",
  integre et mets a jour ces insights dans deep_news_summary (ne perds pas l'historique).

- Si donnees marche incompletes, donne plus de poids aux actualites et evenements
- Si tu changes de signal par rapport au precedent (memoire), explique pourquoi
- {insufficient_data_rule}{verdict_coherence_rule_line}{calibration_instruction}
{mcp_suffix}
Reponds uniquement en JSON valide."#,
        nom = as_text(line_context.get("row").and_then(|r| r.get("nom")).or(Some(&json!(ticker)))),
        ticker = ticker,
        ticker_lower = ticker.to_lowercase(),
        line_type = line_type,
        section_position = section_position,
        section_market = section_market,
        section_data_quality = section_data_quality,
        section_news = section_news,
        section_shared = section_shared,
        section_memory = section_memory,
        section_calibration = section_calibration,
        section_technical = section_technical,
        total_value = portfolio.get("valeur_totale").and_then(|v| v.as_f64()).unwrap_or(0.0),
        total_gain = portfolio.get("plus_value_totale").and_then(|v| v.as_f64()).unwrap_or(0.0),
        cash_display = render_cash_for_prompt(&portfolio),
        guidelines_section = guidelines_section,
        extracted_fundamentals_field = if has_missing_market_fundamentals(line_context.get("market")) {
            ",\n    \"extracted_fundamentals\": {\"pe_ratio\": null, \"revenue_growth\": null, \"profit_margin\": null, \"debt_to_equity\": null}"
        } else {
            ""
        },
        mcp_suffix = mcp_suffix,
        calibration_instruction = calibration_instruction,
        target_weight_rule_line = TARGET_WEIGHT_PCT_SCHEMA_LINE,
        strategy_rules = crate::strategy_context::line_strategy_rules(),
        watchlist_framing = watchlist_framing,
        signal_enum = frame.signal_enum,
        verdict_validation_schema_line = frame.verdict_validation_schema_line,
        action_rule_line = frame.action_rule_line,
        insufficient_data_rule = frame.insufficient_data_rule,
        verdict_coherence_rule_line = if frame.verdict_coherence_rule.is_empty() {
            String::new()
        } else {
            format!("\n- {}", frame.verdict_coherence_rule)
        },
    )
}

// ── Structured sections ──────────────────────────────────────────

fn build_position_section(row: Option<&Value>, is_watchlist: bool) -> String {
    if is_watchlist {
        return "POSITION: NON DETENU — Analyse pour potentielle entree en position".to_string();
    }
    let r = match row {
        Some(v) if v.is_object() => v,
        _ => return "POSITION ACTUELLE: n/a".to_string(),
    };
    let name = as_text(r.get("nom"));
    let compte = as_text(r.get("compte"));
    let isin = as_text(r.get("isin"));
    // An amount nobody stated is told as such: a 0 reads as a fact.
    let stated = |key: &str, show: &dyn Fn(f64) -> String| {
        r.get(key).and_then(Value::as_f64).map_or_else(|| "inconnu".to_string(), show)
    };
    let gain_pct = r.get("plus_moins_value_pct").and_then(Value::as_f64).map(|p| format!(" ({p:+.1}%)")).unwrap_or_default();

    let mut lines = vec![format!("POSITION ACTUELLE: {name} ({isin})")];
    lines.push(format!("- Quantite: {}", stated("quantite", &|q| format!("{q} titres"))));
    lines.push(format!("- Prix de revient: {}", stated("prix_revient", &|v| format!("{}€", level_text(v)))));
    lines.push(format!("- Valeur actuelle: {}", stated("valeur_actuelle", &|v| format!("{v:.0}€"))));
    lines.push(format!("- Plus/moins-value: {}", stated("plus_moins_value", &|v| format!("{v:+.0}€{gain_pct}"))));
    if !compte.is_empty() {
        lines.push(format!("- Compte: {compte}"));
    }
    lines.join("\n")
}

/// A share price or a level of its chart: to the cent, four decimals under one
/// unit, where a cent is a large part of the price.
fn level_text(value: f64) -> String {
    let decimals = if value.abs() < 1.0 { 4 } else { 2 };
    format!("{value:.decimals$}")
}

/// Human label of a quote currency code; Yahoo minor units are spelled out so
/// the model never reads pence as pounds (`GBp` → `GBp (pence)`).
pub(crate) fn quote_currency_label(code: &str) -> String {
    match code {
        "GBp" | "GBX" => format!("{code} (pence)"),
        "ZAc" => format!("{code} (cents de rand)"),
        "ILA" => format!("{code} (agorot)"),
        _ => code.to_string(),
    }
}

/// `- {label}: 273.95 DKK` — the market spot (`prix_actuel`, or the legacy
/// `price` key) with its stated quote currency. An unstated currency is
/// said so, never assumed to be EUR.
fn market_price_line(m: &Value, label: &str) -> Option<String> {
    let p = m.get("prix_actuel").or_else(|| m.get("price")).and_then(|v| v.as_f64())?;
    let currency = crate::native_collection_helpers::market_quote_currency(m)
        .map(quote_currency_label)
        .unwrap_or_else(|| "(devise de cotation non communiquee)".to_string());
    Some(format!("- {label}: {} {currency}", level_text(p)))
}

/// One-line warning rendered next to the market data when the spot is quoted
/// in another currency than the position values (EUR). Empty otherwise.
/// Shared by the codex, repair and native line prompts (parity contract).
pub(crate) fn build_price_currency_note(market: Option<&Value>) -> String {
    let position_currency = crate::native_collection_helpers::POSITION_CURRENCY;
    match market.and_then(crate::native_collection_helpers::market_quote_currency) {
        Some(quote) if quote != position_currency => format!(
            "DEVISES: le cours de marche et les niveaux techniques sont cotes en {}, la position (PRU, valeur, plus-value) est valorisee en {position_currency}. Ne compare jamais ce cours au PRU sans conversion de change.",
            quote_currency_label(quote)
        ),
        _ => String::new(),
    }
}

fn build_market_section(market: Option<&Value>) -> String {
    let m = match market {
        Some(v) if v.is_object() => v,
        _ => return "DONNEES DE MARCHE: aucune donnee disponible".to_string(),
    };
    let mut lines = vec!["DONNEES DE MARCHE:".to_string()];

    if let Some(line) = market_price_line(m, "Prix actuel") {
        lines.push(line);
    }
    let note = build_price_currency_note(Some(m));
    if !note.is_empty() {
        lines.push(format!("- {note}"));
    }
    if let Some(p) = m.get("pe_ratio").and_then(|v| v.as_f64()) { lines.push(format!("- PER: {p:.1}")); }
    if let Some(r) = m.get("revenue_growth").and_then(|v| v.as_f64()) { lines.push(format!("- Croissance CA: {r:+.1}%")); }
    if let Some(mg) = m.get("profit_margin").and_then(|v| v.as_f64()) { lines.push(format!("- Marge operationnelle: {mg:.1}%")); }
    if let Some(d) = m.get("debt_to_equity").and_then(|v| v.as_f64()) { lines.push(format!("- Dette/Capitaux propres: {d:.2}")); }
    if let Some(dy) = m.get("dividend_yield").and_then(|v| v.as_f64()) { lines.push(format!("- Rendement dividende: {dy:.1}%")); }

    if lines.len() == 1 { lines.push("- Aucune donnee disponible".to_string()); }

    // Web search context (if available)
    if let Some(ctx) = m.get("web_search_context").and_then(|v| v.as_array()) {
        if !ctx.is_empty() {
            lines.push("\nSOURCES WEB (recherche complementaire):".to_string());
            for item in ctx {
                let title = item.get("title").and_then(|v| v.as_str()).unwrap_or("");
                let snippet = item.get("snippet").and_then(|v| v.as_str()).unwrap_or("");
                if !snippet.is_empty() {
                    lines.push(format!("- {title}: {snippet}"));
                }
            }
        }
    }

    lines.join("\n")
}

fn build_data_quality_section(market: Option<&Value>) -> String {
    let m = match market {
        Some(v) if v.is_object() => v,
        _ => return "QUALITE DONNEES: aucune donnee marche".to_string(),
    };

    let mut missing = Vec::new();
    if m.get("pe_ratio").and_then(|v| v.as_f64()).is_none() { missing.push("PER"); }
    if m.get("revenue_growth").and_then(|v| v.as_f64()).is_none() { missing.push("croissance CA"); }
    if m.get("profit_margin").and_then(|v| v.as_f64()).is_none() { missing.push("marge"); }
    if m.get("debt_to_equity").and_then(|v| v.as_f64()).is_none() { missing.push("dette/equity"); }

    if missing.is_empty() {
        "QUALITE DONNEES: fondamentaux complets".to_string()
    } else {
        format!(
            "QUALITE DONNEES:\n- Fondamentaux manquants: {}\n- Consigne: analyse avec les donnees disponibles. Donne plus de poids aux actualites si les fondamentaux sont incomplets.",
            missing.join(", ")
        )
    }
}

fn build_news_section(news: Option<&Value>) -> String {
    let items = news.and_then(|v| {
        v.as_array()
            .or_else(|| v.get("items").and_then(|i| i.as_array()))
            .or_else(|| v.get("articles").and_then(|i| i.as_array()))
    });
    match items {
        Some(arr) if !arr.is_empty() => {
            let mut deep_lines = Vec::new();
            let mut fresh_lines = Vec::new();

            // Separate cached (with deep summary + scores) from uncached
            let mut cached_articles: Vec<(i64, String)> = Vec::new(); // (score, formatted)
            let mut uncached_articles: Vec<(String, String, String, String, String)> = Vec::new(); // (date, title, source, url, snippet)

            for item in arr {
                let title = item.get("title").or_else(|| item.get("titre"))
                    .and_then(|v| v.as_str()).unwrap_or("");
                if title.is_empty() { continue; }
                let source = item.get("source").and_then(|v| v.as_str()).unwrap_or("");
                let date = item.get("date").or_else(|| item.get("published_at"))
                    .and_then(|v| v.as_str()).unwrap_or("");
                let url = item.get("url").or_else(|| item.get("link"))
                    .and_then(|v| v.as_str()).unwrap_or("");
                let deep_summary = item.get("deep_summary").and_then(|v| v.as_str()).unwrap_or("");
                let is_cached = item.get("deep_summary_cached").and_then(|v| v.as_bool()).unwrap_or(false);
                let deep_score = item.get("deep_quality_score").and_then(|v| v.as_i64()).unwrap_or(0);
                let snippet = item.get("summary").or_else(|| item.get("resume"))
                    .and_then(|v| v.as_str()).unwrap_or("");
                let date_short = if date.len() >= 10 { &date[..10] } else { date };

                if is_cached && !deep_summary.is_empty() {
                    let relevance = item.get("deep_relevance")
                        .or_else(|| item.get("relevance"))
                        .and_then(|v| v.as_str()).unwrap_or("");
                    let staleness = item.get("deep_staleness")
                        .or_else(|| item.get("staleness"))
                        .and_then(|v| v.as_str()).unwrap_or("");
                    let line = format!("- [{}] {} ({}) score={} relevance={} staleness={}\n   RESUME: {}",
                        source, title, date_short, deep_score, relevance, staleness,
                        truncate_chars(deep_summary, 500));
                    cached_articles.push((deep_score, line));
                } else {
                    uncached_articles.push((
                        date.to_string(), title.to_string(), source.to_string(),
                        url.to_string(), snippet.to_string(),
                    ));
                }
            }

            // Sort cached by score (best first) — most relevant summaries at top
            cached_articles.sort_by(|a, b| b.0.cmp(&a.0));

            // Sort uncached by date (most recent first) — best candidate for deep reading
            uncached_articles.sort_by(|a, b| b.0.cmp(&a.0));

            // Build output
            let mut lines = vec!["ACTUALITES RECENTES:".to_string()];

            if !cached_articles.is_empty() {
                lines.push("  Resumes approfondis (cache, tries par pertinence):".to_string());
                for (_, line) in &cached_articles {
                    deep_lines.push(line.clone());
                }
                lines.extend(deep_lines);
            }

            // Select 1 best uncached article for deep reading (most recent with URL)
            let mut selected = false;
            for (i, (date, title, source, url, snippet)) in uncached_articles.iter().enumerate() {
                let date_short = if date.len() >= 10 { &date[..10] } else { date };
                if !selected && !url.is_empty() {
                    selected = true;
                    fresh_lines.push(format!("- [{}] {} ({}) [url: {}]", source, title, date_short, truncate_chars(url, 80)));
                    if !snippet.is_empty() {
                        fresh_lines.push(format!("   {}", truncate_chars(snippet, 200)));
                    }
                    fresh_lines.push("   → CANDIDAT: si budget web dispo, lis cet article et appelle persist_deep_news".to_string());
                } else {
                    fresh_lines.push(format!("- [{}] {} ({})", source, title, date_short));
                    if !snippet.is_empty() && i < 3 { // Only show snippets for top 3
                        fresh_lines.push(format!("   {}", truncate_chars(snippet, 150)));
                    }
                }
            }

            if !fresh_lines.is_empty() {
                lines.push("  Autres articles (snippets, tries par date):".to_string());
                lines.extend(fresh_lines);
            }
            lines.join("\n")
        }
        _ => "ACTUALITES RECENTES: aucune actualite disponible".to_string(),
    }
}

fn build_shared_insights_section(insights: Option<&Value>) -> String {
    let m = match insights {
        Some(v) if v.is_object() && !v.as_object().map(|o| o.is_empty()).unwrap_or(true) => v,
        _ => return String::new(),
    };

    let mut lines = vec!["ANALYSES PRECEDENTES (autres investisseurs, anonymisees):".to_string()];

    if let Some(s) = m.get("analyse_fondamentale").and_then(|v| v.as_str()) {
        if !s.is_empty() { lines.push(format!("- Fondamentale: {s}")); }
    }
    if let Some(s) = m.get("analyse_technique").and_then(|v| v.as_str()) {
        if !s.is_empty() { lines.push(format!("- Technique: {s}")); }
    }
    if let Some(s) = m.get("analyse_sentiment").and_then(|v| v.as_str()) {
        if !s.is_empty() { lines.push(format!("- Sentiment: {s}")); }
    }
    if let Some(arr) = m.get("risques").and_then(|v| v.as_array()) {
        let items: Vec<&str> = arr.iter().filter_map(|v| v.as_str()).collect();
        if !items.is_empty() { lines.push(format!("- Risques: {}", items.join(", "))); }
    }
    if let Some(arr) = m.get("catalyseurs").and_then(|v| v.as_array()) {
        let items: Vec<&str> = arr.iter().filter_map(|v| v.as_str()).collect();
        if !items.is_empty() { lines.push(format!("- Catalyseurs: {}", items.join(", "))); }
    }
    if let Some(s) = m.get("deep_news_collective_summary").and_then(|v| v.as_str()) {
        if !s.is_empty() {
            lines.push(format!("- Synthese news precedentes: {s}"));
            lines.push("  Consigne: integre dans deep_news_summary en conservant les insights precedents (max 500 chars).".to_string());
        }
    }
    if let Some(n) = m.get("contributor_count").and_then(|v| v.as_u64()) {
        let updated = m.get("updated_at").and_then(|v| v.as_str()).unwrap_or("?");
        lines.push(format!("  ({n} contributeur(s), maj: {updated})"));
    }

    if lines.len() == 1 { return String::new(); }
    lines.join("\n")
}

fn build_activity_section(activity: Option<&Value>) -> String {
    let arr = match activity {
        Some(Value::Array(a)) if !a.is_empty() => a,
        _ => return String::new(),
    };

    let mut lines = vec!["HISTORIQUE DES OPERATIONS RECENTES:".to_string()];
    for item in arr.iter().take(10) {
        let date = item.get("date").and_then(|v| v.as_str()).unwrap_or("?");
        let action = item.get("action").and_then(|v| v.as_str()).unwrap_or("?");
        let amount = crate::finary_valuation::activity_amount_text(item);
        let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let qty_str = item.get("quantity")
            .and_then(|v| v.as_f64())
            .map(|q| format!(" x{q:.0}"))
            .unwrap_or_default();
        lines.push(format!("- {date}: {action}{qty_str} — {amount} ({name})"));
    }

    lines.push("\nConsigne: analyse les decisions passees (bon timing? prix moyen d'achat vs cours actuel? renforcements/allegements pertinents?). Commente les bonnes et mauvaises decisions, et utilise-les pour calibrer ta recommandation.".to_string());
    lines.join("\n")
}

fn build_sector_cot_section(sector_cot: Option<&Value>) -> String {
    let data = match sector_cot {
        Some(v) if v.is_object() => v,
        _ => return String::new(),
    };

    let sector = data.get("sector").and_then(|v| v.as_str()).unwrap_or("");
    if sector.is_empty() { return String::new(); }

    let sector_upper = sector.to_uppercase().replace('_', " ");
    let mut lines = vec![format!("POSITIONNEMENT SECTORIEL ({sector_upper}):")];

    // COT contracts
    if let Some(cot_obj) = data.get("cot") {
        let contracts = cot_obj.get("contracts").and_then(|v| v.as_array());
        if let Some(contracts) = contracts {
            for item in contracts {
                let contract = item.get("contract").and_then(|v| v.as_str()).unwrap_or("?");
                let net = item.get("noncomm_net").and_then(|v| v.as_i64()).unwrap_or(0);
                let change = item.get("change_noncomm_net").and_then(|v| v.as_i64()).unwrap_or(0);
                let sentiment = item.get("sentiment").and_then(|v| v.as_str()).unwrap_or("?");
                let sign = if change >= 0 { "+" } else { "" };
                lines.push(format!(
                    "- {contract}: net speculateurs = {net} ({sign}{change}), sentiment = {sentiment}"
                ));
            }
        }
    }

    // Sector analysis memo (from previous analyses)
    if let Some(analysis) = data.get("sector_analysis").and_then(|v| v.as_str()) {
        if !analysis.is_empty() {
            lines.push(format!("- Memo sectoriel precedent: {}", truncate_chars(analysis, 400)));
        }
    }

    if lines.len() == 1 { return String::new(); }
    lines.push("\nConsigne: integre le positionnement COT dans ton analyse de sentiment. Un COT tres haussier/baissier sur les futures du secteur est un signal macro a mentionner.".to_string());
    lines.join("\n")
}

/// Render the TECHNIQUE section consumed by all 4 prompt builders (codex
/// MCP / native / repair). Output is identical across modes
/// (BINDING parity contract).
///
/// Input is the `technical_snapshot` envelope as returned by the VPS
/// `/market/technicals` endpoint — fields are all optional, partial data is
/// rendered as best-effort. When the snapshot is `None` / empty / lacks
/// `indicators`, returns a single-line fallback so the model knows the data
/// is unavailable (vs. silently missing).
///
/// Style note: French, lower-case interpretation hints, consistent with
/// `build_memory_section` and `build_data_quality_section`.
pub(crate) fn build_technical_section(snapshot: Option<&Value>) -> String {
    technical_section(snapshot, true)
}

/// The same facts without where they come from (chat).
pub(crate) fn technical_facts(snapshot: Option<&Value>) -> String {
    technical_section(snapshot, false)
}

fn technical_section(snapshot: Option<&Value>, provenance: bool) -> String {
    let snap = match snapshot {
        Some(v) if v.is_object() => v,
        _ => return "TECHNIQUE : non disponible (provider sans data pour ce ticker)".to_string(),
    };
    let indicators = match snap.get("indicators").and_then(|v| v.as_object()) {
        Some(o) if !o.is_empty() => o,
        _ => return "TECHNIQUE : non disponible (provider sans data pour ce ticker)".to_string(),
    };

    let as_of = snap.get("as_of").and_then(|v| v.as_str()).unwrap_or("date inconnue");
    let source = snap.get("source").and_then(|v| v.as_str()).unwrap_or("provider inconnu");
    let samples = snap.get("samples").and_then(|v| v.as_u64());

    // Price levels (SMA, 52w, ATR) are in the listing's quote currency —
    // labelled so a DKK / GBp series is never read as EUR.
    let levels = crate::native_collection_helpers::market_quote_currency(snap)
        .map(|c| format!(", niveaux en {}", quote_currency_label(c)))
        .unwrap_or_default();
    let header = match samples {
        _ if !provenance => format!("TECHNIQUE (au {as_of}{levels}) :"),
        Some(n) => format!("TECHNIQUE (au {as_of}, source {source}, samples {n}{levels}) :"),
        None => format!("TECHNIQUE (au {as_of}, source {source}{levels}) :"),
    };

    let mut lines = vec![header];

    let sma_20 = indicators.get("sma_20").and_then(|v| v.as_f64());
    let sma_50 = indicators.get("sma_50").and_then(|v| v.as_f64());
    let sma_200 = indicators.get("sma_200").and_then(|v| v.as_f64());
    let vs_sma200 = indicators.get("current_vs_sma_200_pct").and_then(|v| v.as_f64());
    let trend = indicators.get("trend_signal").and_then(|v| v.as_str()).unwrap_or("");

    // Prix vs SMA200 — paired with the explicit trend signal interpretation
    if let Some(pct) = vs_sma200 {
        let interp = match trend {
            "up" => format!("uptrend confirme (close > SMA50 > SMA200{stack})", stack = stack_hint(sma_20, sma_50, sma_200, true)),
            "down" => format!("downtrend confirme (close < SMA50 < SMA200{stack})", stack = stack_hint(sma_20, sma_50, sma_200, false)),
            "sideways" => "tendance laterale (SMA non alignees)".to_string(),
            _ => format!("tendance {}", if trend.is_empty() { "indeterminee" } else { trend }),
        };
        lines.push(format!("- Prix vs SMA200 : {pct:+.1}% ({interp})"));
    } else if let Some(s) = sma_200 {
        lines.push(format!("- SMA200 : {} (% delta indisponible)", level_text(s)));
    }

    // RSI(14)
    if let Some(rsi) = indicators.get("rsi_14").and_then(|v| v.as_f64()) {
        let interp = if rsi < 30.0 {
            "survente — rebond possible"
        } else if rsi > 70.0 {
            "surachat — risque de correction"
        } else {
            "neutre, pas de survente"
        };
        lines.push(format!("- RSI(14) : {rsi:.0} — {interp}"));
    }

    // MACD
    if let Some(macd) = indicators.get("macd").and_then(|v| v.as_object()) {
        let line = macd.get("line").and_then(|v| v.as_f64());
        let signal = macd.get("signal").and_then(|v| v.as_f64());
        let hist = macd.get("hist").and_then(|v| v.as_f64());
        if let (Some(l), Some(s), Some(h)) = (line, signal, hist) {
            let interp = if h > 0.0 {
                "momentum haussier"
            } else if h < 0.0 {
                "momentum baissier"
            } else {
                "momentum neutre"
            };
            lines.push(format!("- MACD : {l:.2} / signal {s:.2} / hist {h:+.2} — {interp}"));
        }
    }

    // ATR(14)
    if let Some(atr) = indicators.get("atr_14").and_then(|v| v.as_f64()) {
        // Without close, fall back to absolute value; relative interpretation
        // only when sma_200 is known (proxy for current price magnitude).
        let interp = if let Some(price_ref) = sma_200 {
            if price_ref > 0.0 {
                let pct = (atr / price_ref) * 100.0;
                if pct < 1.5 { "volatilite faible" }
                else if pct < 3.0 { "volatilite moderee" }
                else { "volatilite elevee" }
            } else {
                "volatilite (reference indisponible)"
            }
        } else {
            "volatilite (reference indisponible)"
        };
        lines.push(format!("- ATR(14) : {} — {interp}", level_text(atr)));
    }

    // 52w high/low — render together when at least one is known
    let high = indicators.get("high_52w").and_then(|v| v.as_f64());
    let low = indicators.get("low_52w").and_then(|v| v.as_f64());
    let from_high = indicators.get("current_vs_high_52w_pct").and_then(|v| v.as_f64());
    if let (Some(h), Some(l)) = (high, low) {
        let from_low_pct = if l > 0.0 && h > l {
            Some(((h - l) / l) * 100.0) // rough proxy for "close vs low" when no current price field
        } else {
            None
        };
        // Prefer the server-provided distance-to-high when available.
        let high_part = match from_high {
            Some(pct) => format!("haut {} ({pct:+.1}%)", level_text(h)),
            None => format!("haut {}", level_text(h)),
        };
        let low_part = match from_low_pct {
            Some(pct) => format!("bas {} (+{pct:.1}%)", level_text(l)),
            None => format!("bas {}", level_text(l)),
        };
        lines.push(format!("- 52w : {high_part}, {low_part}"));
    } else if let Some(h) = high {
        lines.push(format!("- 52w haut : {}", level_text(h)));
    } else if let Some(l) = low {
        lines.push(format!("- 52w bas : {}", level_text(l)));
    }

    if lines.len() == 1 {
        // Header only, no indicator rendered — should be very rare given the
        // empty-indicators guard above, but be safe.
        return "TECHNIQUE : non disponible (provider sans data pour ce ticker)".to_string();
    }

    lines.join("\n")
}

/// Helper for the TECHNIQUE "stack" tail in the trend interpretation.
/// Renders e.g. "; SMA20 142.3 > SMA50 138.7 > SMA200 130.1" when all three
/// are known. Empty string otherwise — keeps the line readable.
fn stack_hint(s20: Option<f64>, s50: Option<f64>, s200: Option<f64>, ascending: bool) -> String {
    match (s20, s50, s200) {
        (Some(a), Some(b), Some(c)) => {
            let cmp = if ascending { '>' } else { '<' };
            format!("; SMA20 {} {cmp} SMA50 {} {cmp} SMA200 {}", level_text(a), level_text(b), level_text(c))
        }
        _ => String::new(),
    }
}

const NO_LINE_HISTORY: &str = "MEMOIRE LIGNE: premiere analyse (pas d'historique)";

/// Longest rendering of each statement of the user.
const USER_STATEMENT_CHARS: usize = 600;
/// Replaced notes shown after the current one.
const PREVIOUS_NOTES_SHOWN: usize = 2;

/// The line's memory in an analysis prompt: the facts
/// ([`render_line_memory`]) and what to do with them.
pub(crate) fn build_memory_section(memory: Option<&Value>) -> String {
    let mut out = render_line_memory(memory);
    let first_analysis = out.starts_with(NO_LINE_HISTORY);
    if crate::user_memory::speaks(memory.and_then(|m| m.get("user_action"))) {
        out.push_str(&format!("\n{}", crate::user_memory::USER_WORDS_RULE));
    }
    if !first_analysis {
        out.push_str("\n\nConsigne: construis un NARRATIF progressif. Ce qui a CHANGE depuis la derniere analyse. Si tu changes de signal, explique le declencheur. Si tu confirmes, dis pourquoi la these tient malgre l'evolution du marche.");
    }
    out
}

/// Light checks shown to a model, newest first.
const CHECKS_SHOWN: usize = 3;

/// The light checks that kept the card since its last full analysis.
fn check_lines(memory: &Value) -> Vec<String> {
    let checks = memory.get("checks").and_then(|v| v.as_array()).into_iter().flatten();
    checks
        .take(CHECKS_SHOWN)
        .map(|c| {
            let field = |key: &str| c.get(key).and_then(|v| v.as_str()).unwrap_or_default();
            format!("- Verifiee le {} sans nouvelle analyse: {}", field("date"), truncate_chars(field("constat"), 300))
        })
        .collect()
}

/// The line's memory as facts: past signal and return, trend, themes, thesis,
/// and what the user said (always, dated — also on a line never analysed).
pub(crate) fn render_line_memory(memory: Option<&Value>) -> String {
    let m = memory.unwrap_or(&Value::Null);
    let user_lines =
        crate::user_memory::render(m.get("user_action"), USER_STATEMENT_CHARS, PREVIOUS_NOTES_SHOWN);

    // V2 detection: schema_version == 2 or a signal history. Anything else
    // (fresh install, pre-V2 data, a note on a line not analysed yet) is a
    // first analysis.
    let has_history = m.get("signal_history").and_then(|v| v.as_array()).is_some_and(|a| !a.is_empty());
    if !has_history && m.get("schema_version").and_then(|v| v.as_u64()) != Some(2) {
        return std::iter::once(NO_LINE_HISTORY.to_string()).chain(user_lines).collect::<Vec<_>>().join("\n");
    }

    let mut lines = vec!["MEMOIRE LIGNE (historique persistant):".to_string()];

    // Bug B follow-up — when the zero-price repair has flagged this ticker,
    // the persisted `price_at_signal` / `return_since_signal_pct` values are
    // not real prices (every provider was failing for weeks). Render the
    // signal WITHOUT the price/return tail so the LLM doesn't see "prix:
    // 0.00€" and decide there is no quote available.
    let price_data_unavailable = m
        .get("price_data_unavailable")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    // Signal + price tracking
    if let Some(pt) = m.get("price_tracking") {
        let signal = pt.get("last_signal").and_then(|v| v.as_str()).unwrap_or("");
        let conviction = m.get("conviction").and_then(|v| v.as_str()).unwrap_or("");
        let date = pt.get("last_signal_date").and_then(|v| v.as_str()).unwrap_or("");
        let price = pt.get("price_at_signal").and_then(|v| v.as_f64()).unwrap_or(0.0);
        // Anchor currency: the anchor's own when recorded, else the tracking
        // currency; a legacy entry states none (no unit printed, never "€").
        let price_unit = pt
            .get("price_at_signal_currency")
            .or_else(|| pt.get("currency"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(|c| format!(" {}", quote_currency_label(c)))
            .unwrap_or_default();
        let ret = pt.get("return_since_signal_pct").and_then(|v| v.as_f64());
        let accuracy = pt.get("signal_accuracy").and_then(|v| v.as_str()).unwrap_or("");
        let return_part = match (accuracy, ret) {
            ("currency_mismatch", _) => {
                "rendement: non calculable (cours au signal et cours actuel dans des devises differentes)".to_string()
            }
            (_, r) => format!("rendement: {:+.1}%", r.unwrap_or(0.0)),
        };
        let accuracy_mark = match accuracy {
            "correct" => " \u{2713} correct",
            "incorrect" => " \u{2717} incorrect",
            _ => "",
        };
        if !signal.is_empty() {
            if price_data_unavailable {
                lines.push(format!(
                    "- Signal: {signal} ({conviction}) depuis {date} | prix au signal indisponible (donnees marche manquantes)"
                ));
            } else {
                lines.push(format!(
                    "- Signal: {signal} ({conviction}) depuis {date} | prix: {}{price_unit} | {return_part}{accuracy_mark}",
                    level_text(price)
                ));
            }
        }
    }

    // Trend
    if let Some(trend) = m.get("trend").and_then(|v| v.as_str()) {
        if !trend.is_empty() {
            lines.push(format!("- Tendance 3 analyses: {trend}"));
        }
    }

    // News themes
    if let Some(arr) = m.get("news_themes").and_then(|v| v.as_array()) {
        let items: Vec<&str> = arr.iter().filter_map(|v| v.as_str()).take(10).collect();
        if !items.is_empty() {
            lines.push(format!("- Themes: {}", items.join(", ")));
        }
    }

    // Key reasoning
    if let Some(reasoning) = m.get("memory_narrative").or_else(|| m.get("key_reasoning")).and_then(|v| v.as_str()) {
        if !reasoning.is_empty() {
            lines.push(format!("- These: {}", truncate_chars(reasoning, 400)));
        }
    }

    lines.extend(user_lines);
    lines.extend(check_lines(m));
    lines.join("\n")
}

// ── P1-59: conviction calibration section ────────────────────────
//
// Cross-portfolio aggregation of Alfred's own track record, broken
// down by conviction tier (forte / moderee / faible). Injected into
// the per-line analysis prompt so the LLM can calibrate the
// conviction it assigns to new recos against its historical
// accuracy on each tier.
//
// Cold-start cutoff: `total_signals < 5` returns "" — the home
// retrospective UI uses the same 5-signal threshold (`app.js`
// section 8) because a sub-5 sample is statistically meaningless.
//
// Tiers with `n == 0` are NOT rendered (we don't want
// "forte: 0/0 correctes (0 %)" cluttering the prompt). All three
// tiers may still be present in the underlying stats; we filter at
// render time.
pub(crate) fn build_conviction_calibration_section(
    stats: &crate::signal_accuracy::SignalAccuracyStats,
) -> String {
    if stats.total_signals < 5 {
        return String::new();
    }

    let mut tier_lines: Vec<String> = Vec::new();
    let mut push_tier = |name: &str, t: &crate::signal_accuracy::ConvictionStats| {
        if t.n == 0 {
            return; // skip empty tiers — no "0/0 correctes"
        }
        let pct = (t.correct as f64) * 100.0 / (t.n as f64);
        tier_lines.push(format!(
            "- {name}: {}/{} correctes ({:.0} %)",
            t.correct, t.n, pct
        ));
    };
    push_tier("forte", &stats.by_conviction.forte);
    push_tier("moderee", &stats.by_conviction.moderee);
    push_tier("faible", &stats.by_conviction.faible);

    if tier_lines.is_empty() {
        // total_signals >= 5 but no entry carried a valid tiered
        // conviction (all "high" / empty / typo) — nothing useful to
        // calibrate against. Render nothing.
        return String::new();
    }

    let mut out = String::from("CALIBRATION CONVICTION (ton historique):\n");
    out.push_str(&tier_lines.join("\n"));
    out.push_str("\nSi une tier est durablement <50 %, sois plus humble sur ce niveau. Si une tier est >70 %, tu peux la maintenir.");
    out
}

// ── Watchlist generation ─────────────────────────────────────────
//
// NOTE: `build_watchlist_prompt` is intentionally NOT extended with
// `build_technical_section`. The watchlist prompt is portfolio-level — it
// asks the model to SUGGEST 5 new tickers complementary to the existing
// positions, based purely on diversification and account universe (PEA/CTO).
// It receives no per-line `technical_snapshot` for the suggested tickers
// (those tickers don't exist in `run_state` yet — they're the output, not
// the input). Injecting an empty TECHNIQUE section here would only add a
// "non disponible" line that the model can't act on. The 4 BINDING parity
// builders (codex line / native line / repair) all
// inject TECHNIQUE; watchlist is a 5th builder operating at a different
// level and is exempt.

/// Inputs to the watchlist generation prompt. Watchlist Curation v2 (D3/D4)
/// turns the generator into a *top-up*: the persisted/kept list is preserved,
/// the LLM is only asked for `topup_count` additional tickers, and it must
/// exclude both held tickers and already-kept watchlist tickers.
pub(crate) struct WatchlistPromptArgs<'a> {
    pub positions: &'a [Value],
    pub portfolio: &'a Value,
    pub guidelines: &'a str,
    pub account: &'a str,
    /// How many NEW tickers the LLM should propose (the gap to ~5).
    pub topup_count: usize,
    /// Tickers already kept on the watchlist that must NOT be re-proposed.
    pub kept_tickers: &'a [String],
    /// Free-text per-account directive (D4), e.g. "ce compte est ETF/fonds".
    pub account_feedback: &'a str,
}

pub(crate) fn build_watchlist_prompt(args: &WatchlistPromptArgs) -> String {
    let WatchlistPromptArgs {
        positions,
        portfolio,
        guidelines,
        account,
        topup_count,
        kept_tickers,
        account_feedback,
    } = *args;

    let position_tickers: Vec<String> = positions
        .iter()
        .map(|p| {
            let ticker = p.get("ticker").and_then(|v| v.as_str()).unwrap_or("?");
            let nom = p.get("nom").and_then(|v| v.as_str()).unwrap_or("");
            let isin = p.get("isin").and_then(|v| v.as_str()).unwrap_or("");
            format!("- {ticker} ({nom}) [ISIN:{isin}]")
        })
        .collect();
    let total_value = portfolio.get("valeur_totale").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let cash_display = render_cash_for_prompt(portfolio);

    let guidelines_section = if guidelines.is_empty() {
        String::new()
    } else {
        format!("\nDIRECTIVES INVESTISSEUR:\n{guidelines}\n")
    };

    // D4 — free-text per-account directive. When the user says the account is
    // ETF/fund-oriented, bias the suggestions toward ETFs/funds.
    let feedback_section = if account_feedback.trim().is_empty() {
        String::new()
    } else {
        format!(
            "\nDIRECTIVES WATCHLIST (compte): {}\n(Respecte ces directives en priorite : si elles impliquent une preference ETF/fonds, propose des ETF/fonds et evite le stock-picking d'actions individuelles.)\n",
            account_feedback.trim()
        )
    };

    // D3 — exclude already-kept watchlist tickers in addition to held ones.
    let kept_section = if kept_tickers.is_empty() {
        String::new()
    } else {
        format!(
            "\nDEJA EN WATCHLIST (ne PAS reproposer): {}\n",
            kept_tickers.join(", ")
        )
    };

    let account_lower = account.to_lowercase();
    let is_pea = account_lower.contains("pea");
    let is_us = account_lower.contains("trading") || account_lower.contains("revolut")
        || account_lower.contains("degiro") || account_lower.contains("ibkr")
        || account_lower.contains("interactive");
    let universe_constraint = if is_pea {
        "- Univers: PEA europeen (Euronext Paris, Amsterdam, Bruxelles, Francfort). Pas de valeurs US."
    } else if is_us {
        "- Univers: international — grandes valeurs US (NYSE, NASDAQ) et internationales."
    } else {
        "- Univers: large — valeurs europeennes ou internationales selon la composition actuelle."
    };
    let ticker_example = if is_pea { "AIR" } else if is_us { "AAPL" } else { "AIR" };

    format!(
        r#"Tu es un conseiller financier qui aide a diversifier un portefeuille.

COMPTE: {account}

POSITIONS ACTUELLES (deja detenues — ne PAS les reproposer):
{positions}
{kept_section}{feedback_section}
PORTEFEUILLE: {total_value:.0}€ total, liquidites: {cash_display}
{guidelines_section}
Suggere exactement {topup_count} ticker(s) complementaire(s) (non detenus, non deja en watchlist) en te basant sur:
- Diversification sectorielle (quels secteurs sont sous-representes?)
{universe_constraint}
- Complementarite (pas de duplication avec les positions existantes ni la watchlist)
- Qualite (entreprises etablies avec fondamentaux solides)

Reponds en JSON strict:
{{
  "watchlist": [
    {{
      "ticker": "{ticker_example}",
      "nom": "Nom complet",
      "isin": "FR0000000000",
      "raison": "pourquoi cette opportunite pour CE portefeuille",
      "secteur": "secteur d'activite"
    }}
  ]
}}"#,
        account = account,
        positions = position_tickers.join("\n"),
        kept_section = kept_section,
        feedback_section = feedback_section,
        total_value = total_value,
        cash_display = cash_display,
        guidelines_section = guidelines_section,
        topup_count = topup_count,
        universe_constraint = universe_constraint,
        ticker_example = ticker_example,
    )
}

// ── Repair prompt ────────────────────────────────────────────────

pub(crate) fn build_repair_prompt(
    line_context: &Value,
    run_state: &Value,
    agent_guidelines: Option<&str>,
    validation_context: &Value,
    calibration_stats: Option<&crate::signal_accuracy::SignalAccuracyStats>,
) -> String {
    let portfolio = run_state.get("portfolio").cloned().unwrap_or_else(|| json!({}));
    let guidelines = agent_guidelines.unwrap_or_default();
    let ticker = line_context.get("ticker").and_then(|v| v.as_str()).unwrap_or("UNKNOWN");
    let is_watchlist = line_context
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("position")
        == "watchlist";

    let section_position = build_position_section(line_context.get("row"), is_watchlist);
    let section_market = build_market_section_no_web(line_context.get("market"));
    let section_news = build_news_section(line_context.get("news"));
    let section_memory = build_memory_section(line_context.get("line_memory"));
    let section_technical = build_technical_section(line_context.get("technical_snapshot"));

    // P1-59 follow-up: repair runs after a first-pass validation failure
    // — calibration matters just as much here, the LLM is re-deciding
    // conviction. Same helper, same gating (empty under 5 signals).
    let section_calibration: String = calibration_stats
        .map(build_conviction_calibration_section)
        .unwrap_or_default();
    let calibration_instruction: &str = if section_calibration.is_empty() {
        ""
    } else {
        "\n- Tiens compte de la section CALIBRATION CONVICTION ci-dessus quand tu corriges la conviction (pas \"forte\" si ta tier \"forte\" est durablement <50 %)."
    };

    let issues = validation_context
        .get("validation_issues")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join(", "))
        .unwrap_or_default();

    let rec_to_fix = validation_context
        .get("recommendation_to_fix")
        .map(|v| serde_json::to_string(v).unwrap_or_default())
        .unwrap_or_else(|| "{}".to_string());

    let guidelines_section = if guidelines.is_empty() {
        String::new()
    } else {
        format!("\nDIRECTIVES INVESTISSEUR:\n{guidelines}\n")
    };

    // Watchlist Curation v2 (D1): a watchlist repair must keep the entry-verdict
    // vocabulary — never let the held-position framing leak back in on a fix
    // pass. Single source via `LineSchemaFrame`.
    let frame = LineSchemaFrame::for_line(is_watchlist);
    let watchlist_repair_rules = if is_watchlist {
        format!(
            "\n- signal DOIT rester dans {} (proposition NON detenue : pas de PRU/PV, pas de renforcer/alleger).\n- {}\n- {}",
            frame.signal_enum, frame.verdict_coherence_rule, frame.action_rule_line
        )
    } else {
        String::new()
    };

    format!(
        r#"Repare cette recommandation pour {ticker}.

MEMOIRE LIGNE = accountability de nos analyses precedentes. TECHNIQUE = etat marche actuel (OHLC 250j). Utilise les deux pour corriger sans inventer.

PROBLEMES A CORRIGER: {issues}

{section_position}
{section_market}
{section_news}
{section_memory}

{section_calibration}

{section_technical}

CONTEXTE PORTEFEUILLE:
- Valeur totale: {total_value:.0}€
- Liquidites: {cash_display}
- Plus/moins-value: {total_gain:+.0}€
{guidelines_section}
RECOMMANDATION PRECEDENTE (a ameliorer):
{rec_to_fix}

Regles:
- Corrige les champs identifies comme defaillants
- Garde les champs corrects de la recommandation precedente
- Utilise les donnees fournies (pas de recherche web)
- {target_weight_rule_line}
{strategy_rules}{watchlist_repair_rules}{calibration_instruction}

JSON valide uniquement, cle "recommendation"."#,
        ticker = ticker,
        issues = issues,
        target_weight_rule_line = TARGET_WEIGHT_PCT_SCHEMA_LINE,
        strategy_rules = crate::strategy_context::line_strategy_rules(),
        watchlist_repair_rules = watchlist_repair_rules,
        section_position = section_position,
        section_market = section_market,
        section_news = section_news,
        section_memory = section_memory,
        section_calibration = section_calibration,
        section_technical = section_technical,
        rec_to_fix = rec_to_fix,
        total_value = portfolio.get("valeur_totale").and_then(|v| v.as_f64()).unwrap_or(0.0),
        total_gain = portfolio.get("plus_value_totale").and_then(|v| v.as_f64()).unwrap_or(0.0),
        cash_display = render_cash_for_prompt(&portfolio),
        calibration_instruction = calibration_instruction,
    )
}

/// Market section for repair — no web search instructions.
fn build_market_section_no_web(market: Option<&Value>) -> String {
    let m = match market {
        Some(v) if v.is_object() => v,
        _ => return "DONNEES DE MARCHE: aucune".to_string(),
    };
    let mut lines = vec!["DONNEES DE MARCHE:".to_string()];

    if let Some(line) = market_price_line(m, "Prix") {
        lines.push(line);
    }
    let note = build_price_currency_note(Some(m));
    if !note.is_empty() {
        lines.push(format!("- {note}"));
    }
    if let Some(p) = m.get("pe_ratio").and_then(|v| v.as_f64()) { lines.push(format!("- PER: {p:.1}")); }
    if let Some(r) = m.get("revenue_growth").and_then(|v| v.as_f64()) { lines.push(format!("- Croissance CA: {r:+.1}%")); }
    if let Some(mg) = m.get("profit_margin").and_then(|v| v.as_f64()) { lines.push(format!("- Marge: {mg:.1}%")); }
    if let Some(d) = m.get("debt_to_equity").and_then(|v| v.as_f64()) { lines.push(format!("- Dette/Equity: {d:.2}")); }
    if let Some(dy) = m.get("dividend_yield").and_then(|v| v.as_f64()) { lines.push(format!("- Rendement dividende: {dy:.1}%")); }

    if lines.len() == 1 { lines.push("- Aucune donnee disponible".to_string()); }
    lines.join("\n")
}

// ── MCP-aware prompt suffix ──────────────────────────────────────

/// When MCP tools are available, returns instructions for Codex to self-validate.
pub(crate) fn mcp_validation_suffix(run_state: &Value) -> String {
    let run_id = run_state.get("run_id").and_then(|v| v.as_str()).unwrap_or("");
    if run_id.is_empty() {
        return String::new();
    }
    format!(
        r#"
OUTILS MCP DISPONIBLES — appelle-les dans cet ordre apres ton analyse:

1. `validate_recommendation(run_id="{run_id}", recommendation={{...}})` — OBLIGATOIRE
   Valide ta recommandation. Si ok=false, corrige les issues et re-appelle jusqu'a ok=true.

2. `persist_deep_news(ticker, isin, url, title, summary, quality_score, relevance, staleness)`
   Pour chaque article que tu as lu en profondeur (pas ceux deja en cache),
   persiste le resume pour que les prochains runs le reutilisent sans relire.

3. `ban_deep_news(ticker, isin, url, reason)`
   Si un article est du bruit (non pertinent, pub, contenu generique), banne-le.
   Raisons: "noise", "not_relevant", "stale", "duplicate", "advertising".
   Les articles bannis seront filtres dans les prochains runs.

4. `persist_shared_insights(ticker, isin, insights={{analyse_technique, risques, catalyseurs, ...}})`
   Persiste tes analyses generiques pour enrichir les prochains runs d'autres investisseurs.

5. `persist_extracted_fundamentals(ticker, isin, fundamentals={{pe_ratio, profit_margin, ...}})`
   Si tu as trouve des fondamentaux manquants via recherche web, persiste-les."#,
        run_id = run_id,
    )
}

// ── Helpers ──────────────────────────────────────────────────────

pub(crate) fn has_missing_market_fundamentals(market: Option<&Value>) -> bool {
    let m = match market {
        Some(v) if v.is_object() => v,
        _ => return true,
    };
    m.get("pe_ratio").and_then(|v| v.as_f64()).is_none()
        || m.get("revenue_growth").and_then(|v| v.as_f64()).is_none()
        || m.get("profit_margin").and_then(|v| v.as_f64()).is_none()
        || m.get("debt_to_equity").and_then(|v| v.as_f64()).is_none()
}

fn as_text(v: Option<&Value>) -> String {
    v.and_then(|v| v.as_str()).unwrap_or_default().to_string()
}

/// Byte offsets where a sentence of `s` ends (its punctuation followed by a
/// space or the end; « 12.5 » is not an end).
fn sentence_ends(s: &str) -> impl Iterator<Item = usize> + '_ {
    s.char_indices().filter_map(|(i, c)| {
        let end = i + c.len_utf8();
        (matches!(c, '.' | '!' | '?' | '…') && s[end..].chars().next().is_none_or(char::is_whitespace)).then_some(end)
    })
}

/// `s` in at most `max` characters: whole sentences when at least a third of
/// the room is used, else whole words and an ellipsis.
pub(crate) fn cut_at_sentence(s: &str, max: usize) -> String {
    let s = s.trim();
    let Some((limit, _)) = s.char_indices().nth(max) else {
        return s.to_string();
    };
    if let Some(end) = sentence_ends(s).take_while(|end| *end <= limit).last() {
        if s[..end].chars().count() * 3 >= max {
            return s[..end].to_string();
        }
    }
    let head = &s[..limit];
    let words = if s[limit..].starts_with(char::is_whitespace) {
        head
    } else {
        head.rfind(char::is_whitespace).map_or(head, |space| &head[..space])
    };
    format!("{}…", words.trim_end_matches(|c: char| c.is_whitespace() || ",;:".contains(c)))
}

/// The last sentence of `s`.
pub(crate) fn last_sentence(s: &str) -> &str {
    let s = s.trim();
    let start = sentence_ends(s).take_while(|end| *end < s.len()).last().unwrap_or(0);
    s[start..].trim()
}

/// `s` cut at `max` characters, with an ellipsis when something was cut.
pub(crate) fn truncate_chars(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", s[..end].trim_end()),
        None => s.to_string(),
    }
}

// ── Universal CSV parsing prompt ────────────────────────────────

pub(crate) fn build_universal_csv_parsing_prompt(
    headers: &[String],
    sample_rows: &[Vec<String>],
    delimiter: char,
    row_count: usize,
) -> String {
    let header_line = headers
        .iter()
        .enumerate()
        .map(|(i, h)| format!("[{i}] {h}"))
        .collect::<Vec<_>>()
        .join("  ");
    let sample_lines: Vec<String> = sample_rows
        .iter()
        .take(5)
        .map(|row| row.join(" | "))
        .collect();
    let delim_display = match delimiter {
        '\t' => "TAB".to_string(),
        c => format!("'{c}'"),
    };
    let delim_json = match delimiter {
        '\t' => "\\t".to_string(),
        c => c.to_string(),
    };

    format!(
        r#"You are analyzing a CSV file from a stock brokerage or portfolio tracker.
Delimiter: {delim_display}. Total data rows: {row_count}.

HEADERS (with column index):
{header_line}

SAMPLE DATA (first {sample_count} rows):
{samples}

YOUR TASK: Produce a JSON spec describing how to parse this CSV. Determine whether it is:
1. A TRANSACTION HISTORY (buy/sell trades over time) — look for date, action/type, price per share
2. A POSITION SNAPSHOT (current holdings) — look for quantity, current price, market value

COLUMN FIELDS (set to null if absent in this CSV):
For TRANSACTION HISTORY: ticker, isin, name, date, action, quantity, price, amount, currency, fees, fx_rate
For POSITION SNAPSHOT: ticker, isin, name, quantity, current_price, market_value, cost_basis, pnl, account

Each column entry is either null (absent) or {{"index": <col_number>}} with an optional "parse_pattern" regex.

PARSE_PATTERN: If a cell value contains non-numeric characters (currency codes, symbols, spaces in numbers), provide a regex with capture group 1 that extracts the numeric part. Examples:
- "USD 235.56" → parse_pattern: "^[A-Z]{{3}}\\s*([\\d.,]+)$"
- "1 234,56 €" → parse_pattern: "([\\d\\s.,]+)"
- "$1,234.56" → parse_pattern: "[\\$€£]?\\s*([\\d.,]+)"
- "2021-01-29T14:10:34.893Z" → parse_pattern: "^(\\d{{4}}-\\d{{2}}-\\d{{2}})"
If cells are already clean numbers, omit parse_pattern.

NUMBER_FORMAT: Examine the decimal separators in sample data:
- "english": dot is decimal (1,234.56)
- "french": comma is decimal (1 234,56)

ACTION_MAP: For transaction history, map the raw action values you see in sample data to BUY/SELL.
Example: {{"BUY": ["BUY", "Market buy", "Limit buy"], "SELL": ["SELL", "Market sell"]}}

INFER_ACTION_FROM_QUANTITY_SIGN: Set true if there is NO action column and quantity sign indicates direction (positive=BUY, negative=SELL). This is common for DEGIRO.

KNOWN BROKER PATTERNS (for reference only — analyze the actual data):
- Revolut: Date,Ticker,Type,Quantity,Price per share,Total Amount,Currency,FX Rate (english numbers, "USD 235.56" amounts)
- Trading 212: Action,Time,ISIN,Ticker,Name,No. of shares,Price / share,Currency,Exchange rate,Total (english)
- DEGIRO: Date,Time,Product,ISIN,Reference Exchange,Quantity,Price,Local value,Value,Exchange rate,Transaction costs,Total (no action column, infer from qty sign)
- IBKR: TradeDate,Symbol,Description,Buy/Sell,Quantity,T. Price,Proceeds,Comm/Fee,Currency (english)
- Boursorama: Nom,Code ISIN,Quantite,Cours,Valorisation,+/- Value,PRU (french numbers, semicolons)

Return ONLY valid JSON — no explanation, no markdown fences:
{{
  "format_type": "transaction_history" or "position_snapshot",
  "delimiter": "{delim_json}",
  "header_row_index": 0,
  "skip_rows_before_header": 0,
  "number_format": "english" or "french",
  "columns": {{
    "ticker": {{"index": N}} or null,
    "isin": {{"index": N}} or null,
    "name": {{"index": N}} or null,
    "quantity": {{"index": N, "parse_pattern": "..."}} or null,
    "price": {{"index": N, "parse_pattern": "..."}} or null,
    "amount": {{"index": N, "parse_pattern": "..."}} or null,
    "date": {{"index": N, "parse_pattern": "..."}} or null,
    "action": {{"index": N}} or null,
    "currency": {{"index": N}} or null,
    "fees": {{"index": N, "parse_pattern": "..."}} or null,
    "fx_rate": {{"index": N, "parse_pattern": "..."}} or null,
    "current_price": {{"index": N, "parse_pattern": "..."}} or null,
    "market_value": {{"index": N, "parse_pattern": "..."}} or null,
    "cost_basis": {{"index": N, "parse_pattern": "..."}} or null,
    "pnl": {{"index": N, "parse_pattern": "..."}} or null,
    "account": {{"index": N}} or null
  }},
  "action_map": {{"BUY": [...], "SELL": [...]}} or null,
  "infer_action_from_quantity_sign": false,
  "confidence": "high" or "medium" or "low"
}}"#,
        sample_count = sample_lines.len(),
        samples = sample_lines.join("\n"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// Write a mock report history artifact to a temp dir.
    fn write_history_artifact(dir: &std::path::Path, filename: &str, account: &str, synthese: &str) {
        let artifact = json!({
            "run_id": filename.trim_end_matches(".json"),
            "account": account,
            "payload": {
                "synthese_marche": synthese
            }
        });
        fs::write(
            dir.join(filename),
            serde_json::to_string(&artifact).unwrap(),
        ).unwrap();
    }

    fn with_history_dir<F: FnOnce(&std::path::Path)>(f: F) {
        // Serialize env-var mutation across all tests in this module.
        let _guard = crate::helpers::test_env_lock();
        let dir = std::env::temp_dir().join(format!(
            "alfred-history-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis()
        ));
        fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ALFRED_REPORT_HISTORY_DIR", dir.as_os_str());
        f(&dir);
        std::env::remove_var("ALFRED_REPORT_HISTORY_DIR");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_position_section_states_the_row_figures_and_says_what_is_unknown() {
        let known = build_position_section(Some(&json!({
            "nom": "Acme", "isin": "X", "quantite": 2.5, "prix_revient": 80.0, "valeur_actuelle": 250.0,
            "plus_moins_value": 50.0, "plus_moins_value_pct": 25.0,
        })), false);
        for line in ["Quantite: 2.5 titres", "Prix de revient: 80.00€", "Valeur actuelle: 250€", "Plus/moins-value: +50€ (+25.0%)"] {
            assert!(known.contains(line), "{line}\n{known}");
        }
        let unknown = build_position_section(Some(&json!({
            "nom": "Acme", "isin": "X", "quantite": null, "prix_revient": null, "valeur_actuelle": 250.0,
        })), false);
        for line in ["Quantite: inconnu", "Prix de revient: inconnu", "Plus/moins-value: inconnu"] {
            assert!(unknown.contains(line), "{line}\n{unknown}");
        }
    }

    #[test]
    fn texts_are_cut_where_they_can_be_read() {
        let s = "La marge recule. Le carnet vaut 12.5 milliards et il reste solide.";
        assert_eq!(cut_at_sentence(s, 200), s);
        assert_eq!(cut_at_sentence(s, 40), "La marge recule.");
        assert_eq!(cut_at_sentence(s, 16), "La marge recule.");
        // A first sentence too short for the room: whole words instead.
        assert_eq!(cut_at_sentence("Oui. Le titre progresse, encore et toujours sans aucune pause", 30), "Oui. Le titre progresse…");
        assert_eq!(cut_at_sentence("é".repeat(50).as_str(), 10), format!("{}…", "é".repeat(10)));
        assert_eq!(last_sentence(s), "Le carnet vaut 12.5 milliards et il reste solide.");
        assert_eq!(last_sentence("Une seule phrase"), "Une seule phrase");
    }

    #[test]
    fn load_previous_syntheses_filters_by_account() {
        with_history_dir(|dir| {
            // 2 PEA entries, 1 CTO entry
            write_history_artifact(dir, "20260401_run1.json", "PEA", "Synthese PEA premier");
            write_history_artifact(dir, "20260402_run2.json", "PEA", "Synthese PEA second");
            write_history_artifact(dir, "20260403_run3.json", "CTO", "Synthese CTO");

            let result = load_previous_syntheses(2, "PEA", "");
            assert_eq!(result.len(), 2, "should return 2 PEA entries");
            for (_, synthese) in &result {
                assert!(synthese.contains("PEA"), "synthese should be from PEA account");
            }

            // The prompt carries the latest one; a retried run never reads its own.
            let newest = build_previous_syntheses_section(&json!({ "account": "PEA", "run_id": "other" }));
            assert!(newest.contains("[2026-04-02] Synthese PEA second") && !newest.contains("premier"), "{newest}");
            let without_own = load_previous_syntheses(2, "PEA", "20260402_run2");
            assert_eq!(without_own.len(), 1);
            assert_eq!(without_own[0].1, "Synthese PEA premier");
        });
    }

    #[test]
    fn load_previous_syntheses_empty_account_returns_most_recent() {
        with_history_dir(|dir| {
            write_history_artifact(dir, "20260401_run1.json", "PEA", "PEA synthese");
            write_history_artifact(dir, "20260402_run2.json", "CTO", "CTO synthese");
            write_history_artifact(dir, "20260403_run3.json", "PEA", "PEA synthese 2");

            let result = load_previous_syntheses(2, "", "");
            assert_eq!(result.len(), 2, "empty account filter should return 2 most recent");
            // Dates are sorted descending (most recent first)
            assert!(result[0].0 >= result[1].0, "should be sorted most-recent-first");
        });
    }

    #[test]
    fn load_previous_syntheses_unknown_account_returns_empty() {
        with_history_dir(|dir| {
            write_history_artifact(dir, "20260401_run1.json", "PEA", "PEA synthese");

            let result = load_previous_syntheses(2, "UNKNOWN", "");
            assert!(result.is_empty(), "unknown account should return empty");
        });
    }

    #[test]
    fn load_previous_syntheses_nonexistent_dir_returns_empty() {
        let _guard = crate::helpers::test_env_lock();
        std::env::set_var("ALFRED_REPORT_HISTORY_DIR", "/tmp/nonexistent-dir-alfred-test-xyz");
        let result = load_previous_syntheses(2, "PEA", "");
        std::env::remove_var("ALFRED_REPORT_HISTORY_DIR");
        assert!(result.is_empty(), "nonexistent dir should return empty");
    }

    // ── TECHNIQUE section rendering ─────────────────────────────────────

    fn full_technical_snapshot() -> Value {
        json!({
            "as_of": "2026-05-15",
            "source": "alphavantage:daily",
            "samples": 250,
            "quality": "fresh",
            "indicators": {
                "sma_20": 142.3,
                "sma_50": 138.7,
                "sma_200": 130.1,
                "rsi_14": 58.2,
                "macd": {"line": 1.42, "signal": 0.98, "hist": 0.44},
                "atr_14": 3.21,
                "high_52w": 152.0,
                "low_52w": 110.5,
                "current_vs_sma_200_pct": 9.5,
                "current_vs_high_52w_pct": -6.4,
                "trend_signal": "up"
            }
        })
    }

    #[test]
    fn build_technical_section_full_renders_all_lines() {
        let snap = full_technical_snapshot();
        let s = build_technical_section(Some(&snap));
        assert!(s.starts_with("TECHNIQUE (au 2026-05-15, source alphavantage:daily, samples 250) :"));
        assert!(s.contains("Prix vs SMA200 : +9.5%"), "should render SMA200 delta:\n{s}");
        assert!(s.contains("uptrend confirme"), "should render trend interpretation:\n{s}");
        assert!(s.contains("RSI(14) : 58 — neutre"), "should render RSI with interpretation:\n{s}");
        assert!(s.contains("MACD : 1.42 / signal 0.98 / hist +0.44 — momentum haussier"),
            "should render MACD trio:\n{s}");
        assert!(s.contains("ATR(14) : 3.21"), "should render ATR:\n{s}");
        assert!(s.contains("52w : haut 152.00"), "should render 52w high:\n{s}");
        assert!(s.contains("bas 110.50"), "should render 52w low:\n{s}");
    }

    #[test]
    fn build_technical_section_missing_macd_renders_without_panic() {
        let mut snap = full_technical_snapshot();
        // Drop MACD entirely
        snap["indicators"].as_object_mut().unwrap().remove("macd");
        let s = build_technical_section(Some(&snap));
        // Other indicators still present
        assert!(s.contains("RSI(14)"), "RSI still renders:\n{s}");
        assert!(s.contains("ATR(14)"), "ATR still renders:\n{s}");
        // MACD line absent
        assert!(!s.contains("MACD :"), "MACD line should be omitted:\n{s}");
    }

    #[test]
    fn build_technical_section_none_renders_fallback() {
        let s = build_technical_section(None);
        assert_eq!(s, "TECHNIQUE : non disponible (provider sans data pour ce ticker)");
    }

    #[test]
    fn build_technical_section_empty_object_renders_fallback() {
        let v = json!({});
        let s = build_technical_section(Some(&v));
        assert_eq!(s, "TECHNIQUE : non disponible (provider sans data pour ce ticker)");
    }

    #[test]
    fn build_technical_section_no_indicators_renders_fallback() {
        // Envelope present but `indicators` is missing → still treated as
        // unavailable, no half-rendered header.
        let v = json!({
            "as_of": "2026-05-15",
            "source": "alphavantage:daily",
            "samples": 250
        });
        let s = build_technical_section(Some(&v));
        assert_eq!(s, "TECHNIQUE : non disponible (provider sans data pour ce ticker)");
    }

    #[test]
    fn build_technical_section_rsi_extremes_interpret_correctly() {
        let mut snap = full_technical_snapshot();
        snap["indicators"]["rsi_14"] = json!(22.0);
        let s_oversold = build_technical_section(Some(&snap));
        assert!(s_oversold.contains("survente"), "RSI<30 → survente:\n{s_oversold}");

        snap["indicators"]["rsi_14"] = json!(78.0);
        let s_overbought = build_technical_section(Some(&snap));
        assert!(s_overbought.contains("surachat"), "RSI>70 → surachat:\n{s_overbought}");
    }

    #[test]
    fn build_technical_section_trend_sideways_renders_lateral() {
        let mut snap = full_technical_snapshot();
        snap["indicators"]["trend_signal"] = json!("sideways");
        let s = build_technical_section(Some(&snap));
        assert!(s.contains("laterale"), "sideways trend → 'laterale':\n{s}");
    }

    // ── Watchlist Curation v2 (D1): dedicated entry-verdict frame ──────

    fn watchlist_line_context() -> Value {
        json!({
            "ticker": "ASML",
            "row": {"nom": "ASML Holding", "ticker": "ASML"},
            "type": "watchlist",
            "market": {"price": 620.0, "pe_ratio": 30.0},
            "news": {"items": []},
            "line_memory": {},
        })
    }

    #[test]
    fn watchlist_line_prompt_uses_entry_verdict_vocabulary() {
        let run_state = run_state_with_cash(5000.0, true);
        let ctx = watchlist_line_context();
        let prompt = build_line_analysis_prompt(&ctx, &run_state, None, None);

        // New verdict enum present, held vocabulary absent from the signal line.
        assert!(prompt.contains("ENTRER|ACHAT_SUR_REPLI|SURVEILLER|ECARTER"),
            "watchlist signal enum missing:\n{prompt}");
        assert!(prompt.contains("\"verdict_validation\": \"valide|a_surveiller|ecartee\""),
            "verdict_validation schema field missing:\n{prompt}");
        // Reframing intro present.
        assert!(prompt.contains("VALIDES une proposition"),
            "watchlist validation framing missing:\n{prompt}");
        // Held-position framing dropped: no PRU/PV, no held signal enum.
        assert!(!prompt.contains("ACHAT_FORT|ACHAT|RENFORCEMENT|CONSERVER|ALLEGEMENT|VENTE|SURVEILLANCE"),
            "held signal enum must NOT appear on a watchlist line:\n{prompt}");
        assert!(prompt.contains("NON DETENU"),
            "watchlist position section must say NON DETENU:\n{prompt}");
        assert!(!prompt.contains("Prix de revient"),
            "watchlist line must not render a PRU:\n{prompt}");
    }

    #[test]
    fn held_line_prompt_keeps_legacy_vocabulary_unchanged() {
        // The held-position frame must be byte-stable — no verdict_validation,
        // no watchlist framing leaking into a normal position.
        let run_state = run_state_with_cash(5000.0, true);
        let ctx = line_context_minimal();
        let prompt = build_line_analysis_prompt(&ctx, &run_state, None, None);
        assert!(prompt.contains("ACHAT_FORT|ACHAT|RENFORCEMENT|CONSERVER|ALLEGEMENT|VENTE|SURVEILLANCE"),
            "held signal enum must remain on a position line:\n{prompt}");
        assert!(!prompt.contains("verdict_validation"),
            "held line must NOT carry verdict_validation:\n{prompt}");
        assert!(!prompt.contains("VALIDES une proposition"),
            "held line must NOT carry watchlist framing:\n{prompt}");
        assert!(!prompt.contains("ENTRER|ACHAT_SUR_REPLI"),
            "held line must NOT carry the watchlist enum:\n{prompt}");
    }

    #[test]
    fn watchlist_verdict_schema_parity_across_line_builders() {
        // BINDING parity contract: the watchlist verdict frame must render
        // identically across codex (build_line_analysis_prompt), native
        // (build_native_line_prompt), and repair (build_repair_prompt). We
        // assert the verdict enum + the validation field appear in all three.
        let run_state = run_state_with_cash(5000.0, true);
        let ctx = watchlist_line_context();

        let codex = build_line_analysis_prompt(&ctx, &run_state, None, None);
        let validation = json!({
            "validation_issues": ["synthese_too_short"],
            "recommendation_to_fix": {"ticker": "ASML", "signal": "SURVEILLER", "type": "watchlist"}
        });
        let repair = build_repair_prompt(&ctx, &run_state, None, &validation, None);

        let native_line_data = json!({
            "position": ctx["row"],
            "market_data": ctx["market"],
            "news": ctx["news"],
            "shared_insights": Value::Null,
            "line_memory": {},
            "quality": {},
            "technical_snapshot": Value::Null,
        });
        let native = crate::native_mcp_analysis::build_native_line_prompt(
            "test-run", "ASML", "ASML Holding", "watchlist", &native_line_data,
        );

        for (name, p) in [("codex", &codex), ("native", &native), ("repair", &repair)] {
            assert!(p.contains("ENTRER") && p.contains("ACHAT_SUR_REPLI")
                && p.contains("SURVEILLER") && p.contains("ECARTER"),
                "{name} watchlist prompt missing the verdict vocabulary:\n{p}");
            assert!(p.contains("valide") && p.contains("a_surveiller") && p.contains("ecartee"),
                "{name} watchlist prompt missing verdict_validation values:\n{p}");
        }
        // None of the three may carry the held enum on a watchlist line.
        for (name, p) in [("codex", &codex), ("native", &native), ("repair", &repair)] {
            assert!(!p.contains("ACHAT_FORT|ACHAT|RENFORCEMENT|CONSERVER|ALLEGEMENT|VENTE|SURVEILLANCE"),
                "{name} watchlist prompt must not carry the held enum:\n{p}");
        }
    }

    #[test]
    fn watchlist_topup_prompt_requests_gap_and_excludes_kept() {
        // D3: build_watchlist_prompt asks for exactly `topup_count` tickers and
        // lists the kept tickers as "do not re-propose". D4: feedback injected.
        let positions = vec![json!({"ticker": "MC", "nom": "LVMH", "isin": "FR0000121014"})];
        let portfolio = json!({"valeur_totale": 100000.0, "liquidites": 5000.0, "liquidites_known": true});
        let kept = vec!["ASML".to_string(), "SAP".to_string()];
        let prompt = build_watchlist_prompt(&WatchlistPromptArgs {
            positions: &positions,
            portfolio: &portfolio,
            guidelines: "",
            account: "PEA",
            topup_count: 3,
            kept_tickers: &kept,
            account_feedback: "ce compte est ETF/fonds, pas de stock-picking",
        });
        assert!(prompt.contains("Suggere exactement 3 ticker"),
            "top-up count must be the gap (3):\n{prompt}");
        assert!(prompt.contains("DEJA EN WATCHLIST (ne PAS reproposer): ASML, SAP"),
            "kept tickers must be listed as excluded:\n{prompt}");
        assert!(prompt.contains("DIRECTIVES WATCHLIST (compte): ce compte est ETF/fonds"),
            "account feedback must be injected:\n{prompt}");
        assert!(prompt.contains("ETF/fonds"),
            "feedback must bias toward ETF/fonds:\n{prompt}");
    }

    #[test]
    fn watchlist_prompt_without_feedback_or_kept_is_clean() {
        let positions = vec![json!({"ticker": "MC", "nom": "LVMH"})];
        let portfolio = json!({"valeur_totale": 100000.0, "liquidites_known": false});
        let prompt = build_watchlist_prompt(&WatchlistPromptArgs {
            positions: &positions,
            portfolio: &portfolio,
            guidelines: "",
            account: "PEA",
            topup_count: 5,
            kept_tickers: &[],
            account_feedback: "",
        });
        assert!(prompt.contains("Suggere exactement 5 ticker"));
        assert!(!prompt.contains("DEJA EN WATCHLIST"),
            "no kept section when kept is empty:\n{prompt}");
        assert!(!prompt.contains("DIRECTIVES WATCHLIST (compte)"),
            "no feedback section when feedback is empty:\n{prompt}");
    }

    #[test]
    fn technical_snapshot_serde_roundtrip() {
        use crate::models::TechnicalSnapshot;
        let snap = full_technical_snapshot();
        let typed: TechnicalSnapshot = serde_json::from_value(snap.clone())
            .expect("full snapshot should deserialize");
        assert_eq!(typed.as_of.as_deref(), Some("2026-05-15"));
        assert_eq!(typed.source.as_deref(), Some("alphavantage:daily"));
        assert_eq!(typed.samples, Some(250));
        assert_eq!(typed.quality.as_deref(), Some("fresh"));
        assert_eq!(typed.indicators.sma_200, Some(130.1));
        assert_eq!(typed.indicators.rsi_14, Some(58.2));
        assert_eq!(typed.indicators.trend_signal.as_deref(), Some("up"));
        let macd = typed.indicators.macd.as_ref().expect("macd present");
        assert_eq!(macd.hist, Some(0.44));
        // Roundtrip back to JSON — must be lossless on the known fields.
        let back = serde_json::to_value(&typed).expect("serialize");
        assert_eq!(back["as_of"], json!("2026-05-15"));
        assert_eq!(back["indicators"]["sma_200"], json!(130.1));
    }

    #[test]
    fn technical_snapshot_serde_partial_fields() {
        use crate::models::TechnicalSnapshot;
        // Realistic degraded payload — only SMA200 + RSI present
        let partial = json!({
            "as_of": "2026-05-14",
            "source": "yahoo:chart",
            "samples": 90,
            "quality": "degraded",
            "indicators": { "sma_200": 50.0, "rsi_14": 42.0 }
        });
        let typed: TechnicalSnapshot = serde_json::from_value(partial)
            .expect("partial snapshot should deserialize");
        assert_eq!(typed.indicators.sma_200, Some(50.0));
        assert_eq!(typed.indicators.macd.as_ref().and_then(|m| m.hist), None);
        assert_eq!(typed.indicators.sma_20, None);
    }

    // ── Parity test — all 4 builders inject the same TECHNIQUE section ──
    //
    // BINDING contract from docs/llm-mode-parity-contract.md : codex MCP /
    // native (build_native_line_prompt) / repair
    // must render TECHNIQUE identically for the same line_data. This test
    // calls all 4 builders with a fixed snapshot and asserts every line of
    // build_technical_section(snap) appears verbatim in each prompt.

    #[test]
    fn technique_section_parity_across_four_builders() {
        let snap = full_technical_snapshot();
        let expected = build_technical_section(Some(&snap));
        assert!(!expected.is_empty());

        let line_context = json!({
            "ticker": "AAPL",
            "row": {"nom": "Apple", "ticker": "AAPL", "quantite": 10},
            "type": "position",
            "market": {"price": 150.0, "pe_ratio": 25.0, "source": "alphavantage"},
            "news": {"items": []},
            "shared_insights": null,
            "line_memory": {},
            "sector_cot": null,
            "activity": null,
            "technical_snapshot": snap.clone(),
        });
        let run_state = json!({
            "portfolio": {"valeur_totale": 100000.0, "liquidites": 5000.0, "plus_value_totale": 1000.0},
            "run_id": "test-run-123",
            "account": "PEA"
        });

        // 1. build_line_analysis_prompt (codex MCP)
        let p_codex = build_line_analysis_prompt(&line_context, &run_state, None, None);
        // 2. build_repair_prompt
        let validation_context = json!({
            "validation_issues": ["synthese_too_short"],
            "recommendation_to_fix": {"ticker": "AAPL", "signal": "ACHAT"}
        });
        let p_repair = build_repair_prompt(&line_context, &run_state, None, &validation_context, None);

        // Every non-empty line of the expected TECHNIQUE section must appear
        // verbatim in each prompt. This is a stricter contract than substring
        // because it catches accidental reordering.
        for line in expected.lines() {
            if line.trim().is_empty() { continue; }
            assert!(
                p_codex.contains(line),
                "codex prompt missing TECHNIQUE line: {line:?}\n--- prompt ---\n{p_codex}"
            );
            assert!(
                p_repair.contains(line),
                "repair prompt missing TECHNIQUE line: {line:?}\n--- prompt ---\n{p_repair}"
            );
        }

        // 3 + 4. native goes through build_native_line_prompt.
        // It receives a different envelope shape (line_data flattened by
        // tool_get_line_data) — `market_data` instead of `market`, but
        // `technical_snapshot` keeps the same key. Build that envelope here.
        let native_line_data = json!({
            "position": line_context["row"],
            "market_data": line_context["market"],
            "news": line_context["news"],
            "shared_insights": line_context["shared_insights"],
            "line_memory": line_context["line_memory"],
            "quality": json!({}),
            "sector_cot": Value::Null,
            "activity": [],
            "technical_snapshot": snap.clone(),
        });
        let p_native = crate::native_mcp_analysis::build_native_line_prompt(
            "test-run-123", "AAPL", "Apple", "position", &native_line_data,
        );
        for line in expected.lines() {
            if line.trim().is_empty() { continue; }
            assert!(
                p_native.contains(line),
                "native prompt missing TECHNIQUE line: {line:?}\n--- prompt ---\n{p_native}"
            );
        }
    }

    // ── P1-59: conviction calibration section ──────────────────

    use crate::signal_accuracy::{
        ConvictionBreakdown, ConvictionStats, SignalAccuracyStats,
    };

    fn calibration_fixture(
        total: usize,
        forte: (usize, usize),
        moderee: (usize, usize),
        faible: (usize, usize),
    ) -> SignalAccuracyStats {
        let tier = |c: usize, i: usize| ConvictionStats { correct: c, incorrect: i, n: c + i };
        SignalAccuracyStats {
            total_signals: total,
            correct: forte.0 + moderee.0 + faible.0,
            incorrect: forte.1 + moderee.1 + faible.1,
            best_pick: None,
            worst_pick: None,
            by_conviction: ConvictionBreakdown {
                forte: tier(forte.0, forte.1),
                moderee: tier(moderee.0, moderee.1),
                faible: tier(faible.0, faible.1),
            },
        }
    }

    #[test]
    fn build_conviction_calibration_section_renders_fr_block() {
        // 20 forte (14 correct), 12 moderee (5 correct), 8 faible (2 correct)
        let stats = calibration_fixture(40, (14, 6), (5, 7), (2, 6));
        let block = build_conviction_calibration_section(&stats);
        assert!(block.starts_with("CALIBRATION CONVICTION (ton historique):"));
        // 14/20 = 70 %, 5/12 ≈ 42 %, 2/8 = 25 %
        assert!(block.contains("- forte: 14/20 correctes (70 %)"));
        assert!(block.contains("- moderee: 5/12 correctes (42 %)"));
        assert!(block.contains("- faible: 2/8 correctes (25 %)"));
        // FR-tutoiement closing guidance
        assert!(block.contains("Si une tier est durablement <50 %"));
        assert!(block.contains(">70 %"));
    }

    #[test]
    fn build_conviction_calibration_section_hidden_under_5_signals() {
        // Cold-start cutoff mirrors the home retrospective UI gate.
        let stats = calibration_fixture(3, (2, 0), (1, 0), (0, 0));
        assert_eq!(build_conviction_calibration_section(&stats), "");
    }

    #[test]
    fn build_conviction_calibration_section_skips_empty_tiers() {
        // total=10 (>=5 so block renders), but only `forte` has any
        // signals. We must NOT render "moderee: 0/0 correctes (0 %)".
        let stats = calibration_fixture(10, (7, 3), (0, 0), (0, 0));
        let block = build_conviction_calibration_section(&stats);
        assert!(block.contains("- forte: 7/10 correctes (70 %)"));
        assert!(!block.contains("moderee"), "empty moderee tier must not render: {block}");
        assert!(!block.contains("faible"), "empty faible tier must not render: {block}");
        // Closing guidance still rendered (block is non-empty).
        assert!(block.contains("durablement <50 %"));
    }

    #[test]
    fn build_conviction_calibration_section_only_invalid_convictions_renders_nothing() {
        // total >= 5 but no entries carried a valid tier — defensive.
        let stats = calibration_fixture(8, (0, 0), (0, 0), (0, 0));
        assert_eq!(
            build_conviction_calibration_section(&stats),
            "",
            "no tiered conviction data => render nothing"
        );
    }

    #[test]
    fn prompt_includes_calibration_block_when_stats_available() {
        // Confirms the calibration block is wired into
        // build_native_line_prompt through the line_data envelope.
        let calibration_envelope = json!({
            "total_signals": 10,
            "correct": 7,
            "incorrect": 3,
            "accuracy_pct": 70.0,
            "best_pick": null,
            "worst_pick": null,
            "by_conviction": {
                "forte": {"correct": 5, "incorrect": 1, "n": 6},
                "moderee": {"correct": 2, "incorrect": 1, "n": 3},
                "faible": {"correct": 0, "incorrect": 1, "n": 1},
            }
        });
        let line_data = json!({
            "position": {"nom": "Apple", "ticker": "AAPL", "quantite": 10},
            "market_data": {"prix_actuel": 150.0},
            "news": [],
            "shared_insights": {},
            "line_memory": {},
            "quality": {},
            "technical_snapshot": null,
            "calibration_stats": calibration_envelope,
        });
        let prompt = crate::native_mcp_analysis::build_native_line_prompt(
            "run_test", "AAPL", "Apple", "position", &line_data,
        );
        assert!(
            prompt.contains("CALIBRATION CONVICTION (ton historique):"),
            "prompt must include the calibration header.\n--- prompt ---\n{prompt}"
        );
        assert!(
            prompt.contains("- forte: 5/6 correctes (83 %)"),
            "prompt must include forte tier line.\n--- prompt ---\n{prompt}"
        );
        assert!(
            prompt.contains("- moderee: 2/3 correctes (67 %)"),
            "prompt must include moderee tier line.\n--- prompt ---\n{prompt}"
        );
        assert!(
            prompt.contains("- faible: 0/1 correctes (0 %)"),
            "prompt must include faible tier line.\n--- prompt ---\n{prompt}"
        );
        // Instruction line wired into === INSTRUCTIONS ===
        assert!(
            prompt.contains("Considere la section CALIBRATION CONVICTION"),
            "INSTRUCTIONS block must reference the calibration section.\n--- prompt ---\n{prompt}"
        );
    }

    #[test]
    fn prompt_omits_calibration_block_when_stats_absent() {
        // Legacy callers / tests without calibration_stats: builder must
        // not inject any calibration content.
        let line_data = json!({
            "position": {"nom": "Apple", "ticker": "AAPL"},
            "market_data": {},
            "news": [],
            "shared_insights": {},
            "line_memory": {},
            "quality": {},
            "technical_snapshot": null,
            // no `calibration_stats` key
        });
        let prompt = crate::native_mcp_analysis::build_native_line_prompt(
            "run_test", "AAPL", "Apple", "position", &line_data,
        );
        assert!(
            !prompt.contains("CALIBRATION CONVICTION"),
            "prompt must NOT include calibration block when stats are absent.\n--- prompt ---\n{prompt}"
        );
        // Calibration instruction in === INSTRUCTIONS === is also gated
        // on data presence — pointing the LLM at a section that does
        // not exist would be noise.
        assert!(
            !prompt.contains("Considere la section CALIBRATION CONVICTION"),
            "INSTRUCTIONS must not reference calibration when block is empty.\n--- prompt ---\n{prompt}"
        );
    }

    // ── P1-59 follow-up: parity for the 2 OTHER line-prompt builders ──
    //
    // BINDING `product_llm_mode_parity_2026_04` — both LLM modes must
    // see identical calibration content. The native builder was wired
    // in the first P1-59 pass; these tests pin the codex (`build_line_analysis_prompt`)
    // and repair (`build_repair_prompt`) paths against the same helper.

    fn calibration_line_context() -> Value {
        json!({
            "ticker": "AAPL",
            "row": {"nom": "Apple", "ticker": "AAPL", "quantite": 10},
            "type": "position",
            "market": {"prix_actuel": 150.0, "pe_ratio": 25.0, "source": "alphavantage"},
            "news": {"items": []},
            "shared_insights": null,
            "line_memory": {},
            "sector_cot": null,
            "activity": null,
            "technical_snapshot": null,
        })
    }

    fn calibration_run_state() -> Value {
        json!({
            "portfolio": {"valeur_totale": 100000.0, "liquidites": 5000.0, "plus_value_totale": 1000.0},
            "run_id": "test-run-p159",
            "account": "PEA"
        })
    }

    #[test]
    fn line_analysis_prompt_includes_calibration_block_when_stats_available() {
        // 20 forte (14 correct), 12 moderee (5 correct), 8 faible (2 correct)
        let stats = calibration_fixture(40, (14, 6), (5, 7), (2, 6));
        let prompt = build_line_analysis_prompt(
            &calibration_line_context(),
            &calibration_run_state(),
            None,
            Some(&stats),
        );
        assert!(
            prompt.contains("CALIBRATION CONVICTION (ton historique):"),
            "codex prompt must include the calibration header.\n--- prompt ---\n{prompt}"
        );
        assert!(
            prompt.contains("- forte: 14/20 correctes (70 %)"),
            "codex prompt must include forte tier line.\n--- prompt ---\n{prompt}"
        );
        assert!(
            prompt.contains("- moderee: 5/12 correctes (42 %)"),
            "codex prompt must include moderee tier line.\n--- prompt ---\n{prompt}"
        );
        assert!(
            prompt.contains("- faible: 2/8 correctes (25 %)"),
            "codex prompt must include faible tier line.\n--- prompt ---\n{prompt}"
        );
        // INSTRUCTIONS reference sentence rendered when block is non-empty.
        assert!(
            prompt.contains("Considere la section CALIBRATION CONVICTION"),
            "codex prompt INSTRUCTIONS must reference the calibration section.\n--- prompt ---\n{prompt}"
        );
    }

    #[test]
    fn line_analysis_prompt_omits_calibration_block_when_stats_absent() {
        // Cold-start / legacy: None must produce no calibration content.
        let prompt = build_line_analysis_prompt(
            &calibration_line_context(),
            &calibration_run_state(),
            None,
            None,
        );
        assert!(
            !prompt.contains("CALIBRATION CONVICTION"),
            "codex prompt must NOT include calibration block when stats are absent.\n--- prompt ---\n{prompt}"
        );
        assert!(
            !prompt.contains("Considere la section CALIBRATION CONVICTION"),
            "codex prompt INSTRUCTIONS must not reference calibration when block is empty.\n--- prompt ---\n{prompt}"
        );
    }

    #[test]
    fn repair_prompt_includes_calibration_block_when_stats_available() {
        let stats = calibration_fixture(40, (14, 6), (5, 7), (2, 6));
        let validation_context = json!({
            "validation_issues": ["synthese_too_short"],
            "recommendation_to_fix": {"ticker": "AAPL", "signal": "ACHAT"}
        });
        let prompt = build_repair_prompt(
            &calibration_line_context(),
            &calibration_run_state(),
            None,
            &validation_context,
            Some(&stats),
        );
        assert!(
            prompt.contains("CALIBRATION CONVICTION (ton historique):"),
            "repair prompt must include the calibration header.\n--- prompt ---\n{prompt}"
        );
        assert!(
            prompt.contains("- forte: 14/20 correctes (70 %)"),
            "repair prompt must include forte tier line.\n--- prompt ---\n{prompt}"
        );
        // Repair uses a slightly different wording ("Tiens compte"),
        // mirroring the imperative tone of the repair flow.
        assert!(
            prompt.contains("Tiens compte de la section CALIBRATION CONVICTION"),
            "repair prompt rules must reference the calibration section.\n--- prompt ---\n{prompt}"
        );
    }

    #[test]
    fn repair_prompt_omits_calibration_block_when_stats_absent() {
        let validation_context = json!({
            "validation_issues": ["synthese_too_short"],
            "recommendation_to_fix": {"ticker": "AAPL", "signal": "ACHAT"}
        });
        let prompt = build_repair_prompt(
            &calibration_line_context(),
            &calibration_run_state(),
            None,
            &validation_context,
            None,
        );
        assert!(
            !prompt.contains("CALIBRATION CONVICTION"),
            "repair prompt must NOT include calibration block when stats are absent.\n--- prompt ---\n{prompt}"
        );
        assert!(
            !prompt.contains("Tiens compte de la section CALIBRATION CONVICTION"),
            "repair prompt rules must not reference calibration when block is empty.\n--- prompt ---\n{prompt}"
        );
    }

    // ── Cross-builder calibration parity ─────────────────────────
    //
    // BINDING `product_llm_mode_parity_2026_04` extension. Pins the
    // contract that the same SignalAccuracyStats produces the same
    // CALIBRATION CONVICTION block in all 3 line builders (codex,
    // native, repair). Catches future regressions where one builder
    // drifts ahead of the others.

    #[test]
    fn calibration_block_parity_across_three_builders() {
        let stats = calibration_fixture(40, (14, 6), (5, 7), (2, 6));
        let expected_block = build_conviction_calibration_section(&stats);
        assert!(!expected_block.is_empty(), "fixture must render a non-empty calibration block");

        // 1. codex line prompt
        let p_codex = build_line_analysis_prompt(
            &calibration_line_context(),
            &calibration_run_state(),
            None,
            Some(&stats),
        );

        // 2. repair prompt
        let validation_context = json!({
            "validation_issues": ["synthese_too_short"],
            "recommendation_to_fix": {"ticker": "AAPL", "signal": "ACHAT"}
        });
        let p_repair = build_repair_prompt(
            &calibration_line_context(),
            &calibration_run_state(),
            None,
            &validation_context,
            Some(&stats),
        );

        // 3. native line prompt (envelope shape — calibration_stats is
        // injected as serialized JSON, matching `flush_batch` behavior)
        let native_line_data = json!({
            "position": {"nom": "Apple", "ticker": "AAPL", "quantite": 10},
            "market_data": {"prix_actuel": 150.0},
            "news": [],
            "shared_insights": {},
            "line_memory": {},
            "quality": {},
            "technical_snapshot": null,
            "calibration_stats": crate::signal_accuracy::stats_to_json(&stats),
        });
        let p_native = crate::native_mcp_analysis::build_native_line_prompt(
            "test-run-p159", "AAPL", "Apple", "position", &native_line_data,
        );

        // Every non-empty line of the expected block must appear verbatim
        // in each prompt — same contract used by the TECHNIQUE parity test.
        for line in expected_block.lines() {
            if line.trim().is_empty() { continue; }
            assert!(
                p_codex.contains(line),
                "codex prompt missing CALIBRATION line: {line:?}\n--- prompt ---\n{p_codex}"
            );
            assert!(
                p_repair.contains(line),
                "repair prompt missing CALIBRATION line: {line:?}\n--- prompt ---\n{p_repair}"
            );
            assert!(
                p_native.contains(line),
                "native prompt missing CALIBRATION line: {line:?}\n--- prompt ---\n{p_native}"
            );
        }
    }

    // ── P0-81: cash known / unknown rendering ──────────────────────
    //
    // The three states must be rendered distinctly in every prompt so the
    // LLM never confuses "0€ disponible" (known, blocks buys) with "inconnu"
    // (don't reason about liquidity at all). render_cash_for_prompt is the
    // single source — assert it directly, then prove every builder routes
    // through it (parity contract).

    #[test]
    fn render_cash_for_prompt_known_positive() {
        let portfolio = json!({ "liquidites": 5105.0, "liquidites_known": true });
        assert_eq!(render_cash_for_prompt(&portfolio), "5105€");
    }

    #[test]
    fn render_cash_for_prompt_known_zero_mentions_no_liquidity() {
        let portfolio = json!({ "liquidites": 0.0, "liquidites_known": true });
        let rendered = render_cash_for_prompt(&portfolio);
        assert!(
            rendered.contains("0€") && rendered.contains("aucune liquidite"),
            "known-zero must mention 'aucune liquidite'; got {rendered:?}"
        );
    }

    #[test]
    fn render_cash_for_prompt_unknown_forbids_assuming_zero() {
        let portfolio = json!({ "liquidites": 0.0, "liquidites_known": false });
        let rendered = render_cash_for_prompt(&portfolio);
        assert!(
            rendered.contains("inconnu"),
            "unknown must render 'inconnu'; got {rendered:?}"
        );
        assert!(
            rendered.contains("NE PAS supposer 0"),
            "unknown must instruct NOT to assume 0; got {rendered:?}"
        );
        // Never leak a misleading "0€" for the unknown state.
        assert!(
            !rendered.contains("0€"),
            "unknown must not render a numeric 0€; got {rendered:?}"
        );
    }

    #[test]
    fn render_cash_for_prompt_missing_flag_defaults_to_unknown() {
        // No liquidites_known field at all (legacy run_state) → unknown, the
        // safe stance, never "0€".
        let portfolio = json!({ "liquidites": 0.0 });
        let rendered = render_cash_for_prompt(&portfolio);
        assert!(
            rendered.contains("inconnu"),
            "missing flag must default to 'inconnu'; got {rendered:?}"
        );
    }

    fn run_state_with_cash(cash: f64, known: bool) -> Value {
        json!({
            "portfolio": {
                "valeur_totale": 100000.0,
                "liquidites": cash,
                "liquidites_known": known,
                "plus_value_totale": 1000.0
            },
            "run_id": "test-run-cash",
            "account": "PEA"
        })
    }

    fn line_context_minimal() -> Value {
        json!({
            "ticker": "MC",
            "row": {"nom": "LVMH", "ticker": "MC", "quantite": 3},
            "type": "position",
            "market": {"price": 480.0},
            "news": {"items": []},
            "line_memory": {},
        })
    }

    #[test]
    fn prompt_renders_cash_known_positive_across_builders() {
        let run_state = run_state_with_cash(5105.0, true);
        let line_context = line_context_minimal();

        let report = build_report_prompt(&run_state);
        let line = build_line_analysis_prompt(&line_context, &run_state, None, None);
        let validation = json!({ "validation_issues": ["x"], "recommendation_to_fix": {} });
        let repair = build_repair_prompt(&line_context, &run_state, None, &validation, None);
        let positions = vec![json!({"ticker": "MC", "nom": "LVMH", "isin": "FR0000121014"})];
        let watchlist = build_watchlist_prompt(&WatchlistPromptArgs {
            positions: &positions,
            portfolio: run_state.get("portfolio").unwrap(),
            guidelines: "",
            account: "PEA",
            topup_count: 5,
            kept_tickers: &[],
            account_feedback: "",
        });

        for (name, prompt) in [
            ("report", &report),
            ("line", &line),
            ("repair", &repair),
            ("watchlist", &watchlist),
        ] {
            assert!(
                prompt.contains("5105€"),
                "{name} prompt must render the actual cash amount '5105€'; got:\n{prompt}"
            );
            // The rendered cash descriptor must not be the "inconnu" sentence —
            // the static actions rule text legitimately mentions "inconnu" in
            // both branches, so we assert on the descriptor string itself.
            assert!(
                !prompt.contains("non disponible dans les donnees"),
                "{name} prompt must not render the unknown descriptor when cash is known; got:\n{prompt}"
            );
        }
    }

    #[test]
    fn prompt_renders_cash_known_zero_across_builders() {
        let run_state = run_state_with_cash(0.0, true);
        let line_context = line_context_minimal();

        let report = build_report_prompt(&run_state);
        let line = build_line_analysis_prompt(&line_context, &run_state, None, None);
        let validation = json!({ "validation_issues": ["x"], "recommendation_to_fix": {} });
        let repair = build_repair_prompt(&line_context, &run_state, None, &validation, None);

        for (name, prompt) in [("report", &report), ("line", &line), ("repair", &repair)] {
            assert!(
                prompt.contains("aucune liquidite"),
                "{name} prompt must mention 'aucune liquidite' for known-zero; got:\n{prompt}"
            );
        }
    }

    #[test]
    fn prompt_renders_cash_unknown_across_builders() {
        let run_state = run_state_with_cash(0.0, false);
        let line_context = line_context_minimal();

        let report = build_report_prompt(&run_state);
        let line = build_line_analysis_prompt(&line_context, &run_state, None, None);
        let validation = json!({ "validation_issues": ["x"], "recommendation_to_fix": {} });
        let repair = build_repair_prompt(&line_context, &run_state, None, &validation, None);
        let positions = vec![json!({"ticker": "MC", "nom": "LVMH", "isin": "FR0000121014"})];
        let watchlist = build_watchlist_prompt(&WatchlistPromptArgs {
            positions: &positions,
            portfolio: run_state.get("portfolio").unwrap(),
            guidelines: "",
            account: "PEA",
            topup_count: 5,
            kept_tickers: &[],
            account_feedback: "",
        });

        for (name, prompt) in [
            ("report", &report),
            ("line", &line),
            ("repair", &repair),
            ("watchlist", &watchlist),
        ] {
            // The cash DESCRIPTOR (not just the static rule) must be the
            // unknown sentence — assert on the unique descriptor text.
            assert!(
                prompt.contains("non disponible dans les donnees"),
                "{name} prompt must render the unknown cash descriptor; got:\n{prompt}"
            );
            assert!(
                prompt.contains("NE PAS supposer 0"),
                "{name} prompt must instruct NOT to assume 0; got:\n{prompt}"
            );
        }

        // The synthesis builder additionally carries the actions rule: it must
        // spell out the unknown-cash branch so the LLM doesn't gate buys.
        assert!(
            report.contains("liquidites inconnu"),
            "report actions rule must address 'liquidites inconnu'; got:\n{report}"
        );
    }

    // ── Strategy coherence parity (A1/A4 line level, A2/Bug 2 synthesis) ──

    #[test]
    fn line_builders_carry_strategy_rules() {
        use crate::strategy_context::{
            ATTRACTIVENESS_SCHEMA_LINE, CONVICTION_RUBRIC, STRATEGY_CONFORMITY_SCHEMA_LINE,
        };
        let run_state = run_state_with_cash(5105.0, true);
        let ctx = line_context_minimal();
        let validation = json!({ "validation_issues": ["x"], "recommendation_to_fix": {} });
        let line_data = json!({
            "position": {"ticker": "MC"},
            "portfolio_context": crate::strategy_context::line_portfolio_context(&run_state, "MC"),
        });
        let builders = [
            ("line", build_line_analysis_prompt(&ctx, &run_state, None, None)),
            ("repair", build_repair_prompt(&ctx, &run_state, None, &validation, None)),
            (
                "native",
                crate::native_mcp_analysis::build_native_line_prompt("r1", "MC", "LVMH", "position", &line_data),
            ),
            (
                "codex_batch",
                crate::native_mcp_analysis::build_batch_prompt(
                    "r1",
                    &[crate::native_mcp_analysis::BatchLine {
                        ticker: "MC".into(), nom: "LVMH".into(), line_type: "position".into(), data: line_data.clone(),
                    }],
                ),
            ),
        ];
        for (name, prompt) in &builders {
            for rule in [CONVICTION_RUBRIC, ATTRACTIVENESS_SCHEMA_LINE, crate::card_figures::KEY_LEVEL_SCHEMA_LINE, STRATEGY_CONFORMITY_SCHEMA_LINE] {
                assert!(prompt.contains(rule), "{name} prompt misses a strategy rule:\n{rule}");
            }
        }
        // Native renders the portfolio frame codex reads from get_line_data.
        assert!(builders[2].1.contains("CONTEXTE PORTEFEUILLE"), "native frame");
        assert!(builders[2].1.contains("5105€"), "native frame carries the cash");
        assert!(builders[3].1.contains("portfolio_context"), "codex reads the frame in the line's data");
    }

    #[test]
    fn synthesis_prompts_share_the_decision_context_and_rules() {
        let mut run_state = run_state_with_cash(5105.0, true);
        run_state["agent_guidelines"] = json!("Investir 250 euros par mois, orientation revenus.");
        run_state["portfolio"]["positions"] = json!([{ "ticker": "MC", "valeur_actuelle": 900.0 }]);
        run_state["pending_recommandations"] = json!([{
            "ticker": "MC", "type": "position", "signal": "RENFORCEMENT", "conviction": "forte",
            "attractivite_nouvel_euro": 75,
        }]);
        let context = crate::strategy_context::build_synthesis_decision_context(&run_state);
        let native = build_report_prompt(&run_state);
        let codex = crate::native_mcp_analysis::build_synthesis_prompt_from_state("r1", &run_state);
        for (name, prompt) in [("native", &native), ("codex", &codex)] {
            assert!(prompt.contains(&context), "{name} carries the decision context");
            assert!(prompt.contains(crate::strategy_context::SYNTHESIS_DECISION_RULES), "{name} rules");
            assert!(prompt.contains(crate::strategy_context::ALLOCATION_SCHEMA), "{name} allocation schema");
        }
        assert!(context.contains("- MC | — | 100.0% | RENFORCEMENT | forte | 75"), "{context}");
        assert!(context.contains("Investir 250 euros par mois"), "{context}");
    }
    const SIGNAL_CONTRACT: &str =
        include_str!("../../test/fixtures/signal-vocabulary-contract.json");

    fn signal_contract() -> Value {
        serde_json::from_str(SIGNAL_CONTRACT).expect("signal contract fixture parses")
    }

    #[test]
    fn signal_stance_covers_exactly_both_vocabularies_per_contract_fixture() {
        let contract = signal_contract();
        let stance = contract["stance"].as_object().expect("stance map");
        let mut fixture_signals: Vec<&str> = stance.keys().map(|k| k.as_str()).collect();
        fixture_signals.sort();
        let mut engine_signals: Vec<&str> =
            HELD_SIGNALS.iter().chain(WATCHLIST_SIGNALS.iter()).copied().collect();
        engine_signals.sort();
        assert_eq!(fixture_signals, engine_signals, "fixture lists every engine signal");
        for (signal, rank) in stance {
            assert_eq!(
                signal_stance(signal).map(u64::from),
                rank.as_u64(),
                "stance of {signal}"
            );
        }
    }

    #[test]
    fn canonical_line_signal_matches_contract_fixture() {
        for case in signal_contract()["normalization"].as_array().unwrap() {
            let raw = case["raw"].as_str().unwrap();
            let watchlist = case["watchlist"].as_bool().unwrap();
            assert_eq!(
                canonical_line_signal(raw, watchlist),
                case["canonical"].as_str(),
                "{raw} (watchlist={watchlist})"
            );
        }
    }

    #[test]
    fn signal_change_direction_matches_contract_fixture() {
        for case in signal_contract()["diff"].as_array().unwrap() {
            let prev = case["prev"].as_str().unwrap();
            let curr = case["curr"].as_str().unwrap();
            assert_eq!(
                signal_change_direction(prev, curr),
                case["direction"].as_str(),
                "{prev} -> {curr}"
            );
        }
    }

    #[test]
    fn canonicalize_recommendation_signal_rewrites_synonym_per_line_kind() {
        let mut held = json!({"line_id": "position:MC", "signal": "Surveiller"});
        assert!(canonicalize_recommendation_signal(&mut held));
        assert_eq!(held["signal"], "SURVEILLANCE");
        let mut watch = json!({"line_id": "watchlist:ASML", "signal": "surveillance"});
        assert!(canonicalize_recommendation_signal(&mut watch));
        assert_eq!(watch["signal"], "SURVEILLER");
        let mut bogus = json!({"line_id": "position:MC", "signal": "HOLD"});
        assert!(!canonicalize_recommendation_signal(&mut bogus));
        assert_eq!(bogus["signal"], "HOLD", "unknown value left for the validator to reject");
    }

    #[test]
    fn signal_enum_strings_match_signal_sets() {
        assert_eq!(HELD_SIGNAL_ENUM, HELD_SIGNALS.join("|"));
        assert_eq!(WATCHLIST_SIGNAL_ENUM, WATCHLIST_SIGNALS.join("|"));
        assert!(HELD_SIGNALS.iter().all(|s| !WATCHLIST_SIGNALS.contains(s)), "disjoint vocabularies");
        for signal in WATCHLIST_SIGNALS {
            let verdict = watchlist_verdict_for_signal(signal).expect("every verdict maps");
            assert!(WATCHLIST_VERDICT_VALIDATION_ENUM.split('|').any(|v| v == verdict));
        }
        assert!(HELD_SIGNALS.iter().all(|s| watchlist_verdict_for_signal(s).is_none()));
        assert!(is_watchlist_line_id("watchlist:ASML"));
        assert!(!is_watchlist_line_id("position:ASML"));
    }

    // ── Quote currency in the line context (DKK spot on an EUR line) ──

    #[test]
    fn market_sections_state_the_quote_currency_and_warn_on_mismatch() {
        let dkk = json!({ "prix_actuel": 273.95, "currency": "DKK", "source": "yahoo:spot:resolved:DKSHARE.CO" });
        for section in [build_market_section(Some(&dkk)), build_market_section_no_web(Some(&dkk))] {
            assert!(section.contains(": 273.95 DKK"), "{section}");
            assert!(section.contains("DEVISES:"), "{section}");
            assert!(section.contains("valorisee en EUR"), "{section}");
        }
        assert!(build_price_currency_note(Some(&dkk)).contains("cotes en DKK"));

        // EUR quote: no warning; unstated currency is never assumed EUR.
        let eur = json!({ "prix_actuel": 20.85, "currency": "EUR", "source": "boursorama:spot" });
        assert!(build_market_section(Some(&eur)).contains("Prix actuel: 20.85 EUR"));
        assert!(build_price_currency_note(Some(&eur)).is_empty());
        let unknown = json!({ "prix_actuel": 20.85, "source": "unknown+refresh" });
        assert!(build_market_section(Some(&unknown)).contains("20.85 (devise de cotation non communiquee)"));
        assert!(build_price_currency_note(Some(&unknown)).is_empty());

        // Pence are spelled out.
        let gbp = json!({ "prix_actuel": 1234.5, "currency": "GBp", "source": "yahoo:spot" });
        assert!(build_market_section_no_web(Some(&gbp)).contains("1234.50 GBp (pence)"));
    }

    #[test]
    fn memory_section_prices_carry_their_currency_and_mismatch_is_not_a_return() {
        let memory = |pt: Value| json!({
            "schema_version": 2, "conviction": "moderee",
            "signal_history": [{ "date": "2026-12-01", "signal": "CONSERVER" }],
            "price_tracking": pt,
        });
        let dkk = build_memory_section(Some(&memory(json!({
            "last_signal": "CONSERVER", "last_signal_date": "2026-12-01",
            "price_at_signal": 269.25, "currency": "DKK",
            "return_since_signal_pct": 1.7, "signal_accuracy": "unknown"
        }))));
        assert!(dkk.contains("prix: 269.25 DKK | rendement: +1.7%"), "{dkk}");
        assert!(!dkk.contains('\u{20ac}'), "{dkk}");

        let mismatch = build_memory_section(Some(&memory(json!({
            "last_signal": "CONSERVER", "last_signal_date": "2026-12-01",
            "price_at_signal": 269.25, "price_at_signal_currency": "DKK", "currency": "EUR",
            "return_since_signal_pct": null, "signal_accuracy": "currency_mismatch"
        }))));
        assert!(mismatch.contains("prix: 269.25 DKK | rendement: non calculable"), "{mismatch}");
    }

    #[test]
    fn technical_section_labels_levels_with_the_quote_currency() {
        let snap = json!({
            "as_of": "2026-12-26", "source": "yahoo:chart:resolved:DKSHARE.CO", "samples": 249,
            "currency": "DKK",
            "indicators": { "high_52w": 409.95, "low_52w": 224.25, "rsi_14": 42.75 }
        });
        let s = build_technical_section(Some(&snap));
        assert!(s.starts_with("TECHNIQUE (au 2026-12-26, source yahoo:chart:resolved:DKSHARE.CO, samples 249, niveaux en DKK) :"), "{s}");
        let mut unlabelled = snap.clone();
        unlabelled.as_object_mut().unwrap().remove("currency");
        assert!(!build_technical_section(Some(&unlabelled)).contains("niveaux en"));
    }

    #[test]
    fn native_line_prompt_carries_the_currency_warning() {
        let line_data = json!({
            "position": { "ticker": "DKSHARE", "prix_actuel": 36.7, "prix_revient": 40.0 },
            "market_data": { "prix_actuel": 273.95, "currency": "DKK", "source": "yahoo:spot:resolved:DKSHARE.CO" },
        });
        let prompt = crate::native_mcp_analysis::build_native_line_prompt("r", "DKSHARE", "Generic DK", "position", &line_data);
        assert!(prompt.contains(&build_price_currency_note(line_data.get("market_data"))));
        assert!(prompt.contains("\"currency\": \"DKK\""));
    }
}
