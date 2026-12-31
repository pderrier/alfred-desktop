use std::{collections::HashSet, env};

use anyhow::Result;
use regex::Regex;
use serde_json::{json, Map, Value};

pub(crate) type HttpRequestFn =
    fn(&str, &str, u16, &str, Option<&str>, Option<u64>) -> Result<Value>;

pub(crate) fn as_text(value: Option<&Value>) -> String {
    value.and_then(|v| v.as_str()).unwrap_or_default().trim().to_string()
}

/// Compute a portfolio weight percentage with 1-decimal rounding.
///
/// Single source of truth for the `value / total * 100` formula used in
/// multiple call sites (top_positions_for, attach_weight_fields, etc.).
/// Returns `0.0` when `total <= 0.0` so the math never panics on empty or
/// uninitialised portfolios.
///
/// P1-61 — factorised out of `top_positions_for` to be reusable by the
/// per-recommendation enrichment pass without duplicating the formula.
pub(crate) fn compute_weight_pct(value: f64, total: f64) -> f64 {
    if total <= 0.0 {
        return 0.0;
    }
    let raw = (value / total) * 100.0;
    (raw * 10.0).round() / 10.0
}

pub(crate) fn as_array<'a>(value: Option<&'a Value>) -> &'a [Value] {
    value.and_then(|v| v.as_array()).map(Vec::as_slice).unwrap_or(&[])
}

pub(crate) fn normalize_ticker(raw: Option<&Value>) -> String {
    as_text(raw).to_uppercase()
}

pub(crate) fn to_number(raw: Option<&Value>) -> f64 {
    raw.and_then(|v| v.as_f64())
        .or_else(|| raw.and_then(|v| v.as_i64()).map(|v| v as f64))
        .or_else(|| raw.and_then(|v| v.as_u64()).map(|v| v as f64))
        .unwrap_or(0.0)
}

pub(crate) fn percent_encode_component(raw: &str) -> String {
    let mut out = String::new();
    for byte in raw.as_bytes() {
        match *byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char)
            }
            b' ' => out.push_str("%20"),
            other => out.push_str(&format!("%{:02X}", other)),
        }
    }
    out
}

pub(crate) fn resolve_enrichment_base_url() -> String {
    env::var("ALFRED_ENRICHMENT_API_URL")
        .or_else(|_| env::var("ALFRED_ENRICHMENT_BASE_URL"))
        .unwrap_or_else(|_| "http://127.0.0.1:4402".to_string())
        .trim()
        .trim_end_matches('/')
        .to_string()
}


pub(crate) fn request_json_from_url(
    method: &str,
    url: &str,
    body: Option<&str>,
    timeout_ms: Option<u64>,
    request_fn: HttpRequestFn,
) -> Result<Value> {
    let (host, port, path) = crate::local_http::parse_http_url(url)?;
    request_fn(method, &host, port, &path, body, timeout_ms)
}

pub(crate) fn resolve_source_current_price(row: &Value) -> Option<f64> {
    let direct = row.get("prix_actuel").and_then(|v| v.as_f64());
    if matches!(direct, Some(value) if value > 0.0) {
        return direct;
    }
    let qty = row.get("quantite").and_then(|v| v.as_f64());
    let current_value = row.get("valeur_actuelle").and_then(|v| v.as_f64());
    if let (Some(quantity), Some(value)) = (qty, current_value) {
        if quantity > 0.0 && value > 0.0 {
            return Some(value / quantity);
        }
    }
    row.get("prix_revient").and_then(|v| v.as_f64()).filter(|v| *v > 0.0)
}

/// Returns true when the market enrichment provider tag indicates real provider
/// data (boursorama, google_finance, alphavantage, yahoo, …) and not the
/// `"none"` sentinel written by `resolve_source_current_price` when every
/// provider failed and the row's PRU was used as a last-resort price.
///
/// Bug A guard: `apply_collection_result` calls `sync_position_from_market`
/// only when this returns `true`, so the PRU-fallback never overwrites the
/// position's gain/loss fields with `0.0` (`prix_actuel == prix_revient`).
pub(crate) fn is_real_market_source(source: &str) -> bool {
    let s = source.trim();
    !s.is_empty() && s != "none"
}

/// P0-55 integrity check — `true` when the position carries a canonical
/// `resolved_symbol` (set by `resolve_canonical_symbols` after a successful
/// `/api/resolve` call). When `false`, the upstream ISIN resolver either
/// skipped the call (malformed ISIN, P0-54) or got `None` back from the
/// server. Callers must not apply market data on a position that fails
/// this check, since the market row was fetched with the raw `ticker`
/// (often a generic name-derived token like `PARTS` / `THE`) and can be a
/// Google Finance false-match on an unrelated instrument.
///
/// Treats `null` and empty string the same as missing — both shapes are
/// observed depending on the upstream caller (Finary path serializes
/// `None` as null; CSV path may leave the key out entirely until resolve
/// runs).
pub(crate) fn has_canonical_resolution(position: &Value) -> bool {
    position
        .get("resolved_symbol")
        .and_then(|v| v.as_str())
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false)
}

/// Currency every position value is expressed in (`prix_actuel`,
/// `prix_revient`, `valeur_actuelle`, `plus_moins_value`). Finary quotes a
/// security in ITS OWN currency and gives the EUR conversion apart
/// (`display_*`): `finary_valuation` reads the latter. The CSV reconciler
/// converts its cost basis to EUR (`reconcile_transactions`). A market spot
/// may therefore only re-value a position when it is quoted in this currency.
pub(crate) const POSITION_CURRENCY: &str = "EUR";

/// Quote currency of a market row, as emitted by every alfred-api spot
/// provider (`currency`: Yahoo chart `meta.currency`, Boursorama, Google
/// Finance, AlphaVantage). Minor units keep Yahoo's casing (`GBp` = pence,
/// `ZAc` = cents) so they never compare equal to a major currency.
/// `None` when the row does not state it (legacy cache entries).
pub(crate) fn market_quote_currency(market: &Value) -> Option<&str> {
    market
        .get("currency")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Usable spot price of a market row: the canonical `prix_actuel`, or the
/// legacy `price` mirror of a raw `/api/market` payload. Finite and > 0 only.
pub(crate) fn market_spot_price(market: &Value) -> Option<f64> {
    market
        .get("prix_actuel")
        .or_else(|| market.get("price"))
        .and_then(|v| v.as_f64())
        .filter(|v| v.is_finite() && *v > 0.0)
}

/// Position field marking a line left without an EUR price: its only price is
/// quoted in another currency (CSV foreign holding, or Finary row without an
/// EUR conversion). Value = the quote currency (`"USD"`). Read by
/// [`position_eur_value`] (totals, weights, decision context) and by the UI
/// (« Cours en devise étrangère, non converti »).
pub(crate) const UNCONVERTED_QUOTE_FIELD: &str = "cours_devise_non_convertie";

/// Quote currency of a line marked [`UNCONVERTED_QUOTE_FIELD`].
pub(crate) fn unconverted_quote_currency(position: &Value) -> Option<&str> {
    position
        .get(UNCONVERTED_QUOTE_FIELD)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// EUR value of a position for portfolio totals and weights — the one rule
/// every total uses. `None` for a line without an EUR price (foreign quote
/// not converted): such a line is excluded, never counted at 0 nor at cost.
pub(crate) fn position_eur_value(position: &Value) -> Option<f64> {
    if unconverted_quote_currency(position).is_some() {
        return None;
    }
    Some(position.get("valeur_actuelle").and_then(|v| v.as_f64()).unwrap_or(0.0))
}

/// Sum of the EUR values of the valued positions ([`position_eur_value`]).
pub(crate) fn valued_positions_total(positions: &[Value]) -> f64 {
    positions.iter().filter_map(position_eur_value).sum()
}

/// Unrealised gain of the valued positions (same exclusion rule).
pub(crate) fn valued_positions_gain(positions: &[Value]) -> f64 {
    positions
        .iter()
        .filter(|p| position_eur_value(p).is_some())
        .map(|p| p.get("plus_moins_value").and_then(|v| v.as_f64()).unwrap_or(0.0))
        .sum()
}

/// `(ticker, quote currency)` of the lines excluded from the totals.
pub(crate) fn unconverted_positions(positions: &[Value]) -> Vec<(String, String)> {
    positions
        .iter()
        .filter_map(|p| {
            let currency = unconverted_quote_currency(p)?;
            Some((as_text(p.get("ticker")).to_uppercase(), currency.to_string()))
        })
        .collect()
}

/// What `sync_position_from_market` did with a market row.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum SpotSync {
    /// Spot quoted in the position currency — position re-valued.
    Applied,
    /// Spot currency not stated and the position had no price of its own
    /// (CSV reconcile row): the spot is the only price there is, so it was
    /// applied and the line is flagged as unverified.
    AppliedUnverified,
    /// No real provider price (PRU fallback `source = "none"`, null price).
    NoUsablePrice,
    /// Spot quoted in another currency (DKK listing, GBp pence, USD…) —
    /// never applied to EUR values. A line with a price of its own (Finary)
    /// keeps it; a line without one (CSV reconcile row of a foreign listing,
    /// `line_unpriced`) stays unpriced and is marked
    /// [`UNCONVERTED_QUOTE_FIELD`]: out of totals and weights, labelled in
    /// the UI — never valued at 0 nor at cost.
    CurrencyMismatch { quote_currency: String, line_unpriced: bool },
    /// Spot currency not stated and the position already carries its own
    /// price (Finary) — the position keeps it. Same for a line known to be
    /// quoted in a foreign currency ([`UNCONVERTED_QUOTE_FIELD`]): an
    /// unstated spot is no EUR price, the line stays unconverted.
    CurrencyUnknown,
}

impl SpotSync {
    /// True when the position fields were re-valued from the spot.
    pub(crate) fn applied(&self) -> bool {
        matches!(self, SpotSync::Applied | SpotSync::AppliedUnverified)
    }

    /// User-visible `collection_issues` data-quality reason: the outcomes
    /// where the line's own value is in doubt (a spot applied without a
    /// stated currency, a foreign-currency spot).
    ///
    /// `CurrencyUnknown` is not one: the line keeps its own (Finary) price,
    /// its data is sound, and the spot's missing currency is a server-side
    /// gap (legacy market cache entries, ≈17 lines per run until backfilled)
    /// — see [`SpotSync::diagnostic_note`].
    pub(crate) fn data_quality_reason(&self) -> Option<&'static str> {
        match self {
            SpotSync::Applied | SpotSync::NoUsablePrice | SpotSync::CurrencyUnknown => None,
            SpotSync::AppliedUnverified => Some("spot_currency_unverified"),
            SpotSync::CurrencyMismatch { .. } => Some("spot_currency_mismatch"),
        }
    }

    /// Debug-log note of an outcome that is not a data-quality issue.
    pub(crate) fn diagnostic_note(&self) -> Option<&'static str> {
        matches!(self, SpotSync::CurrencyUnknown).then_some("spot_currency_unknown")
    }
}

