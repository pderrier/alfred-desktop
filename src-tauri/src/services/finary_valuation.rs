//! EUR valuation of the raw Finary rows.
//!
//! Finary quotes a holding (`buying_price`, `current_price`, `current_value`,
//! `current_upnl`) in the SECURITY's currency (`security.currency.code`) and
//! gives the same amounts converted to the user's display currency in parallel
//! `display_*` fields (`security.display_currency.code`). Every position value
//! of the app is EUR (`POSITION_CURRENCY`), so this module is the only place
//! that reads those amounts:
//!
//! - [`value_security_row`]: EUR amounts of a securities row, or the
//!   unconverted marker when Finary gives no EUR conversion;
//! - [`merge_same_account_twins`]: one line per ISIN and account;
//! - [`account_eur_value`] / [`account_eur_gain`]: EUR totals of a holdings
//!   account, a loan counted as a debt;
//! - [`derive_eur_rates`] / [`check_spot_divergence`]: Finary's EUR price
//!   checked against the market spot, at the snapshot's own exchange rates;
//! - [`stamp_eur_amount`] / [`operation_amounts`]: EUR amount of the
//!   transactions and orders.

use std::collections::{BTreeMap, HashMap};

use serde_json::{json, Map, Value};

use crate::native_collection_helpers::{
    as_text, is_real_market_source, market_quote_currency, market_spot_price,
    unconverted_quote_currency, PositionDataIssue, POSITION_CURRENCY, UNCONVERTED_QUOTE_FIELD,
};

/// Position fields carrying the native quote of a foreign-currency line, next
/// to its EUR values (absent on EUR lines).
pub(crate) const QUOTE_CURRENCY_FIELD: &str = "devise_cotation";
pub(crate) const QUOTE_PRICE_FIELD: &str = "cours_devise_cotation";

/// Snapshot field: EUR value of one unit of each currency, derived from the
/// snapshot's own rows (`{ "EUR": 1.0, "USD": 0.94 }`). Finary only.
pub(crate) const EUR_RATES_FIELD: &str = "eur_rates";

/// Position field describing a gap between the Finary price and the market
/// spot ([`check_spot_divergence`]). Mirrored in `result-view-model.js`.
pub(crate) const SPOT_DIVERGENCE_FIELD: &str = "ecart_cours_marche";
/// Relative gap (to the Finary price) from which the line's price is in doubt.
pub(crate) const SPOT_DIVERGENCE_THRESHOLD: f64 = 0.25;

/// EUR amount stamped on a transaction / order stated in another currency.
const OPERATION_EUR_FIELD: &str = "value_eur";

fn finite(value: Option<&Value>) -> Option<f64> {
    value.and_then(|v| v.as_f64()).filter(|v| v.is_finite())
}

fn currency_code<'a>(holder: &'a Value, key: &str) -> Option<&'a str> {
    holder
        .get(key)
        .and_then(|c| c.get("code"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn is_position_currency(code: Option<&str>) -> bool {
    // An unstated currency has always been read as EUR.
    code.map_or(true, |code| code == POSITION_CURRENCY)
}

// ── Securities rows ─────────────────────────────────────────────────

/// Amounts of a securities row, all in one currency. `cost`, `gain` and
/// `gain_pct` are `None` together, when the buying price is unknown. The
/// default is a line without any amount.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct RowAmounts {
    pub cost: Option<f64>,
    pub price: f64,
    pub value: f64,
    pub gain: Option<f64>,
    pub gain_pct: Option<f64>,
}

impl RowAmounts {
    /// `amount(field)` reads a Finary amount field; a missing one is derived
    /// from the others (and from the quantity, when stated). Shares without a buying price (missing or 0) have
    /// an unknown cost, whatever gain comes with them.
    fn read(quantity: Option<f64>, amount: impl Fn(&str) -> Option<f64>, gain_pct: Option<f64>) -> Self {
        let cost = amount("buying_price").filter(|cost| *cost > 0.0 || quantity.is_some_and(|q| q <= 0.0));
        let value = amount("current_value")
            .unwrap_or_else(|| amount("current_price").unwrap_or(0.0) * quantity.unwrap_or(0.0));
        let price = amount("current_price")
            .unwrap_or(quantity.filter(|q| *q > 0.0).map_or(0.0, |q| value / q));
        let gain = cost.zip(amount("current_upnl").or_else(|| Some(value - cost? * quantity?))).map(|(_, gain)| gain);
        let gain_pct = cost.map(|cost| {
            gain_pct.unwrap_or(if cost > 0.0 { (price / cost - 1.0) * 100.0 } else { 0.0 })
        });
        Self { cost, price, value, gain, gain_pct }
    }
}

/// A securities row valued for the snapshot.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ValuedRow {
    /// EUR amounts — none (`RowAmounts::default`) when `unconverted`.
    pub eur: RowAmounts,
    /// `(currency, price)` of a line quoted in another currency than EUR.
    pub native_quote: Option<(String, f64)>,
    /// Finary gave no EUR conversion: the line has no EUR value.
    pub unconverted: bool,
}

