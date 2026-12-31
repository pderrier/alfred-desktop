//! LLM response post-processing — shared guards for the MCP pipeline.
//!
//! The LLM produces per-line recommendations and `actions_immediates` arrays.
//! Two failure modes have been observed on real runs (see plan items P2-6 and
//! P2-7 in `docs/plans/po-plan-2026-05.md`):
//!
//! 1. **P2-6**: `signal=ACHAT` (or `RENFORCEMENT`) emitted while
//!    `analyse_fondamentale` is empty or contains "indisponible". The signal
//!    itself can be defensible (the LLM may be leaning on memory), but the
//!    `conviction` field does not surface the degraded data quality. We
//!    therefore stamp `data_quality="fundamentals_missing"` on the payload and
//!    downgrade `conviction` to `"degradee"` so the UI can render a visible
//!    warning badge.
//!
//! 2. **P2-7**: `actions_immediates[i].limit_price` and `estimated_amount_eur`
//!    are left `null` even though the `rationale` text mentions an explicit
//!    price (French decimal comma supported). The LLM provably _can_ fill
//!    them (lower-priority actions in the same run already do). We backfill
//!    via extraction (`card_figures::order_price`) so downstream consumers (CSV order export, Finary
//!    Orders integration) can rely on these fields being populated when the
//!    information exists.
//!
//! Both helpers are **pure** (no I/O), operate on `serde_json::Value` in
//! place, and never overwrite a field the LLM already populated correctly.
//! They are wired into `mcp_server::tool_validate_recommendation` (line
//! recommendations) and `mcp_server::tool_validate_synthesis` (synthesis
//! actions). The 2 LLM modes (codex / native) all funnel
//! through these two MCP tools, so a single call site enforces parity (see
//! `docs/llm-mode-parity-contract.md`).

use serde_json::{json, Value};

use crate::card_figures::{order_price, share_number, LineFigures, SHARE_COUNT};

// ── P2-6: data-quality guard for acquisition-class signals ───────────────────

/// Signals where lacking fresh fundamentals is a material concern.
/// `CONSERVER` and `SURVEILLANCE` are intentionally excluded: those tickers
/// already exist in the portfolio (or on the watch-list) without any new
/// commitment of capital, so a temporary fundamentals gap does not warrant a
/// conviction downgrade — surfacing it would just create noise.
fn is_acquisition_signal(signal: &str) -> bool {
    matches!(
        signal.to_ascii_uppercase().as_str(),
        "ACHAT" | "ACHAT_FORT" | "RENFORCEMENT"
    )
}

/// Returns `true` when `analyse_fondamentale` should be treated as missing.
/// The substring match for "indispon" catches both "indisponible" and the
/// plural "indisponibles" observed in real runs without requiring exact
/// formatting from the LLM. Accent-insensitive (the LLM sometimes drops the
/// é in run logs).
fn fundamentals_missing(rec: &Value) -> bool {
    let raw = rec.get("analyse_fondamentale").and_then(|v| v.as_str());
    match raw {
        None => true,
        Some(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return true;
            }
            let normalized = trimmed.to_ascii_lowercase();
            // Handles "ratios indisponibles", "données indisponibles",
            // "fondamentaux indisponibles", etc.
            normalized.contains("indispon")
        }
    }
}

/// Apply the P2-6 guard in place. Idempotent — calling twice is a no-op.
///
/// Mutates `rec` to:
/// - set `data_quality = "fundamentals_missing"` and
/// - downgrade `conviction` to `"degradee"` (regardless of the prior value),
///
/// _only_ when the recommendation is an acquisition-class signal AND the
/// fundamentals are missing. Other signals (CONSERVER, SURVEILLANCE, VENTE,
/// ALLEGEMENT) are left untouched — exits are already a defensive move and
/// don't need a "partial data" warning.
///
/// The original `signal` is never modified. The thesis may still be valid
/// (e.g. driven by memory + technical indicators); we only flag the data
/// quality so the UI can surface it.
///
/// Returns `true` when a downgrade occurred (for audit logging by callers).
pub fn enforce_data_quality_guards(rec: &mut Value) -> bool {
    let signal = rec
        .get("signal")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .unwrap_or_default();
    if !is_acquisition_signal(&signal) {
        return false;
    }
    if !fundamentals_missing(rec) {
        return false;
    }
    let Some(obj) = rec.as_object_mut() else {
        return false;
    };
    obj.insert(
        "data_quality".to_string(),
        Value::String("fundamentals_missing".to_string()),
    );
    obj.insert(
        "conviction".to_string(),
        Value::String("degradee".to_string()),
    );
    true
}