/// User-visible data-quality issue of a position (spot sync outcome,
/// unresolved ISIN), recorded in `collection_issues` (`data_quality_weak`)
/// by the collection pass.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PositionDataIssue {
    pub reason: &'static str,
    pub detail: &'static str,
    /// Fields merged into the issue entry.
    pub extra: Value,
}

/// The issue to record for `outcome` (`None` when the line's data is sound:
/// applied in EUR, no usable spot, or a diagnostic-only outcome).
pub(crate) fn spot_sync_issue(outcome: &SpotSync, market: &Value) -> Option<PositionDataIssue> {
    let reason = outcome.data_quality_reason()?;
    let detail = match outcome {
        SpotSync::AppliedUnverified => {
            "Market spot currency not stated — applied as the line's only price, unverified"
        }
        SpotSync::CurrencyMismatch { line_unpriced: true, .. } => {
            "Market spot not quoted in the position currency — line left unpriced (foreign quote not converted), excluded from totals"
        }
        _ => "Market spot not quoted in the position currency — position price preserved",
    };
    Some(PositionDataIssue {
        reason,
        detail,
        extra: json!({
            "quote_currency": market_quote_currency(market),
            "position_currency": POSITION_CURRENCY,
            "spot_price": market_spot_price(market),
        }),
    })
}

/// Bug A fix — re-sync `prix_actuel` / `valeur_actuelle` / `plus_moins_value(_pct)`
/// on a position row from the freshly enriched `market` row, provided the
/// spot is a real provider price quoted in [`POSITION_CURRENCY`].
///
/// The position contract this writes back is the one consumed by the UI
/// (`shell-layout.js` → `portfolio.positions[]`):
/// - `prix_actuel`           : current market price
/// - `valeur_actuelle`       : quantite * prix_actuel
/// - `plus_moins_value`      : valeur_actuelle - quantite * prix_revient
/// - `plus_moins_value_pct`  : (prix_actuel / prix_revient - 1) * 100, or 0 if PRU is 0
///
/// A line without a known cost (null, or never converted to EUR) gets a value
/// but keeps an unknown (null) cost and gain: 0 would read as free shares.
///
/// Currency gate (2026-12-26): a Copenhagen spot (273.95 DKK) used to
/// overwrite a Finary EUR line (cost ≈ 39 €), faking a +601 % gain and
/// inflating the portfolio total. Every field above is EUR, so a spot quoted
/// in another currency is never applied — Finary already converted the line
/// and stays authoritative. See [`SpotSync`] for each outcome.
///
/// P0-55 guard — `apply_collection_result` calls this only when
/// `has_canonical_resolution` returns `true`, i.e. when `resolved_symbol`
/// is present on the position. Without that signal the market row may be a
/// Google Finance false-match on a generic name-derived ticker and must
/// not be applied.
pub(crate) fn sync_position_from_market(position: &mut Value, market: &Value) -> SpotSync {
    let source = market
        .get("source")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    if !is_real_market_source(source) {
        return SpotSync::NoUsablePrice;
    }
    let Some(price) = market_spot_price(market) else {
        return SpotSync::NoUsablePrice;
    };
    let Some(obj) = position.as_object_mut() else {
        return SpotSync::NoUsablePrice;
    };
    let has_own_price = obj
        .get("prix_actuel")
        .and_then(|v| v.as_f64())
        .is_some_and(|p| p.is_finite() && p > 0.0);
    // Shares unknown: the line's own value stands.
    let Some(qty) = obj.get("quantite").and_then(|v| v.as_f64()) else {
        return SpotSync::NoUsablePrice;
    };
    let was_unconverted = obj.contains_key(UNCONVERTED_QUOTE_FIELD);
    let outcome = match market_quote_currency(market) {
        Some(POSITION_CURRENCY) => SpotSync::Applied,
        Some(other) => {
            if !has_own_price {
                obj.entry(UNCONVERTED_QUOTE_FIELD).or_insert_with(|| json!(other));
            }
            return SpotSync::CurrencyMismatch {
                quote_currency: other.to_string(),
                line_unpriced: !has_own_price,
            };
        }
        None if has_own_price || was_unconverted => return SpotSync::CurrencyUnknown,
        None => SpotSync::AppliedUnverified,
    };
    obj.remove(UNCONVERTED_QUOTE_FIELD);
    let pru = obj
        .get("prix_revient")
        .and_then(|v| v.as_f64())
        .filter(|pru| *pru > 0.0 || !was_unconverted);
    let valeur = qty * price;
    let pnl = pru.map(|pru| valeur - qty * pru);
    let pnl_pct = pru.map(|pru| if pru > 0.0 { (price / pru - 1.0) * 100.0 } else { 0.0 });
    obj.insert("prix_actuel".to_string(), json!(price));
    obj.insert("prix_revient".to_string(), json!(pru));
    obj.insert("valeur_actuelle".to_string(), json!(valeur));
    obj.insert("plus_moins_value".to_string(), json!(pnl));
    obj.insert("plus_moins_value_pct".to_string(), json!(pnl_pct));
    outcome
}

/// Label a technical snapshot with the quote currency of the line's listing
/// so its price levels (SMA, 52w high/low, ATR) are never read as EUR.
///
/// The OHLC series and the spot are both fetched on the line's canonical
/// listing, so the spot's stated currency is the series' currency. A
/// `currency` the server already put on the snapshot always wins; nothing is
/// stamped when the spot is not a real provider quote (PRU fallback) or does
/// not state its currency.
pub(crate) fn stamp_technical_quote_currency(snapshot: &mut Value, market: &Value) {
    let source = market.get("source").and_then(|v| v.as_str()).unwrap_or_default();
    if !is_real_market_source(source) || market_quote_currency(snapshot).is_some() {
        return;
    }
    let Some(currency) = market_quote_currency(market) else {
        return;
    };
    if let Some(obj) = snapshot.as_object_mut() {
        obj.insert("currency".to_string(), json!(currency));
    }
}

fn score_news(articles: &[Value]) -> i64 {
    std::cmp::min(100, (articles.len() as i64) * 40)
}

pub(crate) fn assess_ticker_quality(
    ticker: &str,
    name: &str,
    market_row: &Value,
    news_row: &Value,
    news_quality_threshold: i64,
    max_missing_market_fields: usize,
) -> Value {
    let mut missing = Vec::new();
    for key in ["pe_ratio", "revenue_growth", "profit_margin", "debt_to_equity"] {
        if market_row.get(key).map(|v| v.is_null()).unwrap_or(true) {
            missing.push(Value::String(key.to_string()));
        }
    }
    let articles_len = as_array(news_row.get("articles"));
    let news_quality_score = score_news(articles_len);
    let enrich_market = missing.len() > max_missing_market_fields;
    let enrich_news = news_quality_score < news_quality_threshold;
    let mut reasons = Vec::new();
    if enrich_market {
        reasons.push(Value::String("market_fundamentals_incomplete".to_string()));
    }
    if enrich_news {
        reasons.push(Value::String("news_quality_low".to_string()));
    }
    json!({
        "ticker": ticker,
        "nom": name,
        "missing_market_fundamentals": missing,
        "news_quality_score": news_quality_score,
        "needs_enrichment": enrich_market || enrich_news,
        "enrich_market": enrich_market,
        "enrich_news": enrich_news,
        "reasons": reasons
    })
}

pub(crate) fn diagnose_run_quality(
    market: &Map<String, Value>,
    news: &Map<String, Value>,
    positions: &[Value],
    news_quality_threshold: i64,
    max_missing_market_fields: usize,
) -> Value {
    let mut by_ticker = Map::new();
    let mut weak_tickers = Vec::new();
    for row in positions {
        let ticker = normalize_ticker(row.get("ticker"));
        if ticker.is_empty() {
            continue;
        }
        let quality = assess_ticker_quality(
            &ticker,
            &as_text(row.get("nom")),
            market.get(&ticker).unwrap_or(&Value::Null),
            news.get(&ticker).unwrap_or(&Value::Null),
            news_quality_threshold,
            max_missing_market_fields,
        );
        if quality
            .get("needs_enrichment")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            weak_tickers.push(Value::String(ticker.clone()));
        }
        by_ticker.insert(ticker, quality);
    }
    json!({
        "ok": true,
        "weak_tickers": weak_tickers,
        "by_ticker": by_ticker
    })
}

/// Fields `build_finary_snapshot` adds next to the UI-contract fields that
/// must survive `normalize_finary_snapshot` (whitelist — contract-tested).
pub(crate) const FINARY_SNAPSHOT_PARALLEL_FIELDS: [&str; 7] = [
    "holdings_accounts",
    "portfolio_summary",
    "cash_by_currency",
    "hidden_accounts",
    "account_keys",
    crate::finary_valuation::EUR_RATES_FIELD,
    FINARY_PROJECTION_VERSION_FIELD,
];

/// Version of the raw payload → snapshot projection that built a cached
/// snapshot (`build_finary_snapshot`). A snapshot cached by another version is
/// rebuilt from the raw payload before being read — bump it whenever the
/// projection changes what the snapshot says.
/// 2 = EUR valuation of foreign listings, same-ISIN twins merged (1, implicit
/// and unstamped = account visibility); 3 = EUR totals of the holdings
/// accounts, unknown costs; 4 = sold lines marked, unknown quantities null.
pub(crate) const FINARY_PROJECTION_VERSION: u64 = 4;
pub(crate) const FINARY_PROJECTION_VERSION_FIELD: &str = "projection_version";

/// Marks a position Finary still lists with a stated quantity of 0.
pub(crate) const SOLD_LINE_FIELD: &str = "ligne_soldee";

/// A line with no share left: kept in the portfolio (and in the line memory),
/// never analysed nor counted. Only a stated 0 says so (`SOLD_LINE_FIELD`).
pub(crate) fn is_sold_line(position: &Value) -> bool {
    position.get(SOLD_LINE_FIELD).and_then(Value::as_bool).unwrap_or(false)
}

/// Optional position fields `normalize_finary_snapshot` keeps (foreign
/// quotes, sold lines).
const FINARY_POSITION_OPTIONAL_FIELDS: [&str; 4] = [
    SOLD_LINE_FIELD,
    crate::finary_valuation::QUOTE_CURRENCY_FIELD,
    crate::finary_valuation::QUOTE_PRICE_FIELD,
    UNCONVERTED_QUOTE_FIELD,
];

