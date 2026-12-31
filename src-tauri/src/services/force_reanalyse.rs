//! The one rule that decides whether a line already analysed is analysed in
//! full again, whatever the run mode or the engine.
//!
//! A line keeps its card when nothing we can observe moved since its last FULL
//! analysis: recent enough, not due, same price within
//! [`MAX_PRICE_MOVE_PCT`], same quantity, same words and strategy from the
//! user, no scheduled publication in between. Anything unknown means a full
//! analysis. The facts come from the card's `analyse_complete` block, written
//! by full analyses only: a light check never moves the reference.
//!
//! Keeping the card is conditional: `stable_lines::StableLineGate` (the only
//! caller) still has the unseen news of the line read before it does.
//!
//! Pure: no I/O, no clock.

use chrono::{Duration, NaiveDate};
use serde_json::Value;

use crate::native_mcp_analysis::LinePrice;

/// Card block describing its last full analysis.
pub(crate) const FULL_ANALYSIS_FIELD: &str = "analyse_complete";

/// Price move since the last full analysis from which it is redone (percent).
pub(crate) const MAX_PRICE_MOVE_PCT: f64 = 3.0;

/// Age from which a full analysis is redone (days).
pub(crate) const MAX_AGE_DAYS: i64 = 15;

/// Why a line is analysed in full.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FullReason {
    /// The user asked for it (this line, or the whole run), or the line failed
    /// and is being retried.
    Requested,
    /// No card, or a card whose full analysis is not documented.
    NoFullAnalysis,
    TooOld,
    /// `reanalyse_after` reached, or never set.
    Due,
    PriceUnknown,
    PriceMoved,
    QuantityChanged,
    /// The user's note, a saved discussion or the strategy changed.
    UserContextChanged,
    /// A publication the card was waiting for has taken place.
    PublicationPassed,
    /// An unseen article matters, or is doubtful.
    NewsMatters,
    /// The news could not be read, or the answer was unusable.
    NewsUnchecked,
}

