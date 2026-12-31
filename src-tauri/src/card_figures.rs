//! Amounts of a line's card, checked against the figures of the run.
//!
//! - [`checked_level`]: the card's `niveau_cle` is a share price, not the
//!   value of the line (what the model writes first in a numbered action).
//! - [`order_price`]: the limit price an order's text names, told apart from
//!   the other amounts of the text.
//! - [`foreign_amount_issues`]: when several lines are analysed in one
//!   conversation, a card must not quote the price or the cost basis of
//!   another one.

use std::collections::HashSet;
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Schema line of `niveau_cle`, in every line-prompt builder.
pub(crate) const KEY_LEVEL_SCHEMA_LINE: &str = "niveau_cle (OBLIGATOIRE): nombre ou null = COURS de l'action qui declencherait ta prochaine decision (achat, vente, reexamen), dans la devise du cours fourni. Un prix pour UNE action : jamais la valeur de la ligne, un montant investi ou un gain. null si aucun cours ne changerait ta decision.";

/// A level further than this ratio from the share price is not one.
const MAX_LEVEL_RATIO: f64 = 3.0;

/// An order further than this ratio from the share price is not placed now.
const MAX_ORDER_RATIO: f64 = 1.5;

/// Relative gap under which two amounts are the same figure.
const SAME_AMOUNT: f64 = 0.005;

fn number(value: Option<&Value>) -> Option<f64> {
    value.and_then(Value::as_f64).filter(|v| v.is_finite() && *v > 0.0)
}

fn text<'a>(value: Option<&'a Value>) -> &'a str {
    value.and_then(Value::as_str).unwrap_or("").trim()
}

fn same_amount(a: f64, b: f64) -> bool {
    (a - b).abs() <= b.abs() * SAME_AMOUNT
}

/// The figures of one line: from the run state, or from the data served to the
/// model (recorded with their provenance, so the validator checks the card
/// against exactly what the model read, whichever process it runs in).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct LineFigures {
    pub(crate) ticker: String,
    name: String,
    /// Share prices known for the line: market quote, position price.
    prices: Vec<f64>,
    quote_currency: String,
    cost: Option<f64>,
    quantity: Option<f64>,
    /// Every number of the data served.
    numbers: Vec<f64>,
}

impl LineFigures {
    pub(crate) fn of(run_state: &Value, ticker: &str) -> Self {
        let row = ["/portfolio/positions", "/watchlist/items"].iter().find_map(|path| {
            run_state
                .pointer(path)?
                .as_array()?
                .iter()
                .find(|row| text(row.get("ticker")).eq_ignore_ascii_case(ticker))
        });
        let market = run_state.get("market").and_then(|m| m.get(ticker.to_ascii_uppercase()));
        Self::new(ticker, row, market)
    }

    /// Figures of a `get_line_data` payload.
    pub(crate) fn served(line_data: &Value) -> Self {
        let mut figures =
            Self::new(text(line_data.get("ticker")), line_data.get("position"), line_data.get("market_data"));
        collect_numbers(line_data, &mut figures.numbers);
        figures
    }

    fn new(ticker: &str, row: Option<&Value>, market: Option<&Value>) -> Self {
        let field = |key: &str| number(row.and_then(|r| r.get(key)));
        Self {
            ticker: ticker.to_ascii_uppercase(),
            name: text(row.and_then(|r| r.get("nom"))).to_string(),
            prices: [number(market.and_then(|m| m.get("prix_actuel"))), field("prix_actuel")].into_iter().flatten().collect(),
            quote_currency: text(market.and_then(|m| m.get("currency"))).to_string(),
            cost: field("prix_revient"),
            quantity: field("quantite"),
            numbers: Vec::new(),
        }
    }

    /// Whether `amount` is what the whole line is worth or cost.
    fn is_line_total(&self, amount: f64) -> bool {
        let Some(quantity) = self.quantity.filter(|q| (*q - 1.0).abs() > SAME_AMOUNT) else {
            return false;
        };
        self.prices.iter().chain(self.cost.iter()).any(|unit| same_amount(amount, unit * quantity))
    }
}

// ── Key level ───────────────────────────────────────────────────────────────