pub(crate) fn normalize_finary_snapshot(snapshot: &Value) -> Value {
    // An explicit null is an unknown amount, kept as such.
    let known_number = |raw: Option<&Value>| match raw {
        Some(Value::Null) => Value::Null,
        raw => json!(to_number(raw)),
    };
    let positions = as_array(snapshot.get("positions"))
        .iter()
        .map(|row| {
            let mut position = json!({
                "ticker": normalize_ticker(row.get("symbol").or_else(|| row.get("ticker"))),
                "nom": row.get("name").cloned().or_else(|| row.get("nom").cloned()).unwrap_or(Value::Null),
                "isin": row.get("isin").cloned().unwrap_or(Value::Null),
                "quantite": known_number(row.get("quantity").or_else(|| row.get("quantite"))),
                "prix_actuel": to_number(row.get("price").or_else(|| row.get("prix_actuel"))),
                "valeur_actuelle": to_number(row.get("market_value").or_else(|| row.get("valeur_actuelle"))),
                "prix_revient": known_number(row.get("cost_basis").or_else(|| row.get("prix_revient"))),
                "plus_moins_value": known_number(row.get("gain_loss").or_else(|| row.get("plus_moins_value"))),
                "plus_moins_value_pct": known_number(row.get("gain_loss_pct").or_else(|| row.get("plus_moins_value_pct"))),
                "compte": row.get("account").cloned().or_else(|| row.get("compte").cloned()).unwrap_or_else(|| json!("FINARY"))
            });
            for key in FINARY_POSITION_OPTIONAL_FIELDS {
                if let Some(value) = row.get(key) {
                    position[key] = value.clone();
                }
            }
            position
        })
        .collect::<Vec<_>>();
    let mut result = json!({
        "portfolio_source": "finary",
        "positions": positions,
        "accounts": snapshot.get("accounts").cloned().unwrap_or_else(|| json!([])),
        "transactions": snapshot.get("transactions").cloned().unwrap_or_else(|| json!([])),
        "orders": snapshot.get("orders").cloned().unwrap_or_else(|| json!([])),
        "valeur_totale": to_number(snapshot.get("total_value").or_else(|| snapshot.get("valeur_totale"))),
        "plus_value_totale": to_number(snapshot.get("total_gain").or_else(|| snapshot.get("plus_value_totale"))),
        "liquidites": to_number(snapshot.get("cash").or_else(|| snapshot.get("liquidites"))),
        // P0-81: forward the global known flag set by fetch_finary_snapshot.
        // Absent (e.g. a finary_snapshot pushed from JS) → assume known, since
        // the legacy Finary path has always reported its full cash picture.
        "liquidites_known": snapshot.get("liquidites_known").and_then(|v| v.as_bool()).unwrap_or(true)
    });
    // Preserve ambiguous cash groups through normalization so the wizard can trigger
    if let Some(groups) = snapshot.get("ambiguous_cash_groups") {
        if let Some(obj) = result.as_object_mut() {
            obj.insert("ambiguous_cash_groups".to_string(), groups.clone());
        }
    }
    // Preserve cross-account context fields (Phase 1) — never consumed by UI,
    // only by the per-account synthesis prompt builders — and the account
    // visibility fields (`hidden_accounts`, `account_keys`) read by the account
    // list. Pinned by `normalize_finary_snapshot_preserves_parallel_fields`.
    for key in FINARY_SNAPSHOT_PARALLEL_FIELDS {
        if let Some(value) = snapshot.get(key) {
            if let Some(obj) = result.as_object_mut() {
                obj.insert(key.to_string(), value.clone());
            }
        }
    }
    result
}

pub(crate) fn normalize_csv_snapshot(snapshot: &Value) -> Value {
    let mut result = json!({
        "portfolio_source": "csv",
        "positions": snapshot.get("positions").cloned().unwrap_or_else(|| json!([])),
        "transactions": snapshot.get("transactions").cloned().unwrap_or_else(|| json!([])),
        "orders": snapshot.get("orders").cloned().unwrap_or_else(|| json!([])),
        "valeur_totale": to_number(snapshot.get("valeur_totale")),
        "plus_value_totale": to_number(snapshot.get("plus_value_totale")),
        "liquidites": to_number(snapshot.get("liquidites")),
        // P0-81: forward the parsed-balance known flag. Absent → false
        // (unknown), so an old/foreign CSV snapshot never reads as "0€".
        "liquidites_known": snapshot.get("liquidites_known").and_then(|v| v.as_bool()).unwrap_or(false)
    });
    // Preserve transaction history reconciliation metadata through normalization
    if let Some(csv_source) = snapshot.get("csv_source") {
        if let Some(obj) = result.as_object_mut() {
            obj.insert("csv_source".to_string(), csv_source.clone());
        }
    }
    if let Some(reconciliation) = snapshot.get("reconciliation") {
        if let Some(obj) = result.as_object_mut() {
            obj.insert("reconciliation".to_string(), reconciliation.clone());
        }
    }
    // P0-54: pass csv_parsing_issues (price outliers, malformed ISIN) through
    // so the workflow loop can merge them into collection_issues.
    if let Some(issues) = snapshot.get("csv_parsing_issues") {
        if let Some(obj) = result.as_object_mut() {
            obj.insert("csv_parsing_issues".to_string(), issues.clone());
        }
    }
    result
}

pub(crate) fn parse_fr_number(raw: &str) -> f64 {
    let sanitized = raw
        .replace('\u{202f}', "")
        .replace('\u{00a0}', "")
        .replace('€', "")
        .replace('%', "")
        .trim()
        .replace(' ', "")
        .replace(',', ".");
    // Strip leading currency codes (e.g. "USD235.56" from Revolut "USD 235.56")
    let stripped = if sanitized.len() > 3
        && sanitized.as_bytes()[..3].iter().all(|b| b.is_ascii_uppercase())
        && sanitized.as_bytes().get(3).map_or(false, |b| *b == b'-' || *b == b'.' || b.is_ascii_digit())
    {
        &sanitized[3..]
    } else {
        &sanitized
    };
    stripped.parse::<f64>().unwrap_or(0.0)
}

/// Extract a value using a regex capture group 1. If no regex or no match, returns raw as-is.
pub(crate) fn extract_with_pattern(raw: &str, regex: Option<&Regex>) -> String {
    let Some(re) = regex else { return raw.to_string() };
    re.captures(raw)
        .and_then(|caps| caps.get(1))
        .map(|m| m.as_str().to_string())
        .unwrap_or_else(|| raw.to_string())
}

/// Parse a numeric string according to the specified number format.
/// - "french": comma is decimal separator, space/dot are thousands separators
/// - "english": dot is decimal separator, comma is thousands separator
pub(crate) fn parse_number_with_format(raw: &str, number_format: &str) -> f64 {
    let trimmed = raw
        .replace('\u{202f}', "")
        .replace('\u{00a0}', "")
        .trim()
        .to_string();
    if trimmed.is_empty() {
        return 0.0;
    }
    match number_format {
        "english" => {
            // Strip thousands commas, parse with dot as decimal
            let cleaned = trimmed.replace(',', "").replace(' ', "");
            cleaned.parse::<f64>().unwrap_or(0.0)
        }
        _ => {
            // French: space/dot are thousands, comma is decimal
            parse_fr_number(&trimmed)
        }
    }
}

// ── CSV ingestion sanity checks (P0-53, P0-54) ───────────────────────
//
// Two helpers introduced for the CSV pipeline:
//
// * `ticker_from_resolved` — derive a short, broker-agnostic ticker from a
//   canonical Yahoo symbol (e.g. `MC.PA` → `MC`, `AAPL` → `AAPL`). Used to
//   reconcile the rough name-derived ticker on a CSV position with the
//   canonical symbol returned by `/api/resolve`. Without this reconciliation
//   the line-memory write-back after analysis forks the `by_ticker` map
//   (one entry under `LVMH`, another under `MC.PA`).
//
// * `validate_isin` — strict ISO 6166 check: 2 uppercase country letters +
//   9 alphanumerics + 1 numeric checksum digit, with the Luhn-mod-10
//   verification step. Lets us skip `/api/resolve` for obvious garbage
//   ISINs and surface a `malformed_isin` issue to the UI.

/// Maximum acceptable unit price (in account currency) for a CSV-imported
/// position. Anything above this triggers a `price_outlier_suspect` issue.
/// `BRK.A` at ~700k$ is the only widely-held single share above 50 000 EUR,
/// so a 10 000 EUR threshold cleanly separates normal equities from parser
/// glitches (Boursorama-style PEA CSVs occasionally fill the price column
/// with a totals figure for non-actively-priced lines).
pub(crate) const CSV_PRICE_OUTLIER_THRESHOLD_EUR: f64 = 10_000.0;

/// Securities whose normal unit price exceeds the outlier threshold. The
/// list is intentionally minimal — adding too many entries weakens the
/// sanity check.
pub(crate) const CSV_HIGH_PRICE_WHITELIST: &[&str] = &[
    // Berkshire Hathaway class A (~700 000 USD per share, ISIN US0846701086)
    "US0846701086", "BRK.A", "BRK-A", "BRKA",
    // NVR Inc (~9 000 USD per share, ISIN US62944T1051) — close to threshold
    // but legitimately a high-priced single share.
    "US62944T1051", "NVR",
];

/// Strip an exchange suffix from a Yahoo-style symbol to produce a short,
/// human-readable ticker. `MC.PA` → `MC`, `STMPA.PA` → `STMPA`, `AAPL` →
/// `AAPL`. Empty input returns `None`.
pub(crate) fn ticker_from_resolved(resolved: &str) -> Option<String> {
    let trimmed = resolved.trim();
    if trimmed.is_empty() {
        return None;
    }
    let base = trimmed.split('.').next().unwrap_or(trimmed);
    if base.is_empty() {
        return None;
    }
    Some(base.to_uppercase())
}

/// Strict ISO 6166 ISIN validator.
///
/// Returns true iff `isin` matches the format `[A-Z]{2}[A-Z0-9]{9}[0-9]`
/// AND the trailing digit is the correct Luhn-mod-10 checksum over the
/// 11-character body (each letter is expanded to its `A=10 .. Z=35`
/// decimal pair before applying the standard Luhn algorithm right-to-left).
///
/// Examples:
/// * `FR0000121014` (LVMH) — valid, checksum 4
/// * `US0378331005` (AAPL) — valid, checksum 5
/// * `000007764440` — invalid, no country code letters at positions 0-1
/// * `FR0000121013` — invalid, checksum mismatch (real LVMH ISIN ends with 4)
///
/// Garbage in, false out — never panics.
pub(crate) fn validate_isin(isin: &str) -> bool {
    let bytes = isin.as_bytes();
    if bytes.len() != 12 {
        return false;
    }
    // Position 0..2 — uppercase letters.
    if !bytes[..2].iter().all(|b| b.is_ascii_uppercase()) {
        return false;
    }
    // Position 2..11 — alphanumeric uppercase or digit.
    if !bytes[2..11]
        .iter()
        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
    {
        return false;
    }
    // Position 11 — single digit.
    if !bytes[11].is_ascii_digit() {
        return false;
    }
    luhn_isin_checksum_matches(bytes)
}

