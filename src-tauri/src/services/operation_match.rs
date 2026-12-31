//! Which security a broker operation (Finary transaction / order) is about,
//! and what kind of operation it is.
//!
//! Finary rows rarely identify the security: most only carry a bank label,
//! `<OPERATION> - <SECURITY NAME>` (« ACHAT COMPTANT - TARVEL-BRISSAC »). A
//! structured identifier decides when there is one; otherwise the label's
//! security name is compared with the line's name, on whole words. Never on
//! substrings: a two-letter ticker is inside many other names, and inside
//! « PAIEMENT ».

use serde_json::Value;

/// Words that do not identify a company: legal forms, share classes, articles.
const NAME_NOISE: [&str; 36] = [
    "sa", "se", "nv", "plc", "inc", "spa", "ag", "ltd", "corp", "corporation", "co", "company",
    "group", "groupe", "holding", "holdings", "cie", "compagnie", "cl", "class", "ordinary",
    "share", "shares", "action", "actions", "adr", "ord", "the", "le", "la", "les", "de", "du",
    "des", "et", "and",
];

/// Words of the operation itself, for labels that do not separate it from the
/// security (« Achat 10 ACME »).
const OPERATION_WORDS: [&str; 16] = [
    "achat", "vente", "comptant", "etranger", "paiement", "coupon", "dividende", "dividendes",
    "taxe", "taxes", "transactions", "financieres", "frais", "commission", "ordre", "titres",
];

/// Shortest word allowed to match as the beginning of a longer one
/// (« Fuzion » / « FUZIONGROUP »).
const MIN_PREFIX_LEN: usize = 5;
/// Same, once another word of the name matches exactly: brokers abbreviate
/// (« BRISQUE MARIT » / « BRISQUE MARITIME »).
const MIN_ABBREVIATION_LEN: usize = 3;

/// Identity of the analysed line.
pub(crate) struct LineIdentity<'a> {
    pub ticker: &'a str,
    pub isin: &'a str,
    pub name: &'a str,
}

fn fold(c: char) -> char {
    match c {
        'à' | 'â' | 'ä' | 'á' => 'a',
        'é' | 'è' | 'ê' | 'ë' => 'e',
        'î' | 'ï' | 'í' => 'i',
        'ô' | 'ö' | 'ó' => 'o',
        'ù' | 'û' | 'ü' | 'ú' => 'u',
        'ç' => 'c',
        other => other,
    }
}

/// Lowercase words without accents nor punctuation.
fn words(text: &str) -> Vec<String> {
    text.to_lowercase()
        .chars()
        .map(fold)
        .collect::<String>()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(String::from)
        .collect()
}

fn name_words(text: &str) -> Vec<String> {
    words(text).into_iter().filter(|w| !NAME_NOISE.contains(&w.as_str())).collect()
}

fn same_word(a: &str, b: &str, min_prefix_len: usize) -> bool {
    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    short == long || (short.len() >= min_prefix_len && long.starts_with(short))
}

/// Same company: every word of the shorter name is in the longer one
/// (« ZQVM » / « ZQVM Moreau Hennequin »), or both are spelled the same once
/// joined (« Q D F » / « QDF »). Sharing a word is not enough: « Nor Fluide »
/// is not « Nor Transport ».
fn same_company(a: &[String], b: &[String]) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a.concat() == b.concat() {
        return true;
    }
    // Single letters (« A/S », « CL.B », « L'… ») carry no identity.
    let long_words = |all: &[String]| all.iter().filter(|w| w.len() > 1).cloned().collect::<Vec<_>>();
    let (a, b) = (long_words(a), long_words(b));
    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    let min_prefix_len =
        if short.iter().any(|w| long.contains(w)) { MIN_ABBREVIATION_LEN } else { MIN_PREFIX_LEN };
    !short.is_empty() && short.iter().all(|w| long.iter().any(|other| same_word(w, other, min_prefix_len)))
}