impl FullReason {
    /// Short tag for the logs.
    pub(crate) fn as_tag(self) -> &'static str {
        match self {
            Self::Requested => "requested",
            Self::NoFullAnalysis => "no_full_analysis",
            Self::TooOld => "too_old",
            Self::Due => "due",
            Self::PriceUnknown => "price_unknown",
            Self::PriceMoved => "price_moved",
            Self::QuantityChanged => "quantity_changed",
            Self::UserContextChanged => "user_context_changed",
            Self::PublicationPassed => "publication_passed",
            Self::NewsMatters => "news_matters",
            Self::NewsUnchecked => "news_unchecked",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Decision {
    /// The card may be kept, provided its unseen news say nothing new.
    Keep { price_change_pct: f64 },
    Full(FullReason),
}

/// The line as this run sees it.
pub(crate) struct LineToday<'a> {
    pub requested: bool,
    pub price: Option<&'a LinePrice>,
    pub quantity: Option<f64>,
    /// Fingerprint of the strategy and of the user's words on the line.
    pub user_context: &'a str,
    pub date: NaiveDate,
}

/// `YYYY-MM-DD…` → date.
pub(crate) fn iso_day(raw: Option<&Value>) -> Option<NaiveDate> {
    let day = raw?.as_str()?.trim().get(..10)?;
    NaiveDate::parse_from_str(day, "%Y-%m-%d").ok()
}

/// Whether `card` still stands for `line`, or why it must be redone.
pub(crate) fn should_force_reanalyse(card: Option<&Value>, line: &LineToday) -> Decision {
    use FullReason::*;
    if line.requested {
        return Decision::Full(Requested);
    }
    let Some((card, full)) = card.and_then(|c| Some((c, c.get(FULL_ANALYSIS_FIELD)?))) else {
        return Decision::Full(NoFullAnalysis);
    };
    let Some(analysed) = iso_day(full.get("date")) else {
        return Decision::Full(NoFullAnalysis);
    };
    if !(0..MAX_AGE_DAYS).contains(&(line.date - analysed).num_days()) {
        return Decision::Full(TooOld);
    }
    if !iso_day(card.get("reanalyse_after")).is_some_and(|due| due > line.date) {
        return Decision::Full(Due);
    }
    let reference = full.get("prix").and_then(Value::as_f64).filter(|p| p.is_finite() && *p > 0.0);
    let currency = full.get("devise").and_then(Value::as_str).filter(|c| !c.is_empty());
    let today = line.price.filter(|p| !p.stale && p.price > 0.0 && p.currency.is_some() && p.currency.as_deref() == currency);
    let (Some(reference), Some(today)) = (reference, today) else {
        return Decision::Full(PriceUnknown);
    };
    let price_change_pct = (today.price / reference - 1.0) * 100.0;
    if price_change_pct.abs() >= MAX_PRICE_MOVE_PCT {
        return Decision::Full(PriceMoved);
    }
    match (full.get("quantite").and_then(Value::as_f64), line.quantity) {
        (Some(before), Some(now)) if (before - now).abs() < 1e-6 => {}
        _ => return Decision::Full(QuantityChanged),
    }
    if line.user_context.is_empty() || full.get("contexte").and_then(Value::as_str) != Some(line.user_context) {
        return Decision::Full(UserContextChanged);
    }
    if publication_passed(card, analysed, line.date) {
        return Decision::Full(PublicationPassed);
    }
    Decision::Keep { price_change_pct }
}

const MONTHS: [(&str, u32); 12] = [
    ("janv", 1), ("fevr", 2), ("mars", 3), ("avr", 4), ("mai", 5), ("juin", 6),
    ("juil", 7), ("aout", 8), ("sept", 9), ("oct", 10), ("nov", 11), ("dec", 12),
];

/// Whether an event the card was waiting for (`catalyseurs`,
/// `reanalyse_reason`) may have taken place from the day of the analysis to
/// `today`. A period counts from its first day; a date we cannot read counts.
fn publication_passed(card: &Value, analysed: NaiveDate, today: NaiveDate) -> bool {
    if today <= analysed {
        return false;
    }
    let expected = card.get("catalyseurs").and_then(Value::as_array).into_iter().flatten();
    expected.chain(card.get("reanalyse_reason")).any(|v| {
        let text = v.as_str().map_or_else(|| v.to_string(), str::to_string);
        match expected_periods(&text, analysed) {
            Some(periods) => periods.iter().any(|p| p.first <= today && p.last >= analysed),
            None => true,
        }
    })
}

/// When an event may take place, both days included.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Period {
    first: NaiveDate,
    last: NaiveDate,
}

/// `months` months from the first of `month` of `year`.
fn months_from(year: i32, month: u32, months: u32) -> Option<Period> {
    let first = NaiveDate::from_ymd_opt(year, month, 1)?;
    Some(Period { first, last: first.checked_add_months(chrono::Months::new(months))? - Duration::days(1) })
}

/// The first `period(year)` not over at the analysis; `year` when it is
/// written.
fn next_period(year: Option<i32>, analysed: NaiveDate, period: impl Fn(i32) -> Option<Period>) -> Option<Period> {
    use chrono::Datelike;
    match year {
        Some(year) => period(year),
        None => (-1..=1).filter_map(|n| period(analysed.year() + n)).find(|p| p.last >= analysed),
    }
}