/// Compute and verify the ISIN Luhn-mod-10 checksum.
///
/// Algorithm (ISO 6166): expand letters to their two-digit `A=10 .. Z=35`
/// representation, producing a long decimal string. Walk that string
/// right-to-left, doubling every other digit (starting with the
/// second-from-right). Sum all digits, including those produced by the
/// doubling (split into tens and units). The total must be a multiple
/// of 10.
fn luhn_isin_checksum_matches(bytes: &[u8]) -> bool {
    let mut digits: Vec<u32> = Vec::with_capacity(24);
    for &b in bytes {
        if b.is_ascii_digit() {
            digits.push((b - b'0') as u32);
        } else if b.is_ascii_uppercase() {
            let n = (b - b'A') as u32 + 10;
            digits.push(n / 10);
            digits.push(n % 10);
        } else {
            return false;
        }
    }
    // Right-to-left, double every second digit (positions 1, 3, 5… from the right).
    let mut sum = 0u32;
    for (i, d) in digits.iter().rev().enumerate() {
        let weighted = if i % 2 == 1 { d * 2 } else { *d };
        sum += weighted / 10 + weighted % 10;
    }
    sum % 10 == 0
}

/// Query parameters that say where a reader comes from, not which page it is.
fn is_tracking_parameter(parameter: &str) -> bool {
    const NAMES: [&str; 14] = [
        "fbclid", "gclid", "gclsrc", "dclid", "gbraid", "wbraid", "msclkid", "yclid", "igshid", "mc_cid", "mc_eid", "xtor", "ref_src",
        "guccounter",
    ];
    let name = parameter.split('=').next().unwrap_or_default().to_lowercase();
    name.is_empty() || name.starts_with("utm_") || name.starts_with("at_") || NAMES.contains(&name.as_str())
}

/// Address identifying a page: without fragment, tracking parameters nor
/// trailing slash. The rest of the query stays: many sites tell their articles
/// apart by it (`article.php?id=12`).
pub(crate) fn normalize_url(raw: &str) -> String {
    let page = raw.trim().split('#').next().unwrap_or_default();
    let (path, query) = page.split_once('?').unwrap_or((page, ""));
    let path = path.trim().trim_end_matches('/');
    let kept: Vec<&str> = query.split('&').filter(|p| !is_tracking_parameter(p)).collect();
    if kept.is_empty() { path.to_string() } else { format!("{path}?{}", kept.join("&")) }
}

pub(crate) fn as_string_list(value: Option<&Value>, max_items: usize, max_len: usize) -> Vec<Value> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for row in as_array(value) {
        let text = as_text(Some(row));
        if text.is_empty() {
            continue;
        }
        let compact = text.chars().take(max_len).collect::<String>();
        let key = compact.to_lowercase();
        if !seen.insert(key) {
            continue;
        }
        out.push(Value::String(compact));
        if out.len() >= max_items {
            break;
        }
    }
    out
}

pub(crate) fn normalize_deep_news_score(value: Option<&Value>) -> Value {
    let parsed = value.and_then(|v| v.as_f64());
    match parsed {
        Some(raw) if raw.is_finite() => json!(raw.round().clamp(0.0, 100.0) as i64),
        _ => Value::Null,
    }
}

pub(crate) fn normalize_deep_news_enum(value: Option<&Value>, accepted: &[&str]) -> String {
    let normalized = as_text(value).to_lowercase();
    if accepted.iter().any(|candidate| *candidate == normalized) {
        normalized
    } else {
        String::new()
    }
}

pub(crate) fn build_memory_for_prompt(entry: Option<&Value>, global_banned_urls: Option<&Value>) -> Option<Value> {
    let entry = entry?;
    // P1-82 Layer-1 ban safety net: strip any signal_history entry tagged with
    // a banned run_id and recompute derived fields, so a deleted run never
    // feeds the next prompt — even if the surgical purge missed this entry.
    let banned = crate::run_deletion::load_banned_run_ids();
    let sanitized = crate::native_mcp_analysis::sanitize_entry_for_banned_runs(entry, &banned);
    let entry = &sanitized;
    let deep_news_banned_urls = as_string_list(entry.get("deep_news_banned_urls"), 200, 700)
        .into_iter()
        .filter_map(|value| value.as_str().map(normalize_url))
        .filter(|value| !value.is_empty())
        .map(Value::String)
        .collect::<Vec<_>>();
    let banned_set = deep_news_banned_urls
        .iter()
        .filter_map(|value| value.as_str().map(|text| text.to_string()))
        .chain(
            as_string_list(global_banned_urls, 2000, 700)
                .into_iter()
                .filter_map(|value| value.as_str().map(normalize_url)),
        )
        .collect::<HashSet<_>>();
    let deep_news_seen_urls = as_string_list(entry.get("deep_news_seen_urls"), 400, 700)
        .into_iter()
        .filter_map(|value| value.as_str().map(normalize_url))
        .filter(|url| !url.is_empty() && !banned_set.contains(url))
        .map(Value::String)
        .collect::<Vec<_>>();
    let selected_url = normalize_url(&as_text(entry.get("deep_news_selected_url")));
    Some(json!({
        // V2 fields
        "schema_version": entry.get("schema_version").and_then(|v| v.as_u64()).unwrap_or(0),
        "signal": as_text(entry.get("signal")),
        "conviction": as_text(entry.get("conviction")),
        "signal_history": entry.get("signal_history").cloned().unwrap_or(json!([])),
        "memory_narrative": as_text(entry.get("memory_narrative").or(entry.get("key_reasoning"))),
        "price_tracking": entry.get("price_tracking").cloned().unwrap_or(Value::Null),
        "news_themes": entry.get("news_themes").cloned().unwrap_or(json!([])),
        "trend": as_text(entry.get("trend")),
        "user_action": entry.get("user_action").cloned().unwrap_or(Value::Null),
        "checks": entry.get("checks").cloned().unwrap_or(json!([])),
        // Bug B follow-up — propagate the zero-price repair flag so
        // `build_memory_section` can skip the "prix au signal" line entirely
        // when the persisted price history is all zeros.
        "price_data_unavailable": entry
            .get("price_data_unavailable")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        // Deep news fields (preserved)
        "deep_news_memory_summary": as_text(entry.get("deep_news_memory_summary")),
        "deep_news_selected_url": if !selected_url.is_empty() && !banned_set.contains(&selected_url) { Value::String(selected_url) } else { Value::String(String::new()) },
        "deep_news_seen_urls": deep_news_seen_urls,
        "deep_news_banned_urls": deep_news_banned_urls,
        "deep_news_ban_reasons": entry.get("deep_news_ban_reasons").cloned().unwrap_or_else(|| json!([])),
        "deep_news_quality_score": normalize_deep_news_score(entry.get("deep_news_quality_score")),
        "deep_news_relevance": normalize_deep_news_enum(entry.get("deep_news_relevance"), &["high", "medium", "low"]),
        "deep_news_staleness": normalize_deep_news_enum(entry.get("deep_news_staleness"), &["fresh", "recent", "stale"]),
        "structural_news_insights": entry.get("structural_news_insights").cloned().unwrap_or_else(|| json!([])),
        "last_recommendation": entry.get("last_recommendation").cloned().unwrap_or(Value::Null),
        "run_history": entry.get("run_history").cloned().unwrap_or_else(|| json!([]))
    }))
}

pub(crate) fn read_rotation_seen_urls(store: &Value, ticker: &str) -> HashSet<String> {
    as_string_list(
        store
            .get("deep_news_rotation_cache")
            .and_then(|value| value.get("by_ticker"))
            .and_then(|value| value.get(ticker))
            .and_then(|value| value.get("seen_urls")),
        500,
        700,
    )
    .into_iter()
    .filter_map(|value| value.as_str().map(normalize_url))
    .collect()
}

fn banned_urls(list: Option<&Value>, max: usize) -> HashSet<String> {
    as_string_list(list, max, 700).into_iter().filter_map(|value| value.as_str().map(normalize_url)).collect()
}

/// Every article of `news_row` but those of banned pages — the ones already
/// read by an analysis included, unlike the row `hydrate_row_with_line_memory`
/// gives the model.
pub(crate) fn articles_not_banned(store: &Value, row: &Value, news_row: &Value) -> Vec<Value> {
    let ticker = normalize_ticker(row.get("ticker"));
    let resolved = row.get("resolved_symbol").and_then(|v| v.as_str());
    let entry = crate::native_mcp_analysis::read_line_memory_entry(store, &ticker, resolved);
    let mut banned = banned_urls(store.get("global_deep_news_banned_urls"), 2000);
    banned.extend(banned_urls(entry.get("deep_news_banned_urls"), 200));
    as_array(news_row.get("articles"))
        .into_iter()
        .filter(|a| !banned.contains(&normalize_url(&as_text(a.get("url").or_else(|| a.get("link"))))))
        .cloned()
        .collect()
}