/// `(operation, security)` parts of a label; the operation is empty when the
/// label does not separate them.
fn split_label(label: &str) -> (&str, &str) {
    label.split_once(" - ").unwrap_or(("", label))
}

fn security_name_matches(security: &str, line: &LineIdentity) -> bool {
    let security: Vec<String> = name_words(security)
        .into_iter()
        .filter(|w| !OPERATION_WORDS.contains(&w.as_str()) && w.parse::<u64>().is_err())
        .collect();
    if same_company(&security, &name_words(line.name)) {
        return true;
    }
    // A ticker can be an ordinary word (« SUN », « OR »): it only counts when
    // it is all the label says about the security.
    !line.ticker.is_empty() && security == [words(line.ticker).concat()]
}

fn text_field<'a>(holder: Option<&'a Value>, key: &str) -> &'a str {
    holder.and_then(|h| h.get(key)).and_then(|v| v.as_str()).map(str::trim).unwrap_or("")
}

/// True when `operation` is about the line's security.
///
/// An ISIN on both sides decides alone. The same symbol matches; a different
/// one does not exclude (one security has a symbol per listing), the name
/// then decides.
pub(crate) fn operation_concerns(operation: &Value, line: &LineIdentity) -> bool {
    let security = operation.get("security");
    for holder in [security, Some(operation)] {
        let isin = text_field(holder, "isin");
        if !isin.is_empty() && !line.isin.is_empty() {
            return isin.eq_ignore_ascii_case(line.isin);
        }
    }
    let symbol_matches = [security, Some(operation)]
        .into_iter()
        .map(|holder| text_field(holder, "symbol"))
        .any(|symbol| !symbol.is_empty() && symbol.eq_ignore_ascii_case(line.ticker));
    if symbol_matches || security_name_matches(text_field(security, "name"), line) {
        return true;
    }
    ["name", "display_name", "simplified_name"].into_iter().any(|key| {
        let label = text_field(Some(operation), key);
        let isin_in_label = !line.isin.is_empty() && words(label).contains(&line.isin.to_lowercase());
        isin_in_label || security_name_matches(split_label(label).1, line)
    })
}