impl ValuedRow {
    /// Additive position fields: native quote, unconverted marker.
    pub(crate) fn stamp(&self, position: &mut Value) {
        let (Some(object), Some((currency, price))) = (position.as_object_mut(), &self.native_quote) else {
            return;
        };
        object.insert(QUOTE_CURRENCY_FIELD.to_string(), json!(currency));
        object.insert(QUOTE_PRICE_FIELD.to_string(), json!(price));
        if self.unconverted {
            object.insert(UNCONVERTED_QUOTE_FIELD.to_string(), json!(currency));
        }
    }
}

/// EUR value of one unit of the row's security currency, from the row's own
/// native / display amounts. `None` when Finary does not display in EUR or
/// gives no usable pair.
fn row_eur_rate(row: &Value) -> Option<f64> {
    let security = row.get("security")?;
    if currency_code(security, "display_currency") != Some(POSITION_CURRENCY) {
        return None;
    }
    ["current_price", "current_value"].into_iter().find_map(|field| {
        let native = finite(row.get(field)).filter(|v| *v > 0.0)?;
        let eur = finite(row.get(format!("display_{field}"))).filter(|v| *v > 0.0)?;
        Some(eur / native)
    })
}

/// Value a `/users/me/securities` row in EUR. A display amount Finary left
/// out is converted at the row's own rate; without a rate the line is
/// unconverted — a native amount is never passed off as EUR.
pub(crate) fn value_security_row(row: &Value, quantity: Option<f64>) -> ValuedRow {
    let native_pct = finite(row.get("current_upnl_percent"));
    let native = RowAmounts::read(quantity, |field| finite(row.get(field)), native_pct);
    let currency = row.get("security").and_then(|s| currency_code(s, "currency"));
    let Some(currency) = currency.filter(|code| !is_position_currency(Some(code))) else {
        return ValuedRow { eur: native, native_quote: None, unconverted: false };
    };
    let native_quote = Some((currency.to_string(), native.price));
    let Some(rate) = row_eur_rate(row) else {
        return ValuedRow { eur: RowAmounts::default(), native_quote, unconverted: true };
    };
    let eur = RowAmounts::read(
        quantity,
        |field| {
            finite(row.get(format!("display_{field}")))
                .or_else(|| finite(row.get(field)).map(|native| native * rate))
        },
        finite(row.get("display_current_upnl_percent")).or(native_pct),
    );
    ValuedRow { eur, native_quote, unconverted: false }
}

/// Identity of the Finary account owning a securities row: its id, else its
/// slug, else its name (two accounts can share a display name).
pub(crate) fn row_account_identity(row: &Value) -> String {
    let Some(account) = row.get("account").or_else(|| row.get("bank_account")) else {
        return String::new();
    };
    ["id", "slug", "name"]
        .into_iter()
        .find_map(|key| match account.get(key) {
            Some(Value::String(s)) if !s.trim().is_empty() => Some(format!("{key}:{}", s.trim())),
            Some(Value::Number(n)) => Some(format!("{key}:{n}")),
            _ => None,
        })
        .unwrap_or_default()
}

// ── Same-ISIN twins ─────────────────────────────────────────────────

fn number(position: &Value, key: &str) -> f64 {
    finite(position.get(key)).unwrap_or(0.0)
}