pub(crate) fn hydrate_row_with_line_memory(store: &Value, row: &Value, news_row: &Value) -> (Value, Value, Value) {
    let ticker = normalize_ticker(row.get("ticker"));
    if ticker.is_empty() {
        return (
            row.clone(),
            news_row.clone(),
            json!({
                "tickers_hydrated": 0,
                "banned_articles_filtered": 0,
                "seen_articles_filtered": 0,
                "global_banned_articles_filtered": 0,
                "total_articles_filtered": 0
            }),
        );
    }
    // v0.3 (#22): cross-account dedup — prefer the canonical Yahoo symbol
    // stashed on `row.resolved_symbol` so two brokers carrying the same
    // security share line-memory history. Falls back to the raw ticker key
    // for rows without a resolution (pre-v0.3 entries, watchlist without ISIN).
    let resolved = row.get("resolved_symbol").and_then(|v| v.as_str());
    let entry_value = crate::native_mcp_analysis::read_line_memory_entry(store, &ticker, resolved);
    let entry = if entry_value.is_null() { None } else { Some(&entry_value) };
    let memory = build_memory_for_prompt(entry, store.get("global_deep_news_banned_urls"));
    let global_banned = banned_urls(store.get("global_deep_news_banned_urls"), 2000);
    let mut banned = banned_urls(memory.as_ref().and_then(|value| value.get("deep_news_banned_urls")), 200);
    banned.extend(global_banned.iter().cloned());
    let mut seen = HashSet::new();
    for value in as_string_list(memory.as_ref().and_then(|value| value.get("deep_news_seen_urls")), 400, 700) {
        if let Some(url) = value.as_str() {
            seen.insert(url.to_string());
        }
    }
    for url in read_rotation_seen_urls(store, &ticker) {
        seen.insert(url);
    }
    let mut banned_filtered = 0;
    let mut seen_filtered = 0;
    let mut global_banned_filtered = 0;
    let articles = as_array(news_row.get("articles"));
    let kept = articles
        .iter()
        .filter_map(|article| {
            let url = normalize_url(&as_text(article.get("url").or_else(|| article.get("link"))));
            if !url.is_empty() && banned.contains(&url) {
                banned_filtered += 1;
                if global_banned.contains(&url) {
                    global_banned_filtered += 1;
                }
                return None;
            }
            if !url.is_empty() && seen.contains(&url) {
                seen_filtered += 1;
                return None;
            }
            Some(article.clone())
        })
        .collect::<Vec<_>>();
    let hydrated_row = if let Some(memory) = memory {
        let mut object = row.as_object().cloned().unwrap_or_default();
        object.insert("memoire_ligne".to_string(), memory);
        Value::Object(object)
    } else {
        row.clone()
    };
    (
        hydrated_row,
        json!({
            "articles": kept,
            "sources": news_row.get("sources").cloned().unwrap_or_else(|| json!([]))
        }),
        json!({
            "tickers_hydrated": if entry.is_some() { 1 } else { 0 },
            "banned_articles_filtered": banned_filtered,
            "seen_articles_filtered": seen_filtered,
            "global_banned_articles_filtered": global_banned_filtered,
            "total_articles_filtered": banned_filtered + seen_filtered
        }),
    )
}

pub(crate) fn fetch_ticker_enrichment(
    ticker: &str,
    name: Option<&str>,
    isin: Option<&str>,
    canonical: Option<&str>,
    request_fn: HttpRequestFn,
) -> (Value, Value, Vec<Value>) {
    let base_url = resolve_enrichment_base_url();
    let mut query = format!("ticker={}", percent_encode_component(ticker));
    if let Some(value) = name.filter(|value| !value.trim().is_empty()) {
        query.push_str("&name=");
        query.push_str(&percent_encode_component(value.trim()));
    }
    if let Some(value) = isin.filter(|value| !value.trim().is_empty()) {
        query.push_str("&isin=");
        query.push_str(&percent_encode_component(value.trim().to_uppercase().as_str()));
    }
    // Canonical Yahoo symbol — additive, propagates the v0.3 parity contract
    // through the in-process HTTP shim to /news (only news consumes it here;
    // /market/spot routes through fetch_market_spot which keys on ticker+isin
    // and benefits transparently from the server-side Yahoo fallback).
    if let Some(value) = canonical.filter(|value| !value.trim().is_empty()) {
        query.push_str("&canonical=");
        query.push_str(&percent_encode_component(value.trim()));
    }
    let market_result =
        request_json_from_url("GET", &format!("{base_url}/market/spot?{query}"), None, Some(8000), request_fn);
    let news_result =
        request_json_from_url("GET", &format!("{base_url}/news?{query}"), None, Some(8000), request_fn);
    let mut issues = Vec::new();
    if let Err(error) = &market_result {
        issues.push(json!({
            "scope": "market",
            "error_code": infer_issue_code(error),
            "message": error.to_string(),
            "provider": null,
            "upstream_status": null
        }));
    }
    if let Err(error) = &news_result {
        issues.push(json!({
            "scope": "news",
            "error_code": infer_issue_code(error),
            "message": error.to_string(),
            "provider": null,
            "upstream_status": null
        }));
    }
    let market = market_result
        .ok()
        .and_then(|payload| payload.get("market").cloned())
        .unwrap_or_else(|| json!({}));
    let news_items = news_result
        .ok()
        .and_then(|payload| payload.get("news").and_then(|news| news.get("items")).cloned())
        .unwrap_or_else(|| json!([]));
    let sources = as_array(Some(&news_items))
        .iter()
        .filter_map(|article| article.get("source").and_then(|value| value.as_str()))
        .fold(Vec::<Value>::new(), |mut acc, source| {
            if !acc.iter().any(|value| value.as_str() == Some(source)) {
                acc.push(Value::String(source.to_string()));
            }
            acc
        });
    (
        json!({
            // The API now emits the spot price under the canonical
            // `prix_actuel` key (de-duplicated from the legacy dual
            // `price`/`prix_actuel` shape — see alfred-api
            // `enrichment::canonicalize_spot_field`). The `price` fallback is
            // kept for transition safety so a freshly-built desktop talking to
            // a not-yet-redeployed API still reads the spot value.
            "prix_actuel": market
                .get("prix_actuel")
                .or_else(|| market.get("price"))
                .cloned()
                .unwrap_or(Value::Null),
            "pe_ratio": market.get("pe_ratio").cloned().unwrap_or(Value::Null),
            "revenue_growth": market.get("revenue_growth").cloned().unwrap_or(Value::Null),
            "profit_margin": market.get("profit_margin").cloned().unwrap_or(Value::Null),
            "debt_to_equity": market.get("debt_to_equity").cloned().unwrap_or(Value::Null),
            "source": market.get("source").cloned().unwrap_or(Value::Null),
            // Quote currency of the spot (parallel field, 2026-12-26): the
            // position sync and the LLM context need it to tell a DKK / GBp
            // listing apart from the EUR position values.
            "currency": market.get("currency").cloned().unwrap_or(Value::Null)
        }),
        json!({
            "articles": news_items,
            "sources": sources
        }),
        issues,
    )
}

pub(crate) fn infer_issue_code(error: &anyhow::Error) -> String {
    error
        .to_string()
        .split(':')
        .next()
        .unwrap_or("enrichment_fetch_failed")
        .to_string()
}

// ── Holdings metadata enrichment (Phase 1: cross-account context) ────────────
//
// Extracts an enriched per-account view of `holdings_accounts` from the Finary
// API response. The result feeds `snapshot.holdings_accounts`, which is the
// LLM-only view used to build cross-account context. `snapshot.accounts` (the
// UI contract) is built separately from positions and is NOT affected.
//
// The `kind` field is computed structurally — no name/institution regex — so
// the classification works generically across any Finary deployment:
//   - `liability`   for a loan, or when `total_value < 0`
//   - `investment`  when `securities_count > 0`
//   - `cash_only`   when `securities_count == 0 && fiats_sum_eur > 0`
//   - `other`       otherwise (real estate manual, non-EUR-only, etc.)
//
// `institution_provider_categories` is the raw list of strings observed in
// `acct.institution_connection.institution_provider.account_types[].name`.
// Real values observed in production: "stocks", "checkings", "savings",
// "cryptos", "real_estate", "loans".
pub(crate) fn build_holdings_metadata(holdings_accounts: &[Value]) -> Vec<Value> {
    holdings_accounts.iter().map(build_holdings_entry).collect()
}

fn build_holdings_entry(acct: &Value) -> Value {
    let name = acct.get("name").and_then(|v| v.as_str()).unwrap_or_default().to_string();
    let slug = acct.get("slug").and_then(|v| v.as_str()).unwrap_or_default().to_string();
    let institution_name = acct.get("institution")
        .and_then(|v| v.get("name"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let securities_count = acct.get("securities")
        .and_then(|v| v.as_array())
        .map(|a| a.len())
        .unwrap_or(0);
    // `null` = no EUR amount given: left out of the aggregates, never 0 nor
    // the native balance.
    let total_value = crate::finary_valuation::account_eur_value(acct);
    let total_gain = crate::finary_valuation::account_eur_gain(acct).unwrap_or(0.0);

    // Cash by currency: each `fiat` in `fiats[]` is in its local currency.
    // Keep them separate — the LLM uses this to recommend cash sourcing.
    let mut cash_by_currency: std::collections::HashMap<String, f64> =
        std::collections::HashMap::new();
    if let Some(fiats) = acct.get("fiats").and_then(|v| v.as_array()) {
        for fiat in fiats {
            let code = crate::finary_valuation::fiat_currency(fiat).to_string();
            *cash_by_currency.entry(code).or_insert(0.0) += crate::finary_valuation::fiat_amount(fiat);
        }
    }
    let fiats_sum_eur = cash_by_currency.get("EUR").copied().unwrap_or(0.0);
    let cash_eur = fiats_sum_eur;

    let kind = if crate::finary_valuation::is_loan_account(acct) {
        "liability"
    } else {
        classify_holding_kind(securities_count, fiats_sum_eur, total_value.unwrap_or(0.0))
    };

    let institution_provider_categories: Vec<Value> = acct
        .get("institution_connection")
        .and_then(|ic| ic.get("institution_provider"))
        .and_then(|ip| ip.get("account_types"))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|t| t.get("name").and_then(|n| n.as_str()).map(String::from))
                .map(Value::String)
                .collect()
        })
        .unwrap_or_default();

    // Serialize `cash_by_currency` deterministically (sorted by key) for stable output.
    let mut currency_keys: Vec<String> = cash_by_currency.keys().cloned().collect();
    currency_keys.sort();
    let mut cash_by_currency_obj = serde_json::Map::new();
    for code in &currency_keys {
        cash_by_currency_obj.insert(code.clone(), json!(cash_by_currency[code]));
    }

    json!({
        "name": name,
        "slug": slug,
        "institution_name": institution_name,
        "kind": kind,
        "institution_provider_categories": institution_provider_categories,
        "total_value": total_value,
        "total_gain": total_gain,
        "securities_count": securities_count,
        "cash": cash_eur,
        "cash_by_currency": Value::Object(cash_by_currency_obj),
    })
}

/// Structural classification of a Finary holdings_account into a coarse kind.
///
/// Rules apply in order — `liability` wins over `investment` (a margin/loan
/// account with negative net value is still a liability). `cash_only` requires
/// strictly positive EUR cash (other-currency-only accounts fall into `other`).
pub(crate) fn classify_holding_kind(
    securities_count: usize,
    fiats_sum_eur: f64,
    total_value: f64,
) -> &'static str {
    if total_value < 0.0 {
        return "liability";
    }
    if securities_count > 0 {
        return "investment";
    }
    if fiats_sum_eur > 0.0 {
        return "cash_only";
    }
    "other"
}