/// `niveau_cle` of a card.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum KeyLevel {
    /// None stated.
    Absent,
    /// A share price, with the currency it is quoted in ("" when unknown).
    Price(f64, String),
    /// The run has no price to check it against.
    Unverifiable,
    /// Not a share price of this line; the reason is for the model.
    Invalid(String),
}

pub(crate) fn checked_level(figures: &LineFigures, card: &Value) -> KeyLevel {
    let level = match card.get("niveau_cle") {
        None | Some(Value::Null) => return KeyLevel::Absent,
        Some(value) => number(Some(value)),
    };
    let Some(level) = level else {
        return KeyLevel::Invalid("niveau_cle_invalide: mets un nombre (le cours d'une action) ou null".into());
    };
    let Some(price) = figures.prices.first() else {
        return KeyLevel::Unverifiable;
    };
    let near = |unit: &f64| level <= unit * MAX_LEVEL_RATIO && level >= unit / MAX_LEVEL_RATIO;
    if figures.is_line_total(level) || !figures.prices.iter().any(near) {
        return KeyLevel::Invalid(format!(
            "niveau_cle_invalide: {level} n'est pas un cours de {} (cours actuel {price}) — mets le cours d'UNE action, pas la \
             valeur de la ligne, ou null",
            figures.ticker
        ));
    }
    KeyLevel::Price(level, figures.quote_currency.clone())
}

// ── Price of an order ───────────────────────────────────────────────────────

/// What the text of an order says of its price.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct OrderPrice {
    pub(crate) price: Option<f64>,
    /// The price follows the order's own share count (« 3 titres à 48,70 € »).
    pub(crate) of_the_order: bool,
    /// Euro amounts of the text that are not worded as a price.
    pub(crate) other_amounts: Vec<f64>,
    /// The text places a limit on the order (« cours limité », « limite de »).
    pub(crate) limited: bool,
    /// The text makes the order depend on a price: a limit, an amount worded
    /// as a price, « si le cours … ». Without a readable `price`, such an order
    /// has no safe form: it is never a market order.
    pub(crate) conditional: bool,
}

/// Whether the text of an order limits its price, or makes the order depend on
/// one (whatever [`order_price`] can read of it).
fn price_conditions(text: &str) -> (bool, bool) {
    static PATTERNS: OnceLock<[Regex; 3]> = OnceLock::new();
    let [neutral, limit, condition] = PATTERNS.get_or_init(|| {
        [
            // « Limité » said of something else than the price of the order.
            r"(?i)\b(?:sans|aucune) limite\b|\bdans la limite d\w*|\b(?:potentiel|risques?|marge|gains?|pertes?|impact|effet|croissance|visibilité|intérêt|catalyseurs?|conviction|données|recul|hausse|baisse|exposition|liquidité)(?: \w+){0,2} limitée?s?\b",
            r"(?i)\blimit(?:e|é|ée)s?\b",
            r"(?i)\b(?:cours|prix) (?:cible|d['’]entrée|d['’]achat|de vente|maximum|maximal|minimum|minimal|plafond|plancher|indicatif)|\b(?:seuil|stop)\b|\b(?:si|dès que|quand|lorsque|tant que|une fois que|à condition que)\b[^.;\n]{0,60}\b(?:cours|prix)\b|\bsur (?:un )?(?:repli|rebond)|\ben cas de (?:repli|rebond|baisse|hausse)|[$€£]\s?\d|(?:\b(?:entre|au-dessus|en dessous|au-dessous|jusqu['’]à|maximum|minimum|au moins|au plus|dépass\w*|franchi\w*|repass\w*|revien\w*|retomb\w*)\b|[≥≤<>])[^.;\n\d]{0,20}\d[\d ,.]*(?:€|\$|eur|usd|à|et|-)",
        ]
        .map(|p| Regex::new(p).expect("valid pattern"))
    });
    let text = neutral.replace_all(text, " ");
    let limited = limit.is_match(&text);
    (limited, limited || condition.is_match(&text))
}