/// Finary can return several rows for one ISIN of one account (one per
/// listing the shares went through). They are the same line: both resolve to
/// the same ticker, hence to the same `position:<TICKER>` line id.
///
/// An empty twin is dropped; two held rows are summed (cost weighted by
/// quantity, unknown as soon as one of them has none). `rows` = `(account
/// identity, position)`; rows without ISIN and rows of different accounts are
/// never merged, and a lone empty row is kept.
pub(crate) fn merge_same_account_twins(rows: Vec<(String, Value)>) -> Vec<Value> {
    let mut index_by_line: HashMap<(String, String), usize> = HashMap::new();
    let mut merged: Vec<Value> = Vec::with_capacity(rows.len());
    for (account, position) in rows {
        let isin = as_text(position.get("isin")).to_uppercase();
        if isin.is_empty() {
            merged.push(position);
            continue;
        }
        match index_by_line.get(&(account.clone(), isin.clone())) {
            Some(&index) => {
                crate::debug_log(&format!(
                    "finary_valuation: twin rows of {isin} in one account merged into one line"
                ));
                merged[index] = merge_twins(&merged[index], &position);
            }
            None => {
                index_by_line.insert((account, isin), merged.len());
                merged.push(position);
            }
        }
    }
    merged
}

fn merge_twins(a: &Value, b: &Value) -> Value {
    let empty = |row: &Value| finite(row.get("quantite")) == Some(0.0);
    if empty(b) {
        return a.clone();
    }
    if empty(a) {
        return b.clone();
    }
    let (qty_a, qty_b) = (number(a, "quantite"), number(b, "quantite"));
    let quantity_known = finite(a.get("quantite")).is_some() && finite(b.get("quantite")).is_some();
    // The larger row names the line (ticker, name).
    let (main, other) = if number(b, "valeur_actuelle") > number(a, "valeur_actuelle") { (b, a) } else { (a, b) };
    let mut line = main.clone();
    let quantity = qty_a + qty_b;
    let sum = |key: &str| number(a, key) + number(b, key);
    let per_share = |key: &str| {
        if quantity != 0.0 {
            (number(a, key) * qty_a + number(b, key) * qty_b) / quantity
        } else {
            0.0
        }
    };
    line["quantite"] = json!(quantity_known.then_some(quantity));
    // A line partly without EUR price has no EUR value as a whole.
    let unconverted = unconverted_quote_currency(a).or_else(|| unconverted_quote_currency(b));
    let amounts = if unconverted.is_some() {
        RowAmounts::default()
    } else {
        let value = sum("valeur_actuelle");
        let known = |key: &str| Some(finite(a.get(key))? + finite(b.get(key))?);
        let has_cost = |row: &Value| number(row, "prix_revient") > 0.0;
        let gain = known("plus_moins_value").filter(|_| has_cost(a) && has_cost(b));
        let cost = gain.map(|_| per_share("prix_revient"));
        RowAmounts {
            cost,
            price: if quantity != 0.0 { value / quantity } else { 0.0 },
            value,
            gain,
            gain_pct: gain.zip(cost).map(|(gain, cost)| gain / (cost * quantity) * 100.0),
        }
    };
    line["prix_revient"] = json!(amounts.cost);
    line["prix_actuel"] = json!(amounts.price);
    line["valeur_actuelle"] = json!(amounts.value);
    line["plus_moins_value"] = json!(amounts.gain);
    line["plus_moins_value_pct"] = json!(amounts.gain_pct);
    if let Some(object) = line.as_object_mut() {
        if let Some(currency) = unconverted {
            object.insert(UNCONVERTED_QUOTE_FIELD.to_string(), json!(currency));
        }
        // One native quote only when both listings quote in the same currency.
        if main.get(QUOTE_CURRENCY_FIELD) == other.get(QUOTE_CURRENCY_FIELD) {
            if object.contains_key(QUOTE_PRICE_FIELD) {
                object.insert(QUOTE_PRICE_FIELD.to_string(), json!(per_share(QUOTE_PRICE_FIELD)));
            }
        } else {
            object.remove(QUOTE_CURRENCY_FIELD);
            object.remove(QUOTE_PRICE_FIELD);
        }
    }
    line
}

// ── Finary price vs market spot ─────────────────────────────────────