// ── P2-7: actions_immediates backfill ────────────────────────────────────────

/// Extract the order quantity from a rationale: the number of shares right
/// after an order verb (« Vendre 4 titres », « proposer à la vente 4 titres »,
/// « acheter 1 titre »). A share count NOT tied to an order verb (« Garder
/// 8 titres », « Conserver 10 titres ») is never taken — the quantity ends up
/// in an order e-mail, so a wrong number is worse than none.
fn extract_quantity_from_rationale(rationale: &str) -> Option<u64> {
    let re = regex::Regex::new(&format!(
        r"(?i)\b(?:vendre|vente|c[ée]der|acheter|achat|renforcer|renforcement|renfort|all[ée]ger|all[ée]gement|buy|sell)\b[^\d.;]{{0,24}}?({SHARE_COUNT})\s+(?:titres?|actions?|parts?|shares?)\b",
    ))
    .ok()?;
    // « Acheter 0 titre » says there is no such order.
    let count = re.captures_iter(rationale).filter_map(|c| share_number(&c[1])).map(|n| n as u64).find(|n| *n > 0);
    count
}

/// Returns the f64 value of a numeric field, accepting both JSON Number and
/// JSON String shapes ("12.50" is parsed). Returns `None` for null/missing/0.
fn read_positive_number(v: Option<&Value>) -> Option<f64> {
    let v = v?;
    let n = match v {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => s.replace(',', ".").parse::<f64>().ok()?,
        _ => return None,
    };
    if n.is_finite() && n > 0.0 {
        Some(n)
    } else {
        None
    }
}

/// `_source` of an order Alfred derived from a line's recommendation.
pub(crate) const DERIVED_ORDER: &str = "auto_from_recommendation";

fn is_derived(action: &Value) -> bool {
    action.get("_source").and_then(Value::as_str) == Some(DERIVED_ORDER)
}