/// The share price at which `text` places an order of `quantity` shares. An
/// amount counts only when it is worded as a price (« à 48,70 € », « cours
/// limité de … »), when it is plausible for the line ([`checked_level`]) and
/// when nothing else in the text competes with it. No price is better than a
/// wrong one: it goes into an order.
pub(crate) fn order_price(text: &str, quantity: Option<f64>, figures: &LineFigures) -> OrderPrice {
    static PATTERNS: OnceLock<[Regex; 6]> = OnceLock::new();
    let [as_price, as_amount, share_count, alternative, excluded, buy_back] = PATTERNS.get_or_init(|| {
        [
            r"(?i)\b(?:à partir de|à|a|at|vers|sous|autour de|(?:cours|prix)(?: indicatif| limite| limitée?)?(?: de| à| a)?|limit(?:e|é|ée)(?: minimale?| maximale?)?(?: de| à| a)?)\s*:?\s*$",
            r"(?i)\b(?:apport\w*|montant|total|budget|soit|investi\w*|somme|liquidités?|cash|valeur|enveloppe|pertes?|stop)\b",
            &format!(r"(?i)\b({SHARE_COUNT})\s+(?:titres?|actions?|parts?|shares?)\b"),
            // « à 50 € ou à 55 € »: a second price of the same order.
            r"(?i)^\s*(?:,\s*)?(?:ou|et|ni|puis|jusqu['’]?|-|–|/)[^\d]{0,12}$",
            // What the order is not: « ne pas renforcer au-dessus de », « ne racheter que sous ».
            r"(?i)\bne\s+(?:pas|plus|jamais)\b|\bne\s+[^.;]{1,40}\bqu(?:e\b|['’])",
            r"(?i)\brach(?:at|et|èt)\w*",
        ]
        .map(|p| Regex::new(p).expect("valid pattern"))
    });
    let plausible = |price: f64| {
        matches!(checked_level(figures, &serde_json::json!({ "niveau_cle": price })), KeyLevel::Price(..))
            && figures.prices.iter().any(|unit| {
                price <= unit * MAX_ORDER_RATIO
                    && price >= unit / MAX_ORDER_RATIO
                    && !quantity.is_some_and(|q| q > 1.0 && same_amount(price, unit * q))
            })
    };
    let (limited, mut conditional) = price_conditions(text);
    let (mut of_order, mut elsewhere, mut other_amounts) = (Vec::new(), Vec::new(), Vec::new());
    let mut clause_start = 0;
    let (mut of_order_before, mut of_another_before) = (false, false);
    for found in amounts_pattern().captures_iter(text) {
        let (Some(whole), Some(amount)) = (found.get(0), parsed(&found[1])) else { continue };
        let before = &text[clause_start..whole.start()];
        clause_start = whole.end();
        let clause = before.rsplit([';', '\n']).next().unwrap_or(before);
        let clause = clause.rsplit(". ").next().unwrap_or(clause);
        let count = share_count
            .captures_iter(clause)
            .last()
            .and_then(|c| Some((c.get(0)?, share_number(&c[1]))));
        // « … puis racheter 2 titres à 40 € »: the price of another order.
        let follows = alternative.is_match(clause);
        let of_another = excluded.is_match(clause)
            || (of_another_before && follows)
            || match (count, quantity) {
                (Some((_, shares)), Some(_)) => shares != quantity,
                _ => buy_back.is_match(clause),
            };
        let count = count.filter(|(_, shares)| *shares == quantity).map(|(found, _)| found);
        let of_order_now = count.is_some() || (of_order_before && follows);
        (of_order_before, of_another_before) = (of_order_now, of_another);
        let wording = count.map_or(clause, |c| &clause[c.end()..]);
        let is_price = as_price.is_match(clause) && !as_amount.is_match(wording);
        conditional |= is_price;
        let unit = whole.as_str().to_lowercase();
        if !unit.contains('€') && !unit.contains("eur") {
            continue;
        }
        if !is_price {
            other_amounts.push(amount);
        } else if !of_another && plausible(amount) {
            if of_order_now { &mut of_order } else { &mut elsewhere }.push(amount);
        }
    }
    let of_the_order = !of_order.is_empty();
    let mut candidates = if of_the_order { of_order } else { elsewhere };
    candidates.dedup();
    let price = candidates.first().copied().filter(|_| candidates.len() == 1);
    OrderPrice { price, of_the_order, other_amounts, limited, conditional }
}

// ── Amounts of another line ─────────────────────────────────────────────────

