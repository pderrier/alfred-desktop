//! Text exchanged with the model, freed of zero-width characters.
//!
//! News titles and company names carry them (U+200C in Yahoo pages). The model
//! copies them into its cards, then notices and validates the same card again
//! only to remove them. They are removed from what it reads (collected news,
//! tool results) and from what it writes (tool arguments).

use serde_json::Value;

/// ZWSP, ZWNJ, ZWJ, word joiner, BOM.
const ZERO_WIDTH: [char; 5] = ['\u{200b}', '\u{200c}', '\u{200d}', '\u{2060}', '\u{feff}'];

/// The same characters as JSON escapes: a tool argument can itself be JSON
/// text (`recommendation`).
const ZERO_WIDTH_ESCAPES: &str = r"(?i)\\u(?:200[bcd]|2060|feff)";

/// `s` without zero-width characters, `None` when it has none.
fn stripped(s: &str) -> Option<String> {
    static ESCAPES: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let escapes = ESCAPES.get_or_init(|| regex::Regex::new(ZERO_WIDTH_ESCAPES).expect("valid pattern"));
    let escaped = s.contains("\\u") && escapes.is_match(s);
    if !escaped && !s.contains(ZERO_WIDTH) {
        return None;
    }
    let clean: String = s.chars().filter(|c| !ZERO_WIDTH.contains(c)).collect();
    Some(if escaped { escapes.replace_all(&clean, "").into_owned() } else { clean })
}

/// Remove zero-width characters from every string of `value` (object keys
/// excepted: they are ours).
pub(crate) fn strip_zero_width(value: &mut Value) {
    match value {
        Value::String(s) => {
            if let Some(clean) = stripped(s) {
                *s = clean;
            }
        }
        Value::Array(items) => items.iter_mut().for_each(strip_zero_width),
        Value::Object(map) => map.values_mut().for_each(strip_zero_width),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn zero_width_characters_leave_every_string_and_nothing_else_changes() {
        let mut value = json!({
            "title": "Acme\u{200c} \u{feff}publie\u{200b}",
            "articles": [{ "summary": "Marge\u{2060} en hausse", "score": 4 }],
            "recommendation": "{\"synthese\":\"L\\u200Ca th\\u00e8se\\ufeff tient\"}",
        });
        strip_zero_width(&mut value);
        assert_eq!(value, json!({
            "title": "Acme publie",
            "articles": [{ "summary": "Marge en hausse", "score": 4 }],
            "recommendation": "{\"synthese\":\"La th\\u00e8se tient\"}",
        }));
        assert_eq!(stripped("Société accentuée, 12,50 €"), None);
    }
}