/// Aggregate portfolio-level summary from holdings metadata.
///
/// Tie-break for `value_by_institution_provider_category`: when a holdings
/// account exposes multiple categories (rare in practice), the account's full
/// value is attributed to the FIRST category in the `account_types[]` list —
/// for a liability, to its loan category when listed (the list is the bank's
/// whole offer: a debt must not be subtracted from its current accounts).
/// Documented in `docs/finary-snapshot-schema.md`.
pub(crate) fn build_portfolio_summary(holdings_metadata: &[Value]) -> Value {
    let mut total_value = 0.0_f64;
    let mut total_cash_eur = 0.0_f64;
    let mut cash_by_currency: std::collections::HashMap<String, f64> =
        std::collections::HashMap::new();
    let mut value_by_kind: std::collections::HashMap<String, f64> =
        std::collections::HashMap::new();
    let mut value_by_category: std::collections::HashMap<String, f64> =
        std::collections::HashMap::new();

    for entry in holdings_metadata {
        let value = entry.get("total_value").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let cash_eur = entry.get("cash").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let kind = entry.get("kind").and_then(|v| v.as_str()).unwrap_or("other").to_string();

        let is_liability = kind == "liability";
        total_value += value;
        total_cash_eur += cash_eur;
        *value_by_kind.entry(kind).or_insert(0.0) += value;

        if let Some(map) = entry.get("cash_by_currency").and_then(|v| v.as_object()) {
            for (code, amount) in map {
                let amt = amount.as_f64().unwrap_or(0.0);
                if amt != 0.0 {
                    *cash_by_currency.entry(code.clone()).or_insert(0.0) += amt;
                }
            }
        }

        if let Some(categories) = entry.get("institution_provider_categories").and_then(|v| v.as_array()) {
            let names = || categories.iter().filter_map(|v| v.as_str());
            let loan = names().find(|name| is_liability && matches!(*name, "loan" | "loans"));
            if let Some(first) = loan.or_else(|| names().next()) {
                *value_by_category.entry(first.to_string()).or_insert(0.0) += value;
            }
        }
    }

    // Deterministic serialization (sorted keys) for stable diffs and tests.
    let to_sorted_map = |map: std::collections::HashMap<String, f64>| -> Value {
        let mut keys: Vec<String> = map.keys().cloned().collect();
        keys.sort();
        let mut obj = serde_json::Map::new();
        for k in &keys {
            obj.insert(k.clone(), json!(map[k]));
        }
        Value::Object(obj)
    };

    json!({
        "total_value": total_value,
        "total_cash_eur": total_cash_eur,
        "cash_by_currency": to_sorted_map(cash_by_currency),
        "value_by_kind": to_sorted_map(value_by_kind),
        "value_by_institution_provider_category": to_sorted_map(value_by_category),
        "account_count": holdings_metadata.len(),
    })
}

/// Aggregate `cash_by_currency` across all holdings entries.
/// Used to enrich snapshot top-level with multi-currency cash visibility,
/// while keeping `snapshot.cash` (EUR only) for backward compatibility.
pub(crate) fn aggregate_cash_by_currency(holdings_metadata: &[Value]) -> Value {
    let mut totals: std::collections::HashMap<String, f64> = std::collections::HashMap::new();
    for entry in holdings_metadata {
        if let Some(map) = entry.get("cash_by_currency").and_then(|v| v.as_object()) {
            for (code, amount) in map {
                let amt = amount.as_f64().unwrap_or(0.0);
                if amt != 0.0 {
                    *totals.entry(code.clone()).or_insert(0.0) += amt;
                }
            }
        }
    }
    let mut keys: Vec<String> = totals.keys().cloned().collect();
    keys.sort();
    let mut obj = serde_json::Map::new();
    for k in &keys {
        obj.insert(k.clone(), json!(totals[k]));
    }
    Value::Object(obj)
}

// ── Cross-account context (Phase 1: synthesis prompt enrichment) ────────────
//
// Builds the `cross_account_context` block stored on `run_state` and
// surfaced to the per-account synthesis prompt. The goal is to let the LLM:
//
//   1. Recommend lifting cash from a livret / compte courant instead of
//      selling a position, when `value_by_kind.cash_only` or a `savings` /
//      `checkings` category holds enough.
//   2. Avoid recommending a reinforcement of a ticker already top-weighted
//      on another account.
//   3. Stay aware of cross-account thematic concentration.
//
// The synthesis itself MUST remain centered on the target account — this is
// reinforced by an explicit instruction block in the prompt.
pub(crate) fn build_cross_account_context(
    snapshot: &Value,
    target_account: &str,
    cross_account_themes: Value,
) -> Value {
    let holdings_metadata = snapshot
        .get("holdings_accounts")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let portfolio_summary = snapshot
        .get("portfolio_summary")
        .cloned()
        .unwrap_or_else(|| json!({}));

    let all_positions = snapshot
        .get("positions")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let other_accounts: Vec<Value> = holdings_metadata
        .iter()
        .filter(|entry| {
            // Exclude the target account. Holdings_accounts identifies by
            // `name`; the target account is identified by the same string
            // value used in `positions[].compte`.
            let name = entry.get("name").and_then(|v| v.as_str()).unwrap_or("");
            name != target_account
        })
        .map(|entry| compact_other_account(entry, &all_positions))
        .collect();

    json!({
        "target_account": target_account,
        "other_accounts": other_accounts,
        "portfolio_totals": portfolio_summary,
        "cross_account_themes": cross_account_themes,
    })
}

fn compact_other_account(entry: &Value, all_positions: &[Value]) -> Value {
    let name = entry.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let slug = entry.get("slug").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let institution_name = entry.get("institution_name").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let kind = entry.get("kind").and_then(|v| v.as_str()).unwrap_or("other").to_string();
    let categories = entry.get("institution_provider_categories").cloned().unwrap_or_else(|| json!([]));
    let total_value = entry.get("total_value").and_then(|v| v.as_f64());
    let cash_by_currency = entry.get("cash_by_currency").cloned().unwrap_or_else(|| json!({}));

    let mut compact = serde_json::Map::new();
    compact.insert("slug".into(), Value::String(slug));
    compact.insert("name".into(), Value::String(name.clone()));
    compact.insert("institution_name".into(), Value::String(institution_name));
    compact.insert("kind".into(), Value::String(kind.clone()));
    compact.insert("institution_provider_categories".into(), categories);
    compact.insert("total_value_eur".into(), json!(total_value));
    compact.insert("cash_by_currency".into(), cash_by_currency);

    // top_positions: only for `investment` accounts (other kinds have none).
    if kind == "investment" {
        compact.insert("top_positions".into(), top_positions_for(&name, all_positions));
    }

    Value::Object(compact)
}

fn top_positions_for(account_name: &str, all_positions: &[Value]) -> Value {
    let mut filtered: Vec<&Value> = all_positions
        .iter()
        .filter(|p| as_text(p.get("compte")) == account_name)
        .collect();
    // Valued lines only (`position_eur_value`): an unconverted foreign line
    // has no weight to rank.
    filtered.retain(|p| position_eur_value(p).is_some());
    let value_of = |p: &Value| position_eur_value(p).unwrap_or(0.0);
    filtered.sort_by(|a, b| value_of(b).partial_cmp(&value_of(a)).unwrap_or(std::cmp::Ordering::Equal));
    let total_value: f64 = filtered.iter().map(|p| value_of(p)).sum();
    let top: Vec<Value> = filtered.iter().take(3).map(|p| {
        let value = value_of(p);
        json!({
            "ticker": as_text(p.get("ticker")),
            "nom": as_text(p.get("nom")),
            "weight_pct": compute_weight_pct(value, total_value),
        })
    }).collect();
    Value::Array(top)
}

/// Render the cross-account section that gets injected into both
/// `build_synthesis_prompt` (codex MCP path) and `build_report_prompt`
/// (native path). Same text in both ensures 3-mode parity
/// per `product_llm_mode_parity_2026_04.md`.
///
/// Only what can weigh on an arbitration: an account without cash, listed
/// position or valued financial content (property, empty or closed account)
/// and a zero total are left out. A debt and an account whose EUR value is
/// unknown are kept.
///
/// Returns empty string when:
///   - `context` is null or missing the `other_accounts` array
///   - no other account is left AND there are no cross-account themes
///     (single-account user — no need to clutter the prompt).
pub(crate) fn build_cross_account_prompt_section(context: &Value) -> String {
    let target = context.get("target_account").and_then(|v| v.as_str()).unwrap_or("");
    let others: Vec<String> = match context.get("other_accounts").and_then(|v| v.as_array()) {
        Some(arr) => arr.iter().filter_map(cross_account_line).collect(),
        None => return String::new(),
    };
    let themes = context
        .get("cross_account_themes")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    if others.is_empty() && themes.is_empty() {
        return String::new();
    }

    let mut lines = vec![String::new(), "## Contexte cross-account (pour arbitrage uniquement)".to_string()];
    let totals = context.get("portfolio_totals").cloned().unwrap_or_else(|| json!({}));
    let has_debts = totals.pointer("/value_by_kind/liability").is_some();
    let net_of_debts = if has_debts { " (dettes deduites)" } else { "" };
    for (label, key, note) in [
        ("Valeur totale portefeuille (EUR)", "total_value", net_of_debts),
        ("Cash total mobilisable (EUR)", "total_cash_eur", ""),
    ] {
        if let Some(amount) = totals.get(key).and_then(|v| v.as_f64()).filter(|v| shows(*v)) {
            lines.push(format!("- {label}: {amount:.0}{note}"));
        }
    }
    for (label, key) in [
        ("Cash multi-devises", "cash_by_currency"),
        ("Repartition par type structurel", "value_by_kind"),
        ("Repartition par categorie Finary", "value_by_institution_provider_category"),
    ] {
        if let Some(map) = totals.get(key).and_then(compact_map_inline) {
            lines.push(format!("- {label}: {map}"));
        }
    }
    if !others.is_empty() {
        lines.push(format!("- Autres comptes ({}):", others.len()));
        lines.extend(others);
    }

    if !themes.is_empty() {
        lines.push("- Themes communs detectes sur d'autres comptes:".to_string());
        for theme in &themes {
            let name = theme.get("theme").and_then(|v| v.as_str()).unwrap_or("?");
            let tickers = theme.get("tickers").and_then(|v| v.as_array())
                .map(|arr| arr.iter().filter_map(|t| t.as_str()).collect::<Vec<_>>().join(", "))
                .unwrap_or_default();
            let accounts = theme.get("accounts").and_then(|v| v.as_array())
                .map(|arr| arr.iter().filter_map(|t| t.as_str()).collect::<Vec<_>>().join(", "))
                .unwrap_or_default();
            lines.push(format!("  - \"{name}\": tickers [{tickers}] presents sur comptes [{accounts}]"));
        }
    }

    lines.push(String::new());
    lines.push(format!(
        "INSTRUCTION: la synthese reste centree sur \"{target}\". Utilise ce"
    ));
    lines.push("contexte UNIQUEMENT pour:".to_string());
    lines.push("1. Si tu proposes de lever du cash : signale d'abord si du cash mobilisable".to_string());
    lines.push("   existe ailleurs (kind=cash_only ou categorie savings/checkings) au lieu".to_string());
    lines.push("   de vendre.".to_string());
    lines.push("2. Evite de recommander un renforcement d'une position deja en top".to_string());
    lines.push("   position d'un autre compte (signaler la redondance cross-account).".to_string());
    lines.push("3. Coherence thematique : si un theme est deja dominant sur un autre".to_string());
    lines.push("   compte, en tenir compte.".to_string());

    lines.join("\n")
}

