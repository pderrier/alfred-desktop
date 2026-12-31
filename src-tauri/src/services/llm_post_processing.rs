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

use crate::card_figures::{order_price, LineFigures};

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
    let re = regex::Regex::new(
        r"(?i)\b(?:vendre|vente|c[ée]der|acheter|achat|renforcer|renforcement|all[ée]ger|all[ée]gement|buy|sell)\b[^\d.;]{0,24}?(\d{1,6})\s+(?:titres?|actions?|parts?|shares?)\b",
    )
    .ok()?;
    let qty: u64 = re.captures(rationale)?.get(1)?.as_str().parse().ok()?;
    (qty > 0).then_some(qty)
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

/// Apply the P2-7 backfill in place to a single action_immediate. `figures`
/// are those of the action's line: an amount of the rationale becomes the
/// limit price only when it is a price of that share (`order_price`).
///
/// - `quantity`, `limit_price` and `estimated_amount_eur` are filled when
///   missing, never overwritten — except a `limit_price` the rationale gives as
///   something else (« un apport de 101,35 € ») while it names the order's own
///   price: earlier versions took the first euro amount they met.
///
/// Returns `true` when at least one field was filled (for audit logging).
pub(crate) fn backfill_action_immediate(action: &mut Value, figures: &LineFigures) -> bool {
    let Some(obj) = action.as_object_mut() else {
        return false;
    };
    let mut mutated = false;
    let rationale = obj.get("rationale").and_then(|v| v.as_str()).unwrap_or("").to_string();

    // The order's share count, right after an order verb.
    if read_positive_number(obj.get("quantity")).is_none() {
        if let Some(qty) = extract_quantity_from_rationale(&rationale) {
            obj.insert("quantity".to_string(), json!(qty));
            mutated = true;
        }
    }
    let quantity = read_positive_number(obj.get("quantity"));
    let named = order_price(&rationale, quantity, figures);

    // An explicit MARKET order carries no limit price (the validator rejects
    // `price_limit_forbidden_for_market`): a price in its rationale is the
    // expected execution price, used for the amount estimate only.
    let is_market = obj
        .get("order_type")
        .and_then(|v| v.as_str())
        .is_some_and(|t| t.trim().eq_ignore_ascii_case("MARKET"));
    let limit = read_positive_number(obj.get("limit_price"));
    let misread = named.of_the_order && limit.is_some_and(|l| named.other_amounts.contains(&l) && named.price != Some(l));
    if !is_market && (obj.get("limit_price").is_none_or(Value::is_null) || misread) {
        if let Some(price) = named.price {
            obj.insert("limit_price".to_string(), json!(price));
            if misread {
                // Computed from the wrong price.
                obj.remove("estimated_amount_eur");
            }
            mutated = true;
        }
    }

    if obj.get("estimated_amount_eur").is_none_or(Value::is_null) {
        let price = read_positive_number(obj.get("limit_price")).or(named.price.filter(|_| is_market));
        if let (Some(p), Some(q)) = (price, quantity) {
            // Round to 2 decimals to avoid float artefacts in the JSON.
            let amount = (p * q * 100.0).round() / 100.0;
            obj.insert("estimated_amount_eur".to_string(), json!(amount));
            mutated = true;
        }
    }

    mutated
}

/// Apply `backfill_action_immediate` to every element of a JSON array, with
/// the figures `run_state` has of each line. Non-object elements are skipped.
/// Returns the number of actions that were mutated (for audit logging).
pub(crate) fn backfill_actions_immediates(actions: &mut Value, run_state: &Value) -> usize {
    let Some(arr) = actions.as_array_mut() else {
        return 0;
    };
    arr.iter_mut()
        .filter_map(|action| {
            let ticker = action.get("ticker").and_then(Value::as_str).unwrap_or_default().to_string();
            backfill_action_immediate(action, &LineFigures::of(run_state, &ticker)).then_some(())
        })
        .count()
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
            "EEE": quote(48.70),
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