/// Card fields the user reads.
const CARD_TEXTS: [&str; 9] = [
    "synthese",
    "action_recommandee",
    "analyse_technique",
    "analyse_fondamentale",
    "analyse_sentiment",
    "raisons_principales",
    "risques",
    "catalyseurs",
    "reanalyse_reason",
];

const NUMBER: &str = r"\d{1,3}(?:[ \u{a0}\u{202f}]\d{3})+(?:[.,]\d{1,6})?|\d+(?:[.,]\d{1,6})?";

/// A whole number of shares, « 3 000 » included.
pub(crate) const SHARE_COUNT: &str = r"\d{1,3}(?:[ \u{a0}\u{202f}]\d{3})+|\d{1,6}";

pub(crate) fn share_number(raw: &str) -> Option<f64> {
    parsed(raw)
}

fn numbers_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| Regex::new(NUMBER).expect("valid pattern"))
}

fn amounts_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(&format!(r"({NUMBER})[ \u{{a0}}\u{{202f}}]*(?:€|\$|(?:EUR|USD|GBP|GBX|CHF|DKK|SEK|NOK)\b|euros?\b|dollars?\b)"))
            .expect("valid pattern")
    })
}

/// A number as written in French or English, with every decimal: a share
/// under one euro is priced beyond the cent.
fn parsed(raw: &str) -> Option<f64> {
    let plain: String = raw.chars().filter(|c| !c.is_whitespace()).collect::<String>().replace(',', ".");
    plain.parse().ok()
}

/// Whether `value`, rounded as `written` is, reads the same: to the cent, or to
/// the decimals written when there are more.
fn reads_as(value: f64, written: &str) -> bool {
    let decimals = written.rsplit_once([',', '.']).map_or(0, |(_, d)| d.len()).max(2);
    let units = |v: f64| (v * 10f64.powi(decimals as i32)).round();
    parsed(written).is_some_and(|w| units(w) == units(value))
}

/// Every number of `value` (figures and figures written in texts).
fn collect_numbers(value: &Value, out: &mut Vec<f64>) {
    match value {
        Value::Number(n) => out.extend(n.as_f64()),
        Value::String(s) => out.extend(numbers_pattern().find_iter(s).filter_map(|m| parsed(m.as_str()))),
        Value::Array(items) => items.iter().for_each(|v| collect_numbers(v, out)),
        Value::Object(map) => map.values().for_each(|v| collect_numbers(v, out)),
        _ => {}
    }
}

fn collect_texts<'a>(value: &'a Value, out: &mut Vec<&'a str>) {
    match value {
        Value::String(s) => out.push(s),
        Value::Array(items) => items.iter().for_each(|v| collect_texts(v, out)),
        _ => {}
    }
}

/// Words of a company name that tell nothing about which company it is.
const COMMON_NAME_WORDS: [&str; 14] =
    ["GROUP", "GROUPE", "HOLDING", "HOLDINGS", "SOCIETE", "COMPANY", "CORP", "INC", "PLC", "THE", "INTERNATIONAL", "ENERGY", "BANK", "COMPAGNIE"];

/// Whether `text` names the company: its ticker as a word, or a distinctive
/// word of its name.
pub(crate) fn names_company(text: &str, ticker: &str, name: &str) -> bool {
    let words: HashSet<String> = text.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_uppercase).collect();
    words.contains(&ticker.to_uppercase())
        || name
            .split(|c: char| !c.is_alphanumeric())
            .map(str::to_uppercase)
            .any(|w| w.chars().count() >= 3 && !COMMON_NAME_WORDS.contains(&w.as_str()) && words.contains(&w))
}