/// EUR value of one unit of each currency quoted by the raw securities rows
/// (median over the rows; hidden accounts included: a rate is market data).
pub(crate) fn derive_eur_rates(securities: &[Value]) -> Value {
    let mut samples: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    for row in securities {
        let currency = row.get("security").and_then(|s| currency_code(s, "currency"));
        if let (Some(currency), Some(rate)) = (currency, row_eur_rate(row)) {
            samples.entry(currency.to_string()).or_default().push(rate);
        }
    }
    let mut rates = Map::new();
    for (currency, mut values) in samples {
        values.sort_by(f64::total_cmp);
        rates.insert(currency, json!(values[values.len() / 2]));
    }
    rates.insert(POSITION_CURRENCY.to_string(), json!(1.0));
    Value::Object(rates)
}

/// Rate of a market quote currency. Minor units (Yahoo `GBp`, `ZAc`, `ILA`)
/// use their major currency's rate / 100. `None` = no rate known.
fn eur_rate_of(rates: &Value, currency: &str) -> Option<f64> {
    let known = |code: &str| finite(rates.get(code)).filter(|rate| *rate > 0.0);
    known(currency).or_else(|| {
        let major = match currency {
            "GBp" | "GBX" => "GBP",
            "ZAc" => "ZAR",
            "ILA" => "ILS",
            _ => return None,
        };
        known(major).map(|rate| rate / 100.0)
    })
}

fn rounded(value: f64, digits: i32) -> f64 {
    let scale = 10f64.powi(digits);
    (value * scale).round() / scale
}

/// Compare the Finary EUR price of a held line with the market spot converted
/// at the snapshot's rates ([`EUR_RATES_FIELD`]). Beyond
/// [`SPOT_DIVERGENCE_THRESHOLD`] the line is marked [`SPOT_DIVERGENCE_FIELD`]
/// (read by the model in the position row and by the UI) and the issue to
/// record is returned.
///
/// Finary stays authoritative: no value is changed here, and the caller must
/// not re-value a diverging line from the spot. No rate, no stated spot
/// currency or no Finary price: no check.
pub(crate) fn check_spot_divergence(
    position: &mut Value,
    market: &Value,
    rates: Option<&Value>,
) -> Option<PositionDataIssue> {
    if !is_real_market_source(&as_text(market.get("source")))
        || unconverted_quote_currency(position).is_some()
        || number(position, "quantite") <= 0.0
    {
        return None;
    }
    let currency = market_quote_currency(market)?;
    let spot = market_spot_price(market)?;
    let market_eur = spot * eur_rate_of(rates?, currency)?;
    let finary_eur = Some(number(position, "prix_actuel")).filter(|price| *price > 0.0)?;
    if ((market_eur - finary_eur) / finary_eur).abs() <= SPOT_DIVERGENCE_THRESHOLD {
        return None;
    }
    let gap = json!({
        "prix_finary_eur": rounded(finary_eur, 4),
        "prix_marche_eur": rounded(market_eur, 4),
        "ratio_finary_sur_marche": rounded(finary_eur / market_eur, 2),
    });
    let mut marker = gap.clone();
    marker["note"] = json!(
        "Le cours Finary qui valorise la ligne (valeur, plus-value, poids) s'ecarte de plus de 25% du cours de marche converti en EUR : cours Finary peut-etre perime ou d'une autre place de cotation. Signale ce doute et ne fonde pas de decision sur la seule plus-value affichee."
    );
    position.as_object_mut()?.insert(SPOT_DIVERGENCE_FIELD.to_string(), marker);
    let mut extra = gap;
    extra["quote_currency"] = json!(currency);
    extra["spot_price"] = json!(spot);
    extra["position_currency"] = json!(POSITION_CURRENCY);
    Some(PositionDataIssue {
        reason: "spot_price_divergence",
        detail: "Finary price and market spot (converted to EUR) differ by more than 25% — Finary value kept",
        extra,
    })
}

// ── Cash ────────────────────────────────────────────────────────────

/// Currency of a `fiats[]` row: Finary states it as `fiat.code` (older
/// payloads: `currency.code`); unstated = EUR.
pub(crate) fn fiat_currency(fiat: &Value) -> &str {
    currency_code(fiat, "currency")
        .or_else(|| currency_code(fiat, "fiat"))
        .unwrap_or(POSITION_CURRENCY)
}