/// Whether an amount is more than « 0 » once rounded to the euro.
fn shows(amount: f64) -> bool {
    amount.abs() >= 0.5
}

/// `{EUR=120, USD=800}`, without the zero entries (`None`: nothing left).
fn compact_map_inline(value: &Value) -> Option<String> {
    let mut entries: Vec<(&String, f64)> = value
        .as_object()?
        .iter()
        .filter_map(|(k, v)| v.as_f64().filter(|v| shows(*v)).map(|v| (k, v)))
        .collect();
    entries.sort_by(|a, b| a.0.cmp(b.0));
    let inner: Vec<String> = entries.iter().map(|(k, v)| format!("{k}={v:.0}")).collect();
    (!inner.is_empty()).then(|| format!("{{{}}}", inner.join(", ")))
}

/// One other account of the cross-account section, `None` when it has nothing
/// to arbitrate with.
fn cross_account_line(entry: &Value) -> Option<String> {
    let field = |key: &str| entry.get(key).and_then(|v| v.as_str()).unwrap_or("?");
    let kind = entry.get("kind").and_then(|v| v.as_str()).unwrap_or("other");
    let categories: Vec<&str> = entry
        .get("institution_provider_categories")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|c| c.as_str()).collect())
        .unwrap_or_default();
    let value = entry.get("total_value_eur").and_then(|v| v.as_f64()).filter(|v| shows(*v));
    let cash = entry.get("cash_by_currency").and_then(compact_map_inline);
    let tops: Vec<String> = entry
        .get("top_positions")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .map(|p| {
            let ticker = p.get("ticker").and_then(|v| v.as_str()).unwrap_or("?");
            format!("{ticker}({:.0}%)", p.get("weight_pct").and_then(|v| v.as_f64()).unwrap_or(0.0))
        })
        .collect();
    // Stated without a EUR amount: unknown, not empty.
    let unconverted = entry.get("total_value_eur").is_some_and(Value::is_null);
    let debt = value.is_some() && kind == "liability";
    // A property has a value but no provider category.
    let financial_value = value.filter(|v| *v > 0.0 && !categories.is_empty());
    if cash.is_none() && tops.is_empty() && financial_value.is_none() && !debt && !unconverted {
        return None;
    }
    let mut line = format!(
        "  - \"{}\" ({}, kind={kind}, categories=[{}])",
        field("name"),
        field("institution_name"),
        categories.join(",")
    );
    if let Some(value) = value {
        line.push_str(&format!(" valeur={value:.0}EUR"));
    } else if unconverted {
        line.push_str(" valeur=non convertie en EUR");
    }
    if let Some(cash) = cash {
        line.push_str(&format!(" cash={cash}"));
    }
    if !tops.is_empty() {
        line.push_str(&format!(" top: {}", tops.join(", ")));
    }
    Some(line)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_collection_state(
    snapshot: &Value,
    positions: &[Value],
    market: &Map<String, Value>,
    news: &Map<String, Value>,
    technicals: &Map<String, Value>,
    quality: &Value,
    collection_issues: &[Value],
    failures: &[Value],
    source_mode: &str,
    source_status: &str,
    source_details: &Value,
    hydration: &Value,
    cross_account_context: Option<&Value>,
) -> Value {
    let mut state = json!({
        "portfolio": {
            "positions": positions,
            "accounts": snapshot.get("accounts").cloned().unwrap_or_else(|| json!([])),
            "valeur_totale": snapshot.get("valeur_totale").cloned().unwrap_or_else(|| json!(0.0)),
            "plus_value_totale": snapshot.get("plus_value_totale").cloned().unwrap_or_else(|| json!(0.0)),
            "liquidites": snapshot.get("liquidites").cloned().unwrap_or_else(|| json!(0.0)),
            // P0-81: parallel known flag (see parse_positions_text). Defaults to
            // false (unknown) when absent — the safe stance for the LLM.
            "liquidites_known": snapshot.get("liquidites_known").cloned().unwrap_or_else(|| json!(false))
        },
        "transactions": snapshot.get("transactions").cloned().unwrap_or_else(|| json!([])),
        "orders": snapshot.get("orders").cloned().unwrap_or_else(|| json!([])),
        "market": Value::Object(market.clone()),
        "news": Value::Object(news.clone()),
        // Server-computed 250d technicals (SMA/RSI/MACD/ATR/52w). Parallel to
        // `market` — never replaces it. Empty map when the endpoint is
        // unavailable; consumers fall back to "non disponible".
        "technicals": Value::Object(technicals.clone()),
        "quality": quality.clone(),
        "collection_issues": {
            "count": collection_issues.len(),
            "items": collection_issues
        },
        "enrichment": {
            "status": if failures.is_empty() { "success" } else { "degraded" },
            "failures": failures
        },
        "source_ingestion": {
            "mode": source_mode,
            "status": source_status,
            "connector": if source_mode == "finary" { "finary-connector" } else { "csv" },
            "updated_at": crate::now_iso_string(),
            "used_latest_snapshot": source_details.get("used_latest_snapshot").cloned().unwrap_or_else(|| json!(false)),
            "latest_snapshot_saved_at": source_details.get("latest_snapshot_saved_at").cloned().unwrap_or(Value::Null),
            "degradation_reason": source_details.get("degradation_reason").cloned().unwrap_or(Value::Null)
        },
        "normalization": Value::Null,
        "line_memory_hydration": hydration.clone()
    });
    if let Some(ctx) = cross_account_context {
        if let Some(obj) = state.as_object_mut() {
            obj.insert("cross_account_context".to_string(), ctx.clone());
        }
    }
    state
}

#[cfg(test)]
mod tests {
    use super::*;

    /// P1-61 — pin the single source of truth for the weight formula. Two
    /// call sites (`top_positions_for`, `enrich_recommendations_with_weight`)
    /// depend on identical rounding behaviour; this test prevents drift.
    #[test]
    fn compute_weight_pct_rounds_to_one_decimal() {
        assert_eq!(compute_weight_pct(8000.0, 100_000.0), 8.0);
        assert_eq!(compute_weight_pct(12_345.6, 100_000.0), 12.3);
        // Halfway rounding: 12.35 → 12.4 (banker's or simple? f64 math here
        // routes to .round() which is "round half away from zero" → 12.4).
        assert_eq!(compute_weight_pct(12_350.0, 100_000.0), 12.4);
    }

    #[test]
    fn compute_weight_pct_returns_zero_on_empty_total() {
        // No portfolio yet → never divide by zero.
        assert_eq!(compute_weight_pct(123.0, 0.0), 0.0);
        assert_eq!(compute_weight_pct(0.0, 0.0), 0.0);
        // Negative total is treated the same way (defensive).
        assert_eq!(compute_weight_pct(50.0, -10.0), 0.0);
    }

    #[test]
    fn compute_weight_pct_clamps_value_zero() {
        // value = 0 → 0 regardless of total.
        assert_eq!(compute_weight_pct(0.0, 100_000.0), 0.0);
    }

    // ── Market-row spot key: consume the canonical `prix_actuel` ──────
    //
    // The alfred-api now emits the spot price under the single canonical
    // `prix_actuel` key (de-duplicated from the legacy `price`/`prix_actuel`
    // pair — see alfred-api `enrichment::canonicalize_spot_field`). The
    // desktop's market_row builder must read that key, with a `price`
    // fallback retained for transition safety (fresh desktop ↔ older API).

    /// Stub `request_fn` for `fetch_ticker_enrichment`: returns a market
    /// payload keyed on `path`. The market_row spot price is driven by the
    /// `MARKET_STUB` thread-local so each test can vary the API shape
    /// (canonical `prix_actuel`, legacy `price`, or both).
    fn stub_request(
        _method: &str,
        _host: &str,
        _port: u16,
        path: &str,
        _body: Option<&str>,
        _timeout: Option<u64>,
    ) -> Result<Value> {
        if path.starts_with("/market/spot") {
            Ok(json!({ "market": MARKET_STUB.with(|m| m.borrow().clone()) }))
        } else {
            // /news — empty, irrelevant to the spot-key contract.
            Ok(json!({ "news": { "items": [] } }))
        }
    }

    thread_local! {
        static MARKET_STUB: std::cell::RefCell<Value> = std::cell::RefCell::new(Value::Null);
    }

    fn run_enrichment_with_market(market: Value) -> Value {
        MARKET_STUB.with(|m| *m.borrow_mut() = market);
        let (market_row, _news, _issues) =
            fetch_ticker_enrichment("MC", Some("LVMH"), Some("FR0000121014"), None, stub_request);
        market_row
    }

    #[test]
    fn market_row_reads_canonical_prix_actuel_from_api() {
        // API emits the canonical key → desktop surfaces it verbatim.
        let row = run_enrichment_with_market(json!({
            "symbol": "1rPMC",
            "prix_actuel": 712.4,
            "pe_ratio": 24.0,
            "source": "boursorama:spot"
        }));
        assert_eq!(row.get("prix_actuel").and_then(|v| v.as_f64()), Some(712.4));
        assert_eq!(row.get("source").and_then(|v| v.as_str()), Some("boursorama:spot"));
    }

    #[test]
    fn market_row_falls_back_to_legacy_price_key() {
        // Transition safety: a not-yet-redeployed API still emitting `price`
        // must still populate the desktop's `prix_actuel`.
        let row = run_enrichment_with_market(json!({
            "symbol": "1rPMC",
            "price": 712.4,
            "pe_ratio": 24.0,
            "source": "boursorama:spot"
        }));
        assert_eq!(row.get("prix_actuel").and_then(|v| v.as_f64()), Some(712.4));
    }

    #[test]
    fn market_row_prefers_canonical_when_both_keys_present() {
        // A legacy dual-key entry (should not happen post-fix, but defend):
        // the canonical `prix_actuel` wins over the stale `price`.
        let row = run_enrichment_with_market(json!({
            "symbol": "ASML",
            "price": 0.19,
            "prix_actuel": 179.08,
            "source": "yahoo:spot"
        }));
        assert_eq!(row.get("prix_actuel").and_then(|v| v.as_f64()), Some(179.08));
    }

