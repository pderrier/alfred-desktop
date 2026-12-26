# Position valuation and quote currency

> Since v0.5.3 (incident 2026-12-26: a Copenhagen spot, 273.95 DKK, was
> written into a Finary EUR line and faked a +601 % gain). Read before
> touching how a market spot re-values a position or how portfolio totals
> and weights are computed.

## Contract

Every position value is EUR (`prix_actuel`, `prix_revient`,
`valeur_actuelle`, `plus_moins_value`). A market spot carries its quote
currency (`market.currency`, Yahoo casing: `GBp` = pence). The only writer of
a position price from a spot is
`native_collection_helpers::sync_position_from_market`, which returns a
`SpotSync` outcome:

| Outcome | When | Position | Surfaced |
|---|---|---|---|
| `Applied` | spot in EUR | re-valued | — |
| `AppliedUnverified` | currency not stated, line had no price (CSV row) | re-valued from the spot | `spot_currency_unverified` (user-visible) |
| `CurrencyMismatch { line_unpriced: false }` | foreign spot, line has its own price (Finary) | own price kept | `spot_currency_mismatch` (user-visible) |
| `CurrencyMismatch { line_unpriced: true }` | foreign spot, line has no price (CSV foreign holding) | stays unpriced, marked `cours_devise_non_convertie = "<currency>"` | `spot_currency_mismatch` (user-visible) |
| `CurrencyUnknown` | currency not stated, line has its own price | own price kept | **debug log only** (`diagnostic_note`) |
| `NoUsablePrice` | PRU fallback / no price | untouched | — |

User-visible issues are `data_quality_weak` entries in
`run_state.collection_issues` (+ `alfred://collection-issue-detected`), built
by `spot_sync_issue`. `CurrencyUnknown` is not one: the line's own price is
sound and the missing currency is a server-side gap of legacy market cache
entries (≈17 lines per run until the server backfills `currency`).

## Unconverted foreign lines (CSV)

A CSV holding of a foreign listing has no price of its own and no FX
conversion yet: it is marked `UNCONVERTED_QUOTE_FIELD`
(`cours_devise_non_convertie`). One rule for every total and weight —
`position_eur_value(p)` is `None` for such a line:

- `valued_positions_total` / `valued_positions_gain`: CSV reconcile totals,
  per-account run totals (`valeur_totale`, `plus_value_totale`),
  `strategy_context` weights, `enrich_recommendations_with_weight`
  (no `current_weight_pct` for the line), cross-account `top_positions`.
- Synthesis decision context: the row reads
  `non valorisee (cours USD non converti en EUR)` and a
  `LIGNES NON VALORISEES …` line names them; the line's
  `portfolio_context` carries `poids_ligne_pct: null` +
  `devise_non_convertie`.
- UI (`result-view-model.js`, constant mirrored and pinned against the Rust
  source by `test/result-view-model.test.js`): row « — » + « Cours en devise
  étrangère, non converti »; line detail chip with the same label, KPIs
  Valeur / Plus-value « — » (the quote is shown in its currency); allocation
  bar excludes the line (`buildAllocation`).

A later EUR spot clears the mark. Server follow-up: an FX endpoint to convert
such lines instead of leaving them out.