/// Periods written in `text`: a day (« 27 mai 2026 », « 27 mai », ISO,
/// `27/05/2026`), a month, a quarter or a half-year, with or without a year.
/// Figures OF a quarter (« résultats du T2 ») come out in the three months
/// after it; those of a month, during it or the month after. An exact day
/// still to come settles the vaguer words around it (« résultats semestriels
/// le 28 juillet »).
///
/// `None`: the text speaks of a moment we cannot place.
fn expected_periods(text: &str, analysed: NaiveDate) -> Option<Vec<Period>> {
    static PATTERNS: std::sync::OnceLock<[regex::Regex; 4]> = std::sync::OnceLock::new();
    let [dates, undated, inside, figures] = PATTERNS.get_or_init(|| {
        [
            concat!(
                r"(?P<iso>\d{4}-\d{2}-\d{2})",
                r"|(?P<d>\d{1,2})/(?P<m>\d{1,2})/(?P<y>\d{4})",
                r"|(?:(?P<day>\d{1,2})(?:er)?\s+)?\b(?P<month>janv(?:ier)?|fevr(?:ier)?|mars|avr(?:il)?|mai|juin|juil(?:let)?|aout|sept(?:embre)?|oct(?:obre)?|nov(?:embre)?|dec(?:embre)?)\b\.?(?:\s+(?P<year>\d{4}))?",
                r"|\b(?:(?P<short>[tqsh])\s?(?P<rank>\d)|(?P<ordinal>premier|1er|deuxieme|second|2e|2eme|2nd|troisieme|3e|3eme|quatrieme|4e|4eme)\s+(?P<long>trimestre|semestre))\b(?:\s+(?:de\s+)?(?P<of>\d{4}))?",
            ),
            r"\b(?:trimestre|semestre|trimestriel(?:le)?s?|semestriel(?:le)?s?|demain|cette semaine|ce mois|fin (?:de|du) mois|(?:semaine|mois) prochaine?|prochaine?s? (?:jour|semaine|mois|publication|resultat|chiffre)s?)\b",
            r"\b(?:au|en|courant|debut|fin|d'ici|pour le|cours du)\s*$",
            r"\b(?:resultats?|ventes?|chiffres?|publications?|comptes?|trafics?|activite)\b",
        ]
        .map(|p| regex::Regex::new(p).expect("expected period pattern"))
    });
    let folded = text.to_lowercase().replace(['é', 'è', 'ê'], "e").replace('û', "u").replace('’', "'");
    let number = |c: &regex::Captures, name: &str| c.name(name).and_then(|m| m.as_str().parse::<u32>().ok());
    let day = |date: Option<NaiveDate>| date.map(|d| Period { first: d, last: d });
    let (mut days, mut spans) = (Vec::new(), Vec::new());
    for c in dates.captures_iter(&folded) {
        let before = &folded[..c.get(0)?.start()];
        let of_figures = figures.is_match(&folded) && !inside.is_match(before);
        if let Some(iso) = c.name("iso") {
            days.push(day(NaiveDate::parse_from_str(iso.as_str(), "%Y-%m-%d").ok())?);
        } else if let (Some(d), Some(m), Some(y)) = (number(&c, "d"), number(&c, "m"), number(&c, "y")) {
            days.push(day(NaiveDate::from_ymd_opt(y as i32, m, d))?);
        } else if let Some(name) = c.name("month") {
            let month = MONTHS.iter().find(|(m, _)| name.as_str().starts_with(m))?.1;
            let year = number(&c, "year").map(|y| y as i32);
            match number(&c, "day") {
                Some(d) => days.push(next_period(year, analysed, |y| day(NaiveDate::from_ymd_opt(y, month, d)))?),
                None => spans.push(next_period(year, analysed, |y| months_from(y, month, if of_figures { 2 } else { 1 }))?),
            }
        } else {
            let half = c.name("short").or(c.name("long"))?.as_str().starts_with(['s', 'h']);
            let rank = number(&c, "rank").or_else(|| Some(match c.name("ordinal")?.as_str() {
                "premier" | "1er" => 1,
                "troisieme" | "3e" | "3eme" => 3,
                "quatrieme" | "4e" | "4eme" => 4,
                _ => 2,
            }))?;
            let (length, count) = if half { (6, 2) } else { (3, 4) };
            if !(1..=count).contains(&rank) {
                return None;
            }
            spans.push(next_period(number(&c, "of").map(|y| y as i32), analysed, |year| {
                let span = months_from(year, (rank - 1) * length + 1, length)?;
                if !of_figures {
                    return Some(span);
                }
                let first = span.last + Duration::days(1);
                Some(Period { first, last: first.checked_add_months(chrono::Months::new(3))? - Duration::days(1) })
            })?);
        }
    }
    if days.iter().any(|p| p.last >= analysed) {
        return Some(days);
    }
    days.extend(spans);
    (days.iter().any(|p| p.last >= analysed) || !undated.is_match(&folded)).then_some(days)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn day(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    fn card() -> Value {
        json!({
            "line_id": "position:AAA",
            "reanalyse_after": "2026-06-30",
            "catalyseurs": ["Résultats semestriels le 28 juillet 2026"],
            "analyse_complete": {
                "date": "2026-06-01", "run_id": "r1", "prix": 100.0, "devise": "EUR",
                "quantite": 10.0, "contexte": "ctx", "articles_vus": [],
            },
        })
    }

    fn price(value: f64) -> LinePrice {
        LinePrice { price: value, stale: false, currency: Some("EUR".into()) }
    }

    fn decide(card: &Value, edit: impl Fn(&mut LineToday)) -> Decision {
        let price = price(101.0);
        let mut line = LineToday {
            requested: false, price: Some(&price), quantity: Some(10.0), user_context: "ctx", date: day("2026-06-05"),
        };
        edit(&mut line);
        should_force_reanalyse(Some(card), &line)
    }

    fn reason(card: &Value, edit: impl Fn(&mut LineToday)) -> Option<FullReason> {
        match decide(card, edit) {
            Decision::Full(reason) => Some(reason),
            Decision::Keep { .. } => None,
        }
    }

    #[test]
    fn a_line_that_did_not_move_keeps_its_card() {
        let Decision::Keep { price_change_pct } = decide(&card(), |_| {}) else { panic!("kept") };
        assert!((price_change_pct - 1.0).abs() < 1e-9);
    }

    #[test]
    fn each_observable_change_means_a_full_analysis() {
        use FullReason::*;
        let c = card();
        assert_eq!(reason(&c, |l| l.requested = true), Some(Requested));
        assert_eq!(reason(&c, |l| l.date = day("2026-06-15")), None, "14 days");
        assert_eq!(reason(&c, |l| l.date = day("2026-06-16")), Some(TooOld), "15 days");
        assert_eq!(reason(&c, |l| l.date = day("2026-05-31")), Some(TooOld), "analysed in the future");
        assert_eq!(reason(&c, |l| l.quantity = Some(11.0)), Some(QuantityChanged));
        assert_eq!(reason(&c, |l| l.user_context = "other"), Some(UserContextChanged));
        let mut due = card();
        due["reanalyse_after"] = json!("2026-06-05");
        assert_eq!(reason(&due, |_| {}), Some(Due));
    }

    #[test]
    fn the_price_is_compared_with_the_last_full_analysis_from_three_percent() {
        for (value, kept) in [(102.9, true), (103.0, false), (97.1, true), (96.9, false)] {
            let p = price(value);
            let line = LineToday {
                requested: false, price: Some(&p), quantity: Some(10.0), user_context: "ctx", date: day("2026-06-05"),
            };
            let decision = should_force_reanalyse(Some(&card()), &line);
            assert_eq!(matches!(decision, Decision::Keep { .. }), kept, "{value}: {decision:?}");
        }
    }

    #[test]
    fn anything_unknown_means_a_full_analysis() {
        use FullReason::*;
        let without = |key: &str| {
            let mut c = card();
            c["analyse_complete"].as_object_mut().unwrap().remove(key);
            reason(&c, |_| {})
        };
        assert_eq!(without("date"), Some(NoFullAnalysis));
        assert_eq!(without("prix"), Some(PriceUnknown));
        assert_eq!(without("devise"), Some(PriceUnknown));
        assert_eq!(without("quantite"), Some(QuantityChanged));
        assert_eq!(without("contexte"), Some(UserContextChanged));
        let mut c = card();
        c.as_object_mut().unwrap().remove("reanalyse_after");
        assert_eq!(reason(&c, |_| {}), Some(Due));
        assert_eq!(reason(&json!({ "reanalyse_after": "2026-06-30" }), |_| {}), Some(NoFullAnalysis));
        assert_eq!(reason(&card(), |l| l.price = None), Some(PriceUnknown));
        assert_eq!(reason(&card(), |l| l.quantity = None), Some(QuantityChanged));
        for bad in [
            LinePrice { price: 100.0, stale: true, currency: Some("EUR".into()) },
            LinePrice { price: 100.0, stale: false, currency: Some("USD".into()) },
            LinePrice { price: 100.0, stale: false, currency: None },
        ] {
            let line = LineToday {
                requested: false, price: Some(&bad), quantity: Some(10.0), user_context: "ctx", date: day("2026-06-05"),
            };
            assert_eq!(should_force_reanalyse(Some(&card()), &line), Decision::Full(PriceUnknown), "{bad:?}");
        }
        let line = LineToday { requested: false, price: None, quantity: None, user_context: "", date: day("2026-06-05") };
        assert_eq!(should_force_reanalyse(None, &line), Decision::Full(NoFullAnalysis));
    }

    #[test]
    fn a_publication_expected_since_the_analysis_means_a_full_analysis() {
        let passed_on = |text: &str, today: &str| {
            let mut c = card();
            c["catalyseurs"] = json!([text]);
            publication_passed(&c, day("2026-06-01"), day(today))
        };
        for passed in [
            "Résultats le 3 juin 2026", "Assemblée générale du 4 juin", "Publication 2026-06-05",
            "Point d'activité le 02/06/2026", "Décision attendue en juin 2026", "Le 1er juin 2026",
            // Without a day, from the first possible one.
            "Décision en juin", "Ventes de mai", "Résultats du T1", "Résultats du premier trimestre 2026", "Contrats au T2",
            "Décision au deuxième trimestre", "Lancement au S1 2026",
            // A moment we cannot place.
            "Prochains résultats", "Résultats semestriels", "Croissance au prochain trimestre", "Décision la semaine prochaine",
            "Résultats le 31 juin 2026", "Résultats du T7",
        ] {
            assert!(passed_on(passed, "2026-06-05"), "{passed}");
            assert!(!passed_on(passed, "2026-06-01"), "same day as the analysis: {passed}");
        }
        for not_passed in [
            "Résultats le 28 juillet 2026", "Résultats du 12 mai 2026 solides", "AG le 12 mai",
            "Déploiement en août 2026", "Résultats en février", "Commandes au second semestre", "Résultats du T2 2026",
            "Résultats semestriels le 28 juillet 2026", "Résultats du T2 le 28 juillet", "Prévisions au T4",
            "Marge en hausse de 3 points", "Redressement sur plusieurs trimestres", "Une décision 2026 du régulateur",
        ] {
            assert!(!passed_on(not_passed, "2026-06-05"), "{not_passed}");
        }
        // The first possible day.
        for (text, first) in [
            ("Déploiement en août 2026", "2026-08-01"), ("Résultats en février", "2027-02-01"),
            ("Résultats du T2 2026", "2026-07-01"), ("Prévisions au T4", "2026-10-01"), ("Commandes au second semestre", "2026-07-01"),
        ] {
            assert!(passed_on(text, first), "{text}");
            assert!(!passed_on(text, &(day(first) - Duration::days(1)).to_string()), "{text}");
        }
        let mut c = card();
        c["reanalyse_reason"] = json!("Après les ventes du 4 juin 2026");
        assert_eq!(reason(&c, |_| {}), Some(FullReason::PublicationPassed));
    }
}