/// Balance of a `fiats[]` row, in its own currency.
pub(crate) fn fiat_amount(fiat: &Value) -> f64 {
    fiat.get("current_value")
        .or_else(|| fiat.get("amount"))
        .or_else(|| fiat.get("quantity"))
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0)
}

/// EUR cash of a holdings account. Other currencies are left out: their
/// balance is in local currency.
pub(crate) fn account_eur_cash(account: &Value) -> f64 {
    account
        .get("fiats")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter(|fiat| fiat_currency(fiat) == POSITION_CURRENCY)
        .map(fiat_amount)
        .sum()
}

// ── Holdings accounts ───────────────────────────────────────────────

/// A loan: Finary states its outstanding capital as a POSITIVE balance.
pub(crate) fn is_loan_account(account: &Value) -> bool {
    account.get("bank_account_type").and_then(|v| v.as_str()) == Some("loan")
        || account.get("loans").and_then(|v| v.as_array()).is_some_and(|loans| !loans.is_empty())
}

/// EUR amount of an account, from its `display_*` field: `balance` and `upnl`
/// are in the account's own currency. `legacy` is the EUR field older API
/// answers carried. `None` when Finary gives no EUR amount.
fn account_eur_amount(account: &Value, display: &str, legacy: &str) -> Option<f64> {
    finite(account.get(display))
        .filter(|_| is_position_currency(currency_code(account, "display_currency")))
        .or_else(|| finite(account.get(legacy)))
}

/// EUR value of a holdings account, negative for a debt. `None` = unknown.
pub(crate) fn account_eur_value(account: &Value) -> Option<f64> {
    let value = account_eur_amount(account, "display_balance", "total_value")?;
    Some(if is_loan_account(account) { -value.abs() } else { value })
}

/// Unrealised EUR gain of a holdings account (`None`: no securities, or no
/// EUR amount).
pub(crate) fn account_eur_gain(account: &Value) -> Option<f64> {
    account_eur_amount(account, "display_upnl", "total_gain")
}

// ── Transactions and orders ─────────────────────────────────────────

/// Currency the user displays Finary in (one per user, stated on every
/// security and account).
pub(crate) fn finary_display_currency<'a>(securities: &'a [Value], accounts: &'a [Value]) -> Option<&'a str> {
    securities
        .iter()
        .filter_map(|row| row.get("security"))
        .chain(accounts)
        .find_map(|holder| currency_code(holder, "display_currency"))
}

fn operation_currency(operation: &Value) -> Option<&str> {
    currency_code(operation, "currency")
        .or_else(|| operation.get("security").and_then(|s| currency_code(s, "currency")))
}

/// Stamp Finary's EUR conversion (`display_value`) as `value_eur` on a
/// transaction or order stated in another currency. EUR rows are unchanged.
pub(crate) fn stamp_eur_amount(operation: &mut Value, display_currency: Option<&str>) {
    if is_position_currency(operation_currency(operation)) || display_currency != Some(POSITION_CURRENCY) {
        return;
    }
    let Some(eur) = finite(operation.get("display_value")) else {
        return;
    };
    if let Some(object) = operation.as_object_mut() {
        object.insert(OPERATION_EUR_FIELD.to_string(), json!(eur));
    }
}

/// Amount fields of an operation whose amount in its own currency is
/// `native`: `amount_eur` for an EUR one; `amount_native` + `currency`, plus
/// `amount_eur` when Finary converted it, for any other.
pub(crate) fn operation_amounts(operation: &Value, native: f64) -> Map<String, Value> {
    let mut fields = Map::new();
    let currency = operation_currency(operation);
    if is_position_currency(currency) {
        fields.insert("amount_eur".to_string(), json!(native.abs()));
        return fields;
    }
    if let Some(eur) = finite(operation.get(OPERATION_EUR_FIELD)) {
        fields.insert("amount_eur".to_string(), json!(eur.abs()));
    }
    fields.insert("amount_native".to_string(), json!(native.abs()));
    fields.insert("currency".to_string(), json!(currency));
    fields
}