/// Kind of a transaction: `taxe`, `coupon`, `frais`, `remboursement`, `achat`
/// or `vente`, read from the operation part of its label. The sign of the
/// amount only decides when the label says nothing.
pub(crate) fn transaction_action(label: &str, value: f64) -> &'static str {
    let (operation, security) = split_label(label);
    let operation = words(if operation.is_empty() { security } else { operation });
    const KINDS: [(&str, &[&str]); 6] = [
        ("taxe", &["taxe", "taxes", "ttf"]),
        ("coupon", &["coupon", "coupons", "dividende", "dividendes"]),
        ("frais", &["frais", "commission", "commissions"]),
        ("remboursement", &["remboursement", "rbt"]),
        ("achat", &["achat"]),
        ("vente", &["vente"]),
    ];
    KINDS
        .into_iter()
        .find(|(_, keywords)| operation.iter().any(|w| keywords.contains(&w.as_str())))
        .map_or(if value > 0.0 { "vente" } else { "achat" }, |(kind, _)| kind)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn matches(label: &str, ticker: &str, name: &str) -> bool {
        operation_concerns(&json!({ "name": label }), &LineIdentity { ticker, isin: "FR0000000001", name })
    }

    #[test]
    fn names_match_on_whole_words_whatever_their_spelling() {
        for (label, ticker, name) in [
            ("ACHAT COMPTANT - TARVEL-BRISSAC", "TB", "Tarvel Brissac"),
            ("ACHAT COMPTANT - ZQVM", "ZQ", "ZQVM Moreau Hennéquin Lebrac SE"),
            ("ACHAT COMPTANT - QDF", "LUPO", "Q D F SA Ordinary Shares"),
            ("ACHAT ETRANGER - KARL FJORDHAL CL.B", "KFJ", "Karl Fjordhal A/S"),
            ("ACHAT COMPTANT - K9 FLANDRIA DIFFUSION", "KFT", "Flândria Diffusion"),
            ("VENTE COMPTANT - MALTIVOR BF", "MLV", "Maltivor Group"),
            ("ACHAT COMPTANT - GROUPE OSTWIL", "XOST", "Ostwil"),
            ("ACHAT COMPTANT - FUZIONGROUP", "FZ", "Fuzion"),
            ("COUPON - BRISQUE MARITIME", "", "BRISQUE MARIT EXEMPLE"),
            ("Achat 10 titres ACME", "ACM", "Acme Industries"),
            ("ACHAT COMPTANT - OLV", "OLV", "Olvane"),
            ("Achat 10 OLV", "OLV", "Olvane"),
        ] {
            assert!(matches(label, ticker, name), "{label} is {name}");
        }
    }

    #[test]
    fn another_security_never_matches() {
        for (label, ticker, name) in [
            ("ACHAT COMPTANT - TOBRIL", "OBR", "Obrecht Loisirs"),
            ("ACHAT COMPTANT - CAVERNELLI", "AV", "Avelange"),
            ("PAIEMENT DE COUPON - ENDRIL", "EM", "Eldor Matériaux SA"),
            ("ACHAT COMPTANT - NOR FLUIDE", "NOR", "Norbel SE"),
            ("ACHAT COMPTANT - NOR FLUIDE", "NT", "Nor Transport BVR"),
            ("ACHAT COMPTANT - GROUPE BELKRAM", "XOST", "Groupe Ostwil SA"),
            ("PAIEMENT DE COUPON", "QX", "QXA"),
            ("", "QX", ""),
        ] {
            assert!(!matches(label, ticker, name), "{label} is not {name}");
        }
    }

    #[test]
    fn a_structured_identifier_wins_over_the_label() {
        let line = LineIdentity { ticker: "ACM", isin: "US0000000001", name: "Acme" };
        let row = |security: Value| json!({ "name": "ACHAT COMPTANT - ACME", "security": security });
        assert!(!operation_concerns(&row(json!({ "isin": "US0000000002", "name": "Acme" })), &line));
        assert!(operation_concerns(&row(json!({ "isin": "us0000000001", "name": "Renamed" })), &line));
        assert!(operation_concerns(&json!({ "security": { "symbol": "acm", "name": "Renamed" } }), &line));
        assert!(operation_concerns(&json!({ "security": { "symbol": "0QZ", "name": "Acme Inc" } }), &line));
        assert!(operation_concerns(&json!({ "name": "Achat US0000000001" }), &line));
        // An order naming no security belongs to no line, ISIN known or not.
        let no_isin = LineIdentity { ticker: "ACM", isin: "", name: "Acme" };
        assert!(!operation_concerns(&json!({ "side": "buy", "quantity": 1.0 }), &no_isin));
    }

    #[test]
    fn action_comes_from_the_label_then_from_the_sign() {
        for (label, value, expected) in [
            ("PAIEMENT DE COUPON - ACME", 1.0, "coupon"),
            ("Détachement de coupon - ACME", 1.0, "coupon"),
            ("DIVIDENDE - ACME", 1.0, "coupon"),
            ("TAXE TRANSACTIONS FINANCIERES - ACME", -1.0, "taxe"),
            ("RBT DE CAPITAL/DISTRIB +VALUES - ACME", 1.0, "remboursement"),
            ("FRAIS ANNEE 2026", -1.0, "frais"),
            ("ACHAT COMPTANT - ACME", 1.0, "achat"),
            ("VENTE COMPTANT - ACME", -1.0, "vente"),
            ("SOUSCRIPTION - ACME", -1.0, "achat"),
            ("RACHAT H.BOURSE - ACME", 1.0, "vente"),
            ("SOUSCRIPTION - VENTE PRIVEE", -1.0, "achat"),
        ] {
            assert_eq!(transaction_action(label, value), expected, "{label}");
        }
    }
}