/// Apply the P2-7 backfill in place to a single action_immediate. `figures`
/// are those of the action's line: an amount of the rationale becomes the
/// limit price only when it is a price of that share (`order_price`).
///
/// - `quantity`, `limit_price` and `estimated_amount_eur` are filled when
///   missing, never overwritten — except a `limit_price` the rationale gives as
///   something else (« un apport de 101,35 € ») while it names the order's own
///   price: earlier versions took the first euro amount they met.
/// - `order_type`: a text that depends on a price is never a market order. The
///   order becomes LIMIT, without `limit_price` when none can be read.
/// - an order Alfred derived himself has no other source than its text: price
///   and type are read again from it.
///
/// Returns `true` when at least one field changed (for audit logging).
pub(crate) fn backfill_action_immediate(action: &mut Value, figures: &LineFigures) -> bool {
    let derived = is_derived(action);
    let before = action.clone();
    let Some(obj) = action.as_object_mut() else {
        return false;
    };
    let rationale = obj.get("rationale").and_then(|v| v.as_str()).unwrap_or("").to_string();

    // The order's share count, right after an order verb.
    if read_positive_number(obj.get("quantity")).is_none() {
        if let Some(qty) = extract_quantity_from_rationale(&rationale) {
            obj.insert("quantity".to_string(), json!(qty));
        }
    }
    let quantity = read_positive_number(obj.get("quantity"));
    let named = order_price(&rationale, quantity, figures);
    let limit = read_positive_number(obj.get("limit_price"));
    let stated = obj.get("order_type").or_else(|| obj.get("orderType")).and_then(Value::as_str).unwrap_or("").trim().to_uppercase();

    // A MARKET order carries no limit price (the validator rejects
    // `price_limit_forbidden_for_market`): a price in its rationale is the
    // expected execution price, used for the amount estimate only.
    let is_market = match named.price {
        Some(_) => stated == "MARKET" && !derived && !named.limited,
        None if derived => !named.conditional,
        None => stated == "MARKET" && !named.conditional,
    };
    let order_type = if is_market {
        Some("MARKET")
    } else if derived || stated == "MARKET" || (stated != "LIMIT" && limit.is_none() && named.conditional) {
        Some("LIMIT")
    } else {
        None
    };
    if let Some(order_type) = order_type.filter(|t| *t != stated) {
        obj.remove("orderType");
        obj.insert("order_type".to_string(), json!(order_type));
    }

    let misread = named.of_the_order && limit.is_some_and(|l| named.other_amounts.contains(&l) && named.price != Some(l));
    if derived || (!is_market && (obj.get("limit_price").is_none_or(Value::is_null) || misread)) {
        let price = if derived { named.price } else { named.price.or(limit) };
        if price != limit {
            obj.insert("limit_price".to_string(), json!(price));
            if limit.is_some() {
                // Computed from the wrong price.
                obj.remove("estimated_amount_eur");
            }
        }
    }

    if obj.get("estimated_amount_eur").is_none_or(Value::is_null) {
        let price = read_positive_number(obj.get("limit_price")).or(named.price.filter(|_| is_market));
        if let (Some(p), Some(q)) = (price, quantity) {
            // Round to 2 decimals to avoid float artefacts in the JSON.
            let amount = (p * q * 100.0).round() / 100.0;
            obj.insert("estimated_amount_eur".to_string(), json!(amount));
        }
    }

    *action != before
}

/// A derived order whose text depends on a price nobody can read: the line's
/// card tells the advice, there is no order to propose.
pub(crate) fn is_unpriced_derived_order(action: &Value) -> bool {
    is_derived(action)
        && action.get("order_type").and_then(Value::as_str) == Some("LIMIT")
        && read_positive_number(action.get("limit_price")).is_none()
}