/// Prompt text of an activity item's amount: « 180€ », « 200 USD ».
pub(crate) fn activity_amount_text(item: &Value) -> String {
    match (finite(item.get("amount_eur")), finite(item.get("amount_native"))) {
        (None, Some(native)) => format!("{native:.0} {}", as_text(item.get("currency"))),
        (eur, _) => format!("{:.0}€", eur.unwrap_or(0.0)),
    }
}

/// Signed prompt text of a transaction's amount: « -100€ », « +820 JPY ».
pub(crate) fn transaction_amount_text(transaction: &Value) -> String {
    let native = number(transaction, "value");
    let currency = operation_currency(transaction);
    if is_position_currency(currency) {
        return format!("{native:+.0}€");
    }
    match finite(transaction.get(OPERATION_EUR_FIELD)) {
        Some(eur) => format!("{eur:+.0}€"),
        None => format!("{native:+.0} {}", currency.unwrap_or_default()),
    }
}

#[cfg(test)]
mod tests {
    //! Fictional fixtures: 1 MXN = 0.05 EUR, 1 USD = 0.9 EUR.
    use super::*;

    fn quoted(currency: &str, price: f64, eur: f64) -> Value {
        json!({
            "security": { "currency": { "code": currency }, "display_currency": { "code": "EUR" } },
            "current_price": price, "display_current_price": eur
        })
    }

    fn rates() -> Value {
        derive_eur_rates(&[
            quoted("USD", 100.0, 90.0),
            quoted("USD", 10.0, 9.0),
            quoted("USD", 10.0, 20.0), // one absurd row does not move the median
            quoted("MXN", 60.0, 3.0),
            quoted("GBP", 1.0, 1.2),
            json!({ "security": { "currency": { "code": "CHF" } }, "current_price": 5.0 }),
        ])
    }

    fn line(price: f64) -> Value {
        json!({ "ticker": "QRX", "resolved_symbol": "QRX", "quantite": 40.0, "prix_revient": 5.0,
            "prix_actuel": price, "valeur_actuelle": 40.0 * price })
    }

    fn spot(price: f64, currency: &str) -> Value {
        json!({ "prix_actuel": price, "currency": currency, "source": "yahoo:spot:resolved:QRX" })
    }

    #[test]
    fn eur_rates_come_from_the_rows_and_only_from_them() {
        let rates = rates();
        assert_eq!(rates["USD"], json!(0.9));
        assert_eq!(rates["MXN"], json!(0.05));
        assert_eq!(rates["EUR"], json!(1.0));
        assert!(rates.get("CHF").is_none(), "no conversion given, no rate");
        assert_eq!(derive_eur_rates(&[]), json!({ "EUR": 1.0 }));
    }

    #[test]
    fn diverging_spot_is_reported_with_both_eur_prices_and_never_overwrites() {
        // Finary 3 EUR (stale foreign listing), market 1.25 USD = 1.125 EUR.
        let mut pos = line(3.0);
        let issue = check_spot_divergence(&mut pos, &spot(1.25, "USD"), Some(&rates())).expect("divergence");
        assert_eq!(issue.reason, "spot_price_divergence");
        assert_eq!(issue.extra["prix_finary_eur"], json!(3.0));
        assert_eq!(issue.extra["prix_marche_eur"], json!(1.125));
        assert_eq!(issue.extra["ratio_finary_sur_marche"], json!(2.67));
        assert_eq!(issue.extra["quote_currency"], "USD");
        assert_eq!(issue.extra["spot_price"], json!(1.25));
        assert_eq!(pos[SPOT_DIVERGENCE_FIELD]["prix_marche_eur"], json!(1.125));
        assert!(pos[SPOT_DIVERGENCE_FIELD]["note"].is_string(), "self-explained to the model");
        assert_eq!(pos["prix_actuel"], json!(3.0), "Finary stays authoritative");
        assert_eq!(pos["valeur_actuelle"], json!(120.0));
    }