/// Refuse a card of line `own` that quotes, as its own, the price or the cost
/// basis of a line served in the same conversation (`others`). An amount is
/// accepted when it is round (shared by chance), when the line's own data
/// contain it, or when its sentence names the other company.
pub(crate) fn foreign_amount_issues(card: &Value, own: &LineFigures, others: &[LineFigures]) -> Vec<String> {
    let ticker = &own.ticker;
    let mut texts = Vec::new();
    CARD_TEXTS.iter().filter_map(|key| card.get(*key)).for_each(|v| collect_texts(v, &mut texts));

    let mut issues: Vec<String> = Vec::new();
    for sentence in texts.iter().flat_map(|t| t.split_inclusive(['\n', ';', '!', '?']).flat_map(|s| s.split(". "))) {
        for found in amounts_pattern().captures_iter(sentence) {
            let is_amount = |v: f64| reads_as(v, &found[1]);
            if parsed(&found[1]).is_none_or(|v| v.fract() == 0.0) || own.numbers.iter().copied().any(is_amount) {
                continue;
            }
            let owner = others.iter().find_map(|other| {
                let what = if other.prices.iter().copied().any(is_amount) {
                    "le cours"
                } else if other.cost.is_some_and(is_amount) {
                    "le prix de revient"
                } else {
                    return None;
                };
                (!names_company(sentence, &other.ticker, &other.name)).then_some((other, what))
            });
            if let Some((other, what)) = owner {
                let issue = format!(
                    "montant_d_une_autre_ligne: {} est {what} de {}, pas de {ticker} — reprends les chiffres de {ticker} \
                     dans ses propres donnees et corrige toute la fiche",
                    found[0].trim(),
                    other.ticker
                );
                if !issues.contains(&issue) {
                    issues.push(issue);
                }
            }
        }
    }
    issues
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn run_state() -> Value {
        json!({
            "portfolio": { "positions": [
                { "ticker": "ACME", "nom": "Acme SA", "quantite": 7.0, "prix_actuel": 241.30, "prix_revient": 175.60, "valeur_actuelle": 1689.10 },
                { "ticker": "BOLT", "nom": "Bolt Industries", "quantite": 2.0, "prix_actuel": 264.40, "prix_revient": 88.15, "valeur_actuelle": 528.80 },
                { "ticker": "SOLO", "nom": "Solo SA", "quantite": 1.0, "prix_actuel": 50.0, "prix_revient": 40.0, "valeur_actuelle": 50.0 },
                { "ticker": "RND", "nom": "Round SA", "quantite": 3.0, "prix_actuel": 120.0, "prix_revient": 95.5 },
            ] },
            "market": { "ACME": { "prix_actuel": 241.30, "currency": "EUR" }, "USCO": { "prix_actuel": 80.0, "currency": "USD" } },
            "watchlist": { "items": [{ "ticker": "USCO", "nom": "Us Co" }] },
        })
    }

    /// The « niveau cle » column showed what the line is worth.
    #[test]
    fn the_value_of_a_line_is_not_a_level() {
        let state = run_state();
        let level = |ticker: &str, level: Value| checked_level(&LineFigures::of(&state, ticker), &json!({ "niveau_cle": level }));
        let refused = |ticker: &str, amount: f64| matches!(level(ticker, json!(amount)), KeyLevel::Invalid(_));
        assert!(refused("ACME", 1689.10));
        assert!(refused("BOLT", 528.80), "twice the price, but exactly the line's value");
        assert!(refused("BOLT", 176.30), "what the line cost");
        assert_eq!(level("NOPE", json!(10.0)), KeyLevel::Unverifiable, "nothing to check it against");
        assert_eq!(level("ACME", json!(233.0)), KeyLevel::Price(233.0, "EUR".into()));
        assert_eq!(level("SOLO", json!(50.0)), KeyLevel::Price(50.0, "".into()), "one share: value and price are the same");
        assert_eq!(level("USCO", json!(72.5)), KeyLevel::Price(72.5, "USD".into()));
        assert_eq!(level("ACME", Value::Null), KeyLevel::Absent);
        let KeyLevel::Invalid(reason) = level("ACME", json!("bas")) else { panic!("text is not a level") };
        assert!(reason.starts_with("niveau_cle_invalide"));
    }

    #[test]
    fn an_order_price_is_worded_as_one_and_plausible() {
        let state = json!({ "market": { "ACME": { "prix_actuel": 48.70, "currency": "EUR" } } });
        let figures = LineFigures::of(&state, "ACME");
        let price = |text: &str, quantity: Option<f64>| order_price(text, quantity, &figures).price;
        let three = Some(3.0);
        for (text, expected) in [
            ("Dès un apport d'au moins 101,35 €, acheter 3 titres à 48,70 € maximum", Some(48.70)),
            ("Avec un apport limité à 90 €, acheter 3 titres à cours limité de 48,70 € maximum, soit 146,10 €", Some(48.70)),
            ("Acheter 3 titres pour un montant limité à 70 €", None),
            ("Acheter 3 titres, limité à 146,10 €", None),
            ("Porter la ligne à 101,35 €", None),
            ("Renforcer à 65 € ou à 60 €", None),
            ("Si le cours revient à 60 €, acheter 3 titres à 62,50 €", Some(62.50)),
            ("Garder 8 titres à 50 €, vendre 3 titres à 70 €", Some(70.0)),
            ("Vendre à 70 €. Prix de revient 55 €", Some(70.0)),
            ("Investir 65 €", None),
            ("Acheter 3 titres à 48,70 $", None),
            ("Acheter 3 titres", None),
        ] {
            assert_eq!(price(text, three), expected, "{text}");
        }
        assert_eq!(price("Vendre vers 1 250,50 €", None), None, "far from the price");
        assert_eq!(order_price("Acheter 3 titres à 48,70 €", three, &LineFigures::of(&json!({}), "ACME")).price, None, "nothing to check it against");
        let read = order_price("Dès un apport d'au moins 101,35 €, acheter 3 titres à 48,70 €", three, &figures);
        assert_eq!((read.of_the_order, read.other_amounts), (true, vec![101.35]));
    }

    /// A share under one euro is quoted beyond the cent.
    #[test]
    fn a_price_under_a_cent_keeps_its_decimals() {
        let state = json!({ "market": { "TINY": { "prix_actuel": 0.2463, "currency": "EUR" } } });
        let price = |text: &str| order_price(text, None, &LineFigures::of(&state, "TINY")).price;
        assert_eq!(price("Vendre 400 titres à 0,2417 €"), Some(0.2417));
        assert_eq!(price("Vendre à cours limité de 0,241 € minimum"), Some(0.241));
        assert_eq!(price("Vendre à 0,24175 €"), Some(0.24175));
        // The price of another share is recognised at the precision written.
        let tiny = |ticker: &str, unit: f64| LineFigures::served(&json!({ "ticker": ticker, "position": { "nom": ticker, "prix_actuel": unit } }));
        let found = |text: &str| foreign_amount_issues(&json!({ "synthese": text }), &tiny("TINY", 0.2463), &[tiny("NANO", 0.2417)]).len();
        assert_eq!(found("Un achat à 0,243 € reste possible."), 0, "same cent, another figure");
        assert_eq!(found("Le titre cote 0,2417 €."), 1);
    }

    #[test]
    fn common_limit_wordings_are_read() {
        for (unit, text, expected) in [
            (62.0, "Vendre à prix limite 63,40 EUR", 63.40),
            (62.0, "Vendre 4 titres à cours limité 63,40 €", 63.40),
            (0.35, "Ordre limite 0,3629 EUR", 0.3629),
            (18.0, "Vendre avec une limite minimale de 18,94 €", 18.94),
            (55.0, "Alléger à partir de 54,27 €", 54.27),
            (38.0, "Acheter au cours indicatif de 37,85 €", 37.85),
            (62.0, "Acheter à cours limite de 63,40 €", 63.40),
            (62.0, "Acheter, limite 63,40 €", 63.40),
            (62.0, "Acheter, prix limitée à 63,40 euros", 63.40),
        ] {
            let state = json!({ "market": { "ACME": { "prix_actuel": unit, "currency": "EUR" } } });
            let read = order_price(text, None, &LineFigures::of(&state, "ACME"));
            assert_eq!((read.price, read.conditional), (Some(expected), true), "{text}");
        }
    }

    /// The text also says what comes next, or what not to do: those prices are
    /// not the one of the order.
    #[test]
    fn the_price_of_another_order_is_not_taken() {
        let state = json!({ "market": { "ACME": { "prix_actuel": 48.70, "currency": "EUR" } } });
        let price = |text: &str, quantity: f64| order_price(text, Some(quantity), &LineFigures::of(&state, "ACME")).price;
        for (text, quantity, expected) in [
            ("Vendre 6 titres entre 47,00 et 48,00 EUR et conserver 21 titres. Racheter seulement 5 titres à 41,00 EUR maximum", 6.0, None),
            ("Vendre 3 titres entre 47,00 et 48,00 EUR ; rachat seulement sous 40,00 EUR", 3.0, None),
            ("Vendre 3 titres au prix fixé, ne pas renforcer au-dessus de 45 € ni à 44 €", 3.0, None),
            ("Garder 4 titres. Vendre 1 titre à 52,00 EUR minimum. Ne racheter 1 titre que sous 41,00 EUR", 1.0, Some(52.0)),
            ("Ne pas vendre au marché à 48,70 €. Placer un ordre limite de vente de 2 titres à 53,67 €", 2.0, Some(53.67)),
            ("Vendre 7 000 titres à 47,20 € et ne pas renforcer sous 55 €", 7000.0, Some(47.20)),
            ("Racheter 2 titres à 45,00 €", 2.0, Some(45.0)),
        ] {
            assert_eq!(price(text, quantity), expected, "{text}");
        }
    }

    /// Without a price that can be read, these orders have no safe form.
    #[test]
    fn a_text_that_depends_on_a_price_says_so() {
        let state = json!({ "market": { "ACME": { "prix_actuel": 48.70, "currency": "EUR" } } });
        let read = |text: &str| order_price(text, None, &LineFigures::of(&state, "ACME"));
        for text in [
            "Vendre à cours limité", "Vendre 3 titres, limite 52 USD", "Vendre à 52 $", "Vendre à 50 € ou à 55 €",
            "Vendre à 120 €", "Acheter si le cours se stabilise", "Renforcer sur repli", "Acheter au prix d'entrée prévu", "Vendre à $52",
            "Vendre 3 titres à 50 € ou à 55 €", "Acheter entre 45 et 47 €", "Vendre 3 titres au-dessus de 52 €",
        ] {
            let read = read(text);
            assert_eq!((read.price, read.conditional), (None, true), "{text}");
        }
        for text in ["Vendre toute la ligne", "Alléger : le potentiel est limité", "Renforcer au cours du mois", "Investir 90 € au marché", ""] {
            let read = read(text);
            assert_eq!((read.price, read.conditional), (None, false), "{text}");
        }
    }

    /// Lines served together, as `get_line_data` serves them.
    fn served(ticker: &str, extra: Value) -> LineFigures {
        let state = run_state();
        let row = state["portfolio"]["positions"].as_array().unwrap().iter().find(|p| p["ticker"] == ticker).unwrap().clone();
        LineFigures::served(&json!({ "ticker": ticker, "position": row, "market_data": state["market"][ticker], "extra": extra }))
    }

    fn issues(synthese: &str, own: Value) -> Vec<String> {
        let others = [served("BOLT", Value::Null), served("RND", Value::Null)];
        foreign_amount_issues(&json!({ "synthese": synthese }), &served("ACME", own), &others)
    }

    #[test]
    fn a_card_quoting_another_line_is_refused_with_what_to_fix() {
        let found = issues("Le titre cote 264,40 €, au-dessus de ton prix de revient de 88,15 EUR.", json!({}));
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found[0].contains("264,40 € est le cours de BOLT, pas de ACME"), "{found:?}");
        assert!(found[1].contains("88,15 EUR est le prix de revient de BOLT"), "{found:?}");
    }

    #[test]
    fn shared_round_or_attributed_amounts_are_accepted() {
        assert!(issues("Il cote 241,30 € pour un prix de revient de 175,60 €.", json!({})).is_empty(), "its own figures");
        assert!(issues("Un retour à 120 € ou 120,00 € serait un point d'entrée.", json!({})).is_empty(), "a round value");
        assert!(issues("La résistance est à 264,40 €.", json!({ "technicals": { "high_52w": 264.4 } })).is_empty(), "in its own data");
        assert!(issues("Bolt, à 264,40 €, paraît plus chère.", json!({})).is_empty(), "the sentence names the other company");
        assert!(issues("Le RSI est à 88,15.", json!({})).is_empty(), "not an amount");
        let restored: LineFigures = serde_json::from_value(serde_json::to_value(served("BOLT", Value::Null)).unwrap()).unwrap();
        assert_eq!(restored.prices, vec![264.40], "figures survive the provenance sidecar");
    }
}