/// Apply `backfill_action_immediate` to every element of a JSON array, with
/// the figures `run_state` has of each line, and drop the derived orders left
/// without a price they need. Returns the number of actions that changed (for
/// audit logging).
pub(crate) fn backfill_actions_immediates(actions: &mut Value, run_state: &Value) -> usize {
    let Some(arr) = actions.as_array_mut() else {
        return 0;
    };
    let changed = arr
        .iter_mut()
        .filter_map(|action| {
            let ticker = action.get("ticker").and_then(Value::as_str).unwrap_or_default().to_string();
            backfill_action_immediate(action, &LineFigures::of(run_state, &ticker)).then_some(())
        })
        .count();
    arr.retain(|action| !is_unpriced_derived_order(action));
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Share prices of the actions below.
    fn run() -> Value {
        let quote = |price: f64| json!({ "prix_actuel": price, "currency": "EUR" });
        json!({ "market": {
            "AAA": quote(75.0), "OVH": quote(12.0), "MC": quote(142.0), "STMPA": quote(36.0), "ASML": quote(580.0),
            "ALDNX": quote(9.0), "ALHAF": quote(142.0), "BBB": quote(50.0), "CCC": quote(120.0), "DDD": quote(28.0),
            "EEE": quote(48.70), "TINY": quote(0.2463),
        } })
    }

    fn fill(action: &mut Value) -> bool {
        let ticker = action["ticker"].as_str().unwrap_or_default().to_string();
        backfill_action_immediate(action, &LineFigures::of(&run(), &ticker))
    }

    /// The amount to bring in was taken for the price of the order.
    #[test]
    fn the_first_euro_amount_is_not_the_limit_price() {
        let rationale = "Dès un apport d'au moins 101,35 €, acheter 3 titres à 48,70 € maximum.";
        let mut action = json!({ "ticker": "EEE", "action": "RENFORCEMENT", "limit_price": null, "rationale": rationale });
        assert!(fill(&mut action));
        assert_eq!((&action["limit_price"], &action["quantity"]), (&json!(48.70), &json!(3)));
        assert_eq!(action["estimated_amount_eur"], json!(146.10));
        // A run saved with the wrong price is shown with the right one.
        let mut saved = json!({ "ticker": "EEE", "order_type": "LIMIT", "limit_price": 101.35, "quantity": 3,
            "estimated_amount_eur": 304.05, "rationale": rationale });
        assert!(fill(&mut saved));
        assert_eq!((&saved["limit_price"], &saved["estimated_amount_eur"]), (&json!(48.70), &json!(146.10)));
        assert!(!fill(&mut saved), "idempotent");
        // No price at all rather than the amount.
        let mut amount = json!({ "ticker": "EEE", "action": "RENFORCEMENT", "limit_price": null, "rationale": "Investir 101,35 € puis attendre." });
        assert!(!fill(&mut amount));
        assert!(amount["limit_price"].is_null());
    }

    /// Run 01a2b270f2fd: a MARKET action whose rationale names a price got a
    /// `limit_price` backfilled → `price_limit_forbidden_for_market`.
    #[test]
    fn backfill_never_adds_limit_price_to_explicit_market_order() {
        let mut action = json!({
            "ticker": "AAA", "action": "VENTE", "order_type": "MARKET",
            "limit_price": null, "quantity": 5, "estimated_amount_eur": null,
            "rationale": "Vendre 5 titres vers 75,00 EUR"
        });
        fill(&mut action);
        assert!(action["limit_price"].is_null(), "MARKET keeps no limit price: {action}");
        assert_eq!(action["estimated_amount_eur"], json!(375.0), "estimate from rationale price");
    }

    /// Selling « à cours limité » at the market price is another order.
    #[test]
    fn a_text_that_depends_on_a_price_is_never_a_market_order() {
        let order = |order_type: Value, rationale: &str| {
            let mut action = json!({ "ticker": "EEE", "action": "VENTE", "order_type": order_type, "limit_price": null, "quantity": 3, "rationale": rationale });
            fill(&mut action);
            assert!(!fill(&mut action), "idempotent: {action}");
            (action["order_type"].clone(), action["limit_price"].clone())
        };
        let unpriced = (json!("LIMIT"), Value::Null);
        for text in ["Vendre 3 titres à cours limité de 52 USD", "Vendre 3 titres à cours limité", "Vendre à 50 € ou à 55 €", "Vendre à cours limité de 120 €"] {
            for order_type in [json!("MARKET"), json!("LIMIT"), Value::Null] {
                assert_eq!(order(order_type, text), unpriced, "{text}");
            }
        }
        // The text names its limit: that is the order.
        assert_eq!(order(json!("MARKET"), "Vendre 3 titres à cours limité de 50 €"), (json!("LIMIT"), json!(50.0)));
        assert_eq!(order(json!("LIMIT"), "Vendre 3 titres"), unpriced, "a limit order stays one");
        assert_eq!(order(json!("MARKET"), "Vendre 3 titres : potentiel limité"), (json!("MARKET"), Value::Null));
    }

    /// Orders derived by earlier versions are read again from their text.
    #[test]
    fn a_saved_derived_order_is_read_again() {
        let saved = |ticker: &str, limit: Value, text: &str| json!({ "ticker": ticker, "action": "VENTE", "order_type": "MARKET",
            "limit_price": limit, "quantity": 3, "estimated_amount_eur": null, "rationale": text, "_source": DERIVED_ORDER });
        let mut actions = json!([
            saved("EEE", json!(101.35), "Dès un apport d'au moins 101,35 €, acheter 3 titres à 48,70 € maximum."),
            saved("EEE", Value::Null, "Vendre 3 titres, limite à fixer"),
            saved("EEE", json!(90.0), "Investir 90 € au marché"),
        ]);
        backfill_actions_immediates(&mut actions, &run());
        let left: Vec<_> = actions.as_array().unwrap().iter().map(|a| (a["order_type"].clone(), a["limit_price"].clone())).collect();
        assert_eq!(left, [(json!("LIMIT"), json!(48.70)), (json!("MARKET"), Value::Null)]);
    }

    #[test]
    fn a_share_count_is_read_as_people_write_it() {
        for (text, expected) in [
            ("Vendre 7 000 titres", Some(7000)),
            ("Acheter 0 titre. Placer un ordre limite de vente de 2 titres", Some(2)),
            ("Placer un ordre limite de renfort de 2 titres", Some(2)),
            ("Vendre 0,45 titre", None),
            ("Acheter 0 titre", None),
        ] {
            assert_eq!(extract_quantity_from_rationale(text), expected, "{text}");
        }
    }

    #[test]
    fn the_amount_of_a_price_under_a_cent_is_exact() {
        let mut action = json!({ "ticker": "TINY", "action": "VENTE", "limit_price": null, "rationale": "Vendre 400 titres à 0,2417 €" });
        assert!(fill(&mut action));
        assert_eq!((&action["limit_price"], &action["estimated_amount_eur"]), (&json!(0.2417), &json!(96.68)));
    }

    // ── P2-6 ─────────────────────────────────────────────────────────────

    #[test]
    fn data_quality_downgrade_when_acquisition_signal_lacks_fundamentals() {
        let mut rec = json!({
            "ticker": "ASML",
            "signal": "ACHAT",
            "conviction": "moderee",
            "analyse_fondamentale": "ratios indisponibles dans le run",
        });
        let mutated = enforce_data_quality_guards(&mut rec);
        assert!(mutated, "guard must report a mutation");
        assert_eq!(rec["signal"], json!("ACHAT"), "signal must not change");
        assert_eq!(rec["conviction"], json!("degradee"));
        assert_eq!(rec["data_quality"], json!("fundamentals_missing"));
    }

    #[test]
    fn data_quality_downgrade_when_renforcement_signal_lacks_fundamentals() {
        let mut rec = json!({
            "signal": "RENFORCEMENT",
            "conviction": "forte",
            "analyse_fondamentale": "",
        });
        let mutated = enforce_data_quality_guards(&mut rec);
        assert!(mutated);
        assert_eq!(rec["signal"], json!("RENFORCEMENT"));
        assert_eq!(rec["conviction"], json!("degradee"));
        assert_eq!(rec["data_quality"], json!("fundamentals_missing"));
    }

    #[test]
    fn data_quality_downgrade_skips_conserver_signal() {
        let mut rec = json!({
            "signal": "CONSERVER",
            "conviction": "moderee",
            "analyse_fondamentale": "ratios indisponibles dans le run",
        });
        let mutated = enforce_data_quality_guards(&mut rec);
        assert!(!mutated, "CONSERVER must not be downgraded");
        assert_eq!(rec["conviction"], json!("moderee"));
        assert!(rec.get("data_quality").is_none());
    }

    #[test]
    fn data_quality_downgrade_skips_surveillance_signal() {
        let mut rec = json!({
            "signal": "SURVEILLANCE",
            "conviction": "faible",
            "analyse_fondamentale": null,
        });
        let mutated = enforce_data_quality_guards(&mut rec);
        assert!(!mutated, "SURVEILLANCE must not be downgraded");
        assert_eq!(rec["conviction"], json!("faible"));
    }

    #[test]
    fn data_quality_no_op_when_fundamentals_present() {
        let mut rec = json!({
            "signal": "ACHAT",
            "conviction": "forte",
            "analyse_fondamentale": "PER 14.2 ROE 18% marge nette 22%",
        });
        let mutated = enforce_data_quality_guards(&mut rec);
        assert!(!mutated);
        assert_eq!(rec["conviction"], json!("forte"));
        assert!(rec.get("data_quality").is_none());
    }

    #[test]
    fn data_quality_idempotent_on_second_call() {
        let mut rec = json!({
            "signal": "ACHAT",
            "conviction": "moderee",
            "analyse_fondamentale": "indisponibles",
        });
        let first = enforce_data_quality_guards(&mut rec);
        let second = enforce_data_quality_guards(&mut rec);
        assert!(first);
        // Second call still downgrades — but the output is the same. The
        // contract is "post-condition stable", not "first call only".
        assert!(second);
        assert_eq!(rec["conviction"], json!("degradee"));
        assert_eq!(rec["data_quality"], json!("fundamentals_missing"));
    }

    #[test]
    fn data_quality_no_op_when_signal_field_missing() {
        let mut rec = json!({
            "analyse_fondamentale": "indisponibles",
        });
        let mutated = enforce_data_quality_guards(&mut rec);
        assert!(!mutated, "missing signal must not trigger a downgrade");
    }

    // ── P2-7 ─────────────────────────────────────────────────────────────

    #[test]
    fn actions_immediates_backfill_limit_price_from_rationale_french_comma() {
        let mut action = json!({
            "ticker": "OVH",
            "action": "VENTE",
            "quantity": 10,
            "rationale": "Vendre 10 titres OVH a 12,09 EUR",
            "limit_price": null,
            "estimated_amount_eur": null,
        });
        let mutated = fill(&mut action);
        assert!(mutated);
        assert_eq!(action["limit_price"], json!(12.09));
        // estimated_amount_eur is back-derived from price × qty
        assert_eq!(action["estimated_amount_eur"], json!(120.90));
    }

    #[test]
    fn actions_immediates_backfill_limit_price_from_rationale_decimal_point() {
        let mut action = json!({
            "ticker": "MC",
            "action": "ACHAT",
            "quantity": 5,
            "rationale": "Acheter 5 a 142.50 EUR",
            "limit_price": null,
        });
        let mutated = fill(&mut action);
        assert!(mutated);
        assert_eq!(action["limit_price"], json!(142.50));
    }

    #[test]
    fn actions_immediates_backfill_limit_price_supports_euro_symbol() {
        let mut action = json!({
            "ticker": "STMPA",
            "action": "ALLEGEMENT",
            "quantity": 4,
            "rationale": "Allegement a 35,75€ pour securiser les gains",
            "limit_price": null,
        });
        let mutated = fill(&mut action);
        assert!(mutated);
        assert_eq!(action["limit_price"], json!(35.75));
    }

    #[test]
    fn actions_immediates_backfill_estimated_amount_eur_when_price_and_qty_present() {
        let mut action = json!({
            "ticker": "ASML",
            "action": "ACHAT",
            "quantity": 10,
            "limit_price": 12.09,
            "rationale": "Acheter 10 titres",
            "estimated_amount_eur": null,
        });
        let mutated = fill(&mut action);
        assert!(mutated);
        assert_eq!(action["estimated_amount_eur"], json!(120.90));
    }

    #[test]
    fn actions_immediates_no_overwrite_when_already_populated() {
        let mut action = json!({
            "ticker": "OVH",
            "action": "VENTE",
            "quantity": 10,
            "limit_price": 11.50,
            "estimated_amount_eur": 115.00,
            "rationale": "Vendre 10 titres OVH a 12,09 EUR",
        });
        let mutated = fill(&mut action);
        assert!(!mutated, "must not overwrite populated fields");
        assert_eq!(action["limit_price"], json!(11.50));
        assert_eq!(action["estimated_amount_eur"], json!(115.00));
    }

    #[test]
    fn actions_immediates_leaves_null_when_no_price_in_rationale() {
        let mut action = json!({
            "ticker": "ALDNX",
            "action": "VENTE",
            "quantity": 3,
            "rationale": "Surveiller le titre, sortie programmee",
            "limit_price": null,
            "estimated_amount_eur": null,
        });
        let mutated = fill(&mut action);
        assert!(!mutated, "no price in rationale → no backfill");
        assert!(action["limit_price"].is_null());
        assert!(action["estimated_amount_eur"].is_null());
    }

    #[test]
    fn actions_immediates_skips_estimated_amount_when_quantity_missing() {
        let mut action = json!({
            "ticker": "ASML",
            "action": "ACHAT",
            "rationale": "Acheter au cours de 580,40 EUR",
            "limit_price": null,
            "estimated_amount_eur": null,
            // quantity intentionally missing
        });
        let mutated = fill(&mut action);
        // limit_price fills, estimated_amount_eur can't (no qty)
        assert!(mutated);
        assert_eq!(action["limit_price"], json!(580.40));
        assert!(action["estimated_amount_eur"].is_null());
    }

    #[test]
    fn actions_immediates_array_backfill_counts_mutations() {
        let mut actions = json!([
            {
                "ticker": "OVH",
                "action": "VENTE",
                "quantity": 10,
                "rationale": "Vendre 10 titres OVH a 12,09 EUR",
                "limit_price": null,
            },
            {
                "ticker": "ALHAF",
                "action": "ACHAT",
                "quantity": 5,
                "limit_price": 142.50,
                "estimated_amount_eur": 712.50,
                "rationale": "Acheter 5 a 142.50 EUR",
            },
            {
                "ticker": "STMPA",
                "action": "ALLEGEMENT",
                "quantity": 4,
                "rationale": "Allegement a 35,75 EUR",
                "limit_price": null,
            },
        ]);
        let count = backfill_actions_immediates(&mut actions, &run());
        assert_eq!(count, 2, "only OVH and STMPA should mutate; ALHAF was complete");
        assert_eq!(actions[0]["limit_price"], json!(12.09));
        assert_eq!(actions[1]["limit_price"], json!(142.50));
        assert_eq!(actions[2]["limit_price"], json!(35.75));
        assert_eq!(actions[2]["estimated_amount_eur"], json!(143.00));
    }

    /// Rationale shapes observed on real runs (fictional values): the order
    /// quantity sits right after the order verb; the « Garder / Conserver
    /// N titres » tail never wins.
    #[test]
    fn actions_immediates_backfill_quantity_from_order_verb_only() {
        let mut actions = json!([
            { "ticker": "AAA", "action": "ALLEGEMENT", "order_type": "LIMIT", "limit_price": 30.5,
              "rationale": "Proposer à la vente 3 titres à cours limité de 30,50 € minimum, soit 91,50 € brut à cette limite. Garder 9 titres." },
            { "ticker": "BBB", "action": "ALLEGEMENT", "limit_price": 50.0,
              "rationale": "Vendre 5 titres à cours limité de 50,00 € minimum, soit 250,00 € bruts si exécuté à cette limite. Conserver 15 titres." },
            { "ticker": "CCC", "action": "ACHAT", "limit_price": 120.0,
              "rationale": "Après stabilisation autour de 120 € et confirmation d’une croissance supérieure à 5 %, acheter 2 titres à cours limité à 120 €, soit 240 € maximum hors frais. Sinon 0 €." },
            { "ticker": "DDD", "action": "ALLEGEMENT", "limit_price": 28.0,
              "rationale": "Garder 10 titres, alléger plus tard si le cours dépasse 30 €." },
        ]);
        backfill_actions_immediates(&mut actions, &run());
        assert_eq!(actions[0]["quantity"], json!(3));
        assert_eq!(actions[0]["estimated_amount_eur"], json!(91.5));
        assert_eq!(actions[1]["quantity"], json!(5));
        assert_eq!(actions[1]["estimated_amount_eur"], json!(250.0));
        assert_eq!(actions[2]["quantity"], json!(2));
        assert!(actions[3].get("quantity").is_none(), "no share count after an order verb → no quantity");
        // Never overwrites a model-supplied quantity.
        let mut explicit = json!({ "quantity": 2, "limit_price": 10.0, "rationale": "Vendre 4 titres" });
        fill(&mut explicit);
        assert_eq!(explicit["quantity"], json!(2));
    }
}