    #[test]
    fn divergence_threshold_applies_both_ways_and_to_minor_units() {
        let diverges = |finary: f64, market: Value| check_spot_divergence(&mut line(finary), &market, Some(&rates())).is_some();
        assert!(!diverges(3.0, spot(3.74, "EUR")), "+24.7%");
        assert!(diverges(3.0, spot(3.76, "EUR")), "+25.3%, EUR quote included");
        assert!(!diverges(3.0, spot(2.26, "EUR")));
        assert!(diverges(3.0, spot(2.24, "EUR")));
        assert!(!diverges(12.0, spot(1000.0, "GBp")), "1 000 pence = 10 GBP = 12 EUR");
        assert!(diverges(12.0, spot(2000.0, "GBp")));
    }

    #[test]
    fn no_divergence_check_without_a_rate_a_stated_currency_or_a_price() {
        let checked = |mut pos: Value, market: Value, rates: Option<Value>| {
            let issue = check_spot_divergence(&mut pos, &market, rates.as_ref());
            assert!(pos.get(SPOT_DIVERGENCE_FIELD).is_none());
            issue.is_some()
        };
        assert!(!checked(line(3.0), spot(90.0, "CHF"), Some(rates())), "no CHF rate: not a guess");
        assert!(!checked(line(3.0), spot(90.0, "EUR"), None), "no rates (CSV snapshot)");
        assert!(!checked(line(3.0), json!({ "prix_actuel": 90.0, "source": "x" }), Some(rates())));
        assert!(!checked(line(3.0), json!({ "prix_actuel": 90.0, "currency": "EUR", "source": "none" }), Some(rates())));
        assert!(!checked(line(0.0), spot(90.0, "EUR"), Some(rates())));
        let mut sold = line(3.0);
        sold["quantite"] = json!(0.0);
        assert!(!checked(sold, spot(90.0, "EUR"), Some(rates())), "nothing held, no value in doubt");
        let mut unconverted = line(3.0);
        unconverted[UNCONVERTED_QUOTE_FIELD] = json!("USD");
        assert!(!checked(unconverted, spot(90.0, "EUR"), Some(rates())));
    }

    #[test]
    fn a_line_partly_unconverted_has_no_eur_value() {
        let mut foreign = json!({ "ticker": "B", "isin": "US0000000001", "quantite": 2.0, "valeur_actuelle": 0.0 });
        foreign[UNCONVERTED_QUOTE_FIELD] = json!("USD");
        let eur = json!({ "ticker": "A", "isin": "US0000000001", "quantite": 1.0, "prix_actuel": 10.0, "valeur_actuelle": 10.0 });
        let merged = merge_same_account_twins(vec![("x".into(), eur), ("x".into(), foreign)]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0]["quantite"], json!(3.0));
        assert_eq!(unconverted_quote_currency(&merged[0]), Some("USD"));
        assert_eq!(merged[0]["valeur_actuelle"], json!(0.0));
    }

    #[test]
    fn foreign_operations_carry_finary_eur_amount_when_displayed_in_eur() {
        let usd = json!({ "currency": { "code": "USD" }, "value": -100.0, "display_value": -90.0 });
        let mut converted = usd.clone();
        stamp_eur_amount(&mut converted, Some("EUR"));
        assert_eq!(transaction_amount_text(&converted), "-90€");
        let mut other_display = usd.clone();
        stamp_eur_amount(&mut other_display, Some("USD"));
        assert_eq!(other_display, usd, "a USD display value is not EUR");
        assert_eq!(transaction_amount_text(&other_display), "-100 USD");
        let mut eur = json!({ "currency": { "code": "EUR" }, "value": 12.0, "display_value": 12.0 });
        let before = eur.clone();
        stamp_eur_amount(&mut eur, Some("EUR"));
        assert_eq!(eur, before);
        assert_eq!(transaction_amount_text(&eur), "+12€");
        assert_eq!(activity_amount_text(&json!({ "amount_eur": 180.0 })), "180€");
        assert_eq!(activity_amount_text(&json!({ "amount_native": 200.0, "currency": "USD" })), "200 USD");
    }

    #[test]
    fn display_currency_is_read_from_any_security_or_account() {
        let holder = json!({ "display_currency": { "code": "EUR" } });
        assert_eq!(finary_display_currency(&[json!({ "security": holder })], &[]), Some("EUR"));
        assert_eq!(finary_display_currency(&[json!({})], &[holder]), Some("EUR"));
        assert_eq!(finary_display_currency(&[], &[]), None);
    }
}