    // ── Spot quote currency vs position currency (DKK spot on EUR line) ──

    /// Generic fixture: a Copenhagen-listed share held in a EUR account.
    /// Finary values the line in EUR (cost 40 €, price 36.70 €); the Yahoo
    /// spot of the `.CO` listing is quoted in DKK (273.95).
    fn eur_position_of_dkk_listing() -> Value {
        json!({
            "ticker": "DKSHARE", "isin": "DK0000000001",
            "resolved_symbol": "DKSHARE.CO",
            "quantite": 20.0, "prix_revient": 40.0,
            "prix_actuel": 36.70, "valeur_actuelle": 734.0,
            "plus_moins_value": -66.0, "plus_moins_value_pct": -8.25,
        })
    }

    #[test]
    fn foreign_currency_spot_never_overwrites_eur_position_values() {
        let mut pos = eur_position_of_dkk_listing();
        let market = json!({
            "prix_actuel": 273.95, "currency": "DKK",
            "source": "yahoo:spot:resolved:DKSHARE.CO",
        });
        let outcome = sync_position_from_market(&mut pos, &market);
        assert_eq!(outcome, SpotSync::CurrencyMismatch { quote_currency: "DKK".into(), line_unpriced: false });
        assert_eq!(outcome.data_quality_reason(), Some("spot_currency_mismatch"));
        assert!(!outcome.applied());
        assert_eq!(pos["prix_actuel"].as_f64(), Some(36.70), "EUR price must survive a DKK spot");
        assert_eq!(pos["valeur_actuelle"].as_f64(), Some(734.0));
        assert_eq!(pos["plus_moins_value"].as_f64(), Some(-66.0));
        assert_eq!(pos["plus_moins_value_pct"].as_f64(), Some(-8.25));
    }

    #[test]
    fn market_row_carries_the_quote_currency() {
        let row = run_enrichment_with_market(json!({
            "symbol": "DKSHARE.CO", "prix_actuel": 273.95, "currency": "DKK",
            "source": "yahoo:spot:resolved:DKSHARE.CO"
        }));
        assert_eq!(row.get("currency").and_then(|v| v.as_str()), Some("DKK"));
        // An API payload without the field projects `null`, never a guess.
        let legacy = run_enrichment_with_market(json!({
            "prix_actuel": 712.4, "source": "boursorama:spot"
        }));
        assert!(legacy.get("currency").is_some_and(|v| v.is_null()));
    }

    #[test]
    fn pence_quoted_lse_spot_is_a_currency_mismatch_not_a_price() {
        // LSE quotes in GBp (pence): 1 234.5 GBp = 12.345 GBP. Minor units
        // must never pass as EUR nor as GBP.
        let mut pos = json!({
            "ticker": "UKSHARE", "resolved_symbol": "UKSHARE.L",
            "quantite": 10.0, "prix_revient": 14.0, "prix_actuel": 14.5,
            "valeur_actuelle": 145.0,
        });
        let market = json!({ "prix_actuel": 1234.5, "currency": "GBp", "source": "yahoo:spot:resolved:UKSHARE.L" });
        assert_eq!(
            sync_position_from_market(&mut pos, &market),
            SpotSync::CurrencyMismatch { quote_currency: "GBp".into(), line_unpriced: false }
        );
        assert_eq!(pos["valeur_actuelle"].as_f64(), Some(145.0));
    }

    #[test]
    fn eur_quoted_spot_still_revalues_the_position() {
        // Regression: the EUR listing path is unchanged.
        let mut pos = eur_position_of_dkk_listing();
        let market = json!({ "prix_actuel": 38.0, "currency": "EUR", "source": "boursorama:spot" });
        let outcome = sync_position_from_market(&mut pos, &market);
        assert_eq!(outcome, SpotSync::Applied);
        assert_eq!(outcome.data_quality_reason(), None);
        assert_eq!(pos["prix_actuel"].as_f64(), Some(38.0));
        assert_eq!(pos["valeur_actuelle"].as_f64(), Some(760.0));
        assert_eq!(pos["plus_moins_value"].as_f64(), Some(-40.0));
        let pct = pos["plus_moins_value_pct"].as_f64().unwrap();
        assert!((pct - -5.0).abs() < 1e-9, "{pct}");
    }

    #[test]
    fn unknown_spot_currency_over_an_own_price_is_a_diagnostic_not_a_data_issue() {
        // Legacy cache entry without `currency` over a Finary-priced line:
        // the authoritative EUR price stays and nothing is wrong with the
        // line's data (≈17 lines per run until the server backfills the
        // currency) — a log line, never a user-facing data-quality issue.
        let mut pos = eur_position_of_dkk_listing();
        let market = json!({ "prix_actuel": 273.95, "source": "unknown+refresh" });
        let outcome = sync_position_from_market(&mut pos, &market);
        assert_eq!(outcome, SpotSync::CurrencyUnknown);
        assert_eq!(outcome.data_quality_reason(), None);
        assert_eq!(spot_sync_issue(&outcome, &market), None);
        assert_eq!(outcome.diagnostic_note(), Some("spot_currency_unknown"));
        assert_eq!(pos["prix_actuel"].as_f64(), Some(36.70));
    }

    /// CSV reconcile row of a US share (no price of its own) whose only spot
    /// is quoted in USD: the line stays unpriced and says so — it is never
    /// valued at 0 nor at cost in the totals and weights.
    #[test]
    fn foreign_spot_on_an_unpriced_line_marks_it_unconverted_and_out_of_totals() {
        let mut csv = json!({
            "ticker": "USSHARE", "resolved_symbol": "USSHARE", "quantite": 10.0,
            "prix_revient": 50.0, "prix_actuel": 0.0, "valeur_actuelle": 0.0, "plus_moins_value": 0.0,
        });
        let usd = json!({ "prix_actuel": 182.3, "currency": "USD", "source": "yahoo:spot:resolved:USSHARE" });
        let outcome = sync_position_from_market(&mut csv, &usd);
        assert_eq!(outcome, SpotSync::CurrencyMismatch { quote_currency: "USD".into(), line_unpriced: true });
        assert_eq!(csv[UNCONVERTED_QUOTE_FIELD], json!("USD"));
        assert_eq!(position_eur_value(&csv), None, "an unconverted line has no EUR value");
        let issue = spot_sync_issue(&outcome, &usd).expect("visible issue");
        assert_eq!(issue.reason, "spot_currency_mismatch");
        assert!(issue.detail.contains("unpriced"), "{}", issue.detail);

        let priced = json!({ "ticker": "EUSHARE", "valeur_actuelle": 1000.0, "plus_moins_value": 120.0 });
        let rows = vec![priced.clone(), csv.clone()];
        assert_eq!(valued_positions_total(&rows), 1000.0);
        assert_eq!(valued_positions_gain(&rows), 120.0);
        assert_eq!(unconverted_positions(&rows), vec![("USSHARE".to_string(), "USD".to_string())]);

        // A later EUR spot prices the line: the mark is cleared.
        let eur = json!({ "prix_actuel": 168.0, "currency": "EUR", "source": "boursorama:spot" });
        assert_eq!(sync_position_from_market(&mut csv, &eur), SpotSync::Applied);
        assert!(csv.get(UNCONVERTED_QUOTE_FIELD).is_none());
        assert_eq!(position_eur_value(&csv), Some(1680.0));
    }

    #[test]
    fn mismatch_and_unverified_spots_stay_user_visible_issues() {
        let dkk = json!({ "prix_actuel": 273.95, "currency": "DKK", "source": "yahoo:spot:resolved:DKSHARE.CO" });
        let mut pos = eur_position_of_dkk_listing();
        let issue = spot_sync_issue(&sync_position_from_market(&mut pos, &dkk), &dkk).expect("mismatch issue");
        assert_eq!(issue.reason, "spot_currency_mismatch");
        assert_eq!(issue.extra["quote_currency"], json!("DKK"));
        assert_eq!(issue.extra["position_currency"], json!(POSITION_CURRENCY));
        assert_eq!(issue.extra["spot_price"], json!(273.95));

        let unstated = json!({ "price": 12.0, "source": "google_finance:spot" });
        let mut csv = json!({ "ticker": "X", "quantite": 2.0, "prix_revient": 10.0, "prix_actuel": 0.0 });
        let issue = spot_sync_issue(&sync_position_from_market(&mut csv, &unstated), &unstated).expect("unverified issue");
        assert_eq!(issue.reason, "spot_currency_unverified");
        assert_eq!(issue.extra["quote_currency"], Value::Null);

        for silent in [SpotSync::Applied, SpotSync::NoUsablePrice] {
            assert_eq!(spot_sync_issue(&silent, &dkk), None, "{silent:?}");
            assert_eq!(silent.diagnostic_note(), None);
        }
    }

    #[test]
    fn unknown_spot_currency_on_an_unpriced_line_is_applied_but_flagged() {
        // CSV reconcile row (prix_actuel 0): the spot is the only price
        // there is — applied, and flagged as unverified.
        let mut pos = json!({ "ticker": "X", "quantite": 2.0, "prix_revient": 10.0, "prix_actuel": 0.0 });
        let market = json!({ "price": 12.0, "source": "google_finance:spot" });
        let outcome = sync_position_from_market(&mut pos, &market);
        assert_eq!(outcome, SpotSync::AppliedUnverified);
        assert!(outcome.applied());
        assert_eq!(outcome.data_quality_reason(), Some("spot_currency_unverified"));
        assert_eq!(pos["valeur_actuelle"].as_f64(), Some(24.0));
    }

    #[test]
    fn technical_snapshot_is_labelled_with_the_spot_quote_currency() {
        let market = json!({ "prix_actuel": 273.95, "currency": "DKK", "source": "yahoo:spot:resolved:DKSHARE.CO" });
        let mut snap = json!({ "source": "yahoo:chart:resolved:DKSHARE.CO", "indicators": { "high_52w": 409.95 } });
        stamp_technical_quote_currency(&mut snap, &market);
        assert_eq!(snap["currency"].as_str(), Some("DKK"));

        // A server-stated currency always wins.
        let mut server = json!({ "currency": "USD", "indicators": {} });
        stamp_technical_quote_currency(&mut server, &market);
        assert_eq!(server["currency"].as_str(), Some("USD"));

        // PRU fallback (source none, EUR) or unstated currency: no label.
        let mut a = json!({ "indicators": {} });
        stamp_technical_quote_currency(&mut a, &json!({ "prix_actuel": 39.0, "currency": "EUR", "source": "none" }));
        stamp_technical_quote_currency(&mut a, &json!({ "prix_actuel": 39.0, "source": "unknown" }));
        assert!(a.get("currency").is_none());
    }
}
