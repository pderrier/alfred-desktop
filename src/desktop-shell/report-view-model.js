import { normalizeLineProvenance } from "./line-provenance-model.js";
import { SPOT_DIVERGENCE_FIELD, UNCONVERTED_QUOTE_FIELD } from "./result-view-model.js";

function createUiCodedError(code, message) {
  const error = new Error(message || code);
  error.code = code;
  return error;
}

function asNumber(value, fallback = null) {
  if (typeof value === "number" && Number.isFinite(value)) {
    return value;
  }
  return fallback;
}

function asText(value, fallback = "") {
  const normalized = String(value || "").trim();
  return normalized || fallback;
}

function normalizeKeywords(raw) {
  if (!Array.isArray(raw)) {
    return [];
  }
  return raw
    .map((item) => asText(item))
    .filter(Boolean)
    .slice(0, 8);
}

function normalizeNewsItem(item) {
  return {
    title: asText(item?.titre || item?.title, "Untitled"),
    url: asText(item?.url || item?.link, ""),
    source: asText(item?.source, "unknown"),
    date: asText(item?.date || item?.published_at, ""),
    summary: asText(item?.resume || item?.summary, "")
  };
}

export function normalizeLineMemory(raw = {}, fallback = {}) {
  const nested = raw && typeof raw === "object" ? raw : {};
  const base = fallback && typeof fallback === "object" ? fallback : {};
  return {
    // V1 fields (llm_memory_summary, llm_strong_signals, llm_key_history) removed — dead since V2
    deep_news_memory_summary: asText(
      nested?.deep_news_memory_summary || base?.deep_news_memory_summary || base?.deep_news_summary
    ),
    deep_news_selected_url: asText(nested?.deep_news_selected_url || base?.deep_news_selected_url),
    deep_news_seen_urls: Array.isArray(nested?.deep_news_seen_urls)
      ? nested.deep_news_seen_urls
      : Array.isArray(base?.deep_news_seen_urls)
        ? base.deep_news_seen_urls
        : [],
    deep_news_banned_urls: Array.isArray(nested?.deep_news_banned_urls)
      ? nested.deep_news_banned_urls
      : Array.isArray(base?.deep_news_banned_urls)
        ? base.deep_news_banned_urls
        : [],
    // V2 fields — pass through from raw line memory
    signal_history: Array.isArray(nested?.signal_history)
      ? nested.signal_history
      : Array.isArray(base?.signal_history)
        ? base.signal_history
        : [],
    memory_narrative: asText(nested?.memory_narrative || nested?.key_reasoning || base?.memory_narrative || base?.key_reasoning),
    price_tracking: (nested?.price_tracking && typeof nested.price_tracking === "object")
      ? nested.price_tracking
      : (base?.price_tracking && typeof base.price_tracking === "object")
        ? base.price_tracking
        : null,
    news_themes: Array.isArray(nested?.news_themes)
      ? nested.news_themes
      : Array.isArray(base?.news_themes)
        ? base.news_themes
        : [],
    trend: asText(nested?.trend || base?.trend)
  };
}

function normalizeAnalysisDetails(rec, latestRun) {
  const ticker = asText(rec?.ticker).toUpperCase();
  const lineId = asText(rec?.line_id || rec?.id);
  const runMatches =
    latestRun &&
    typeof latestRun === "object" &&
    (!rec?.run_id || asText(rec?.run_id) === asText(latestRun?.run_id));
  const positions = Array.isArray(latestRun?.portfolio?.positions) ? latestRun.portfolio.positions : [];
  const row =
    runMatches && ticker
      ? positions.find((entry) => asText(entry?.ticker).toUpperCase() === ticker) || null
      : null;
  const market =
    runMatches && latestRun?.market && typeof latestRun.market === "object" && ticker
      ? latestRun.market[ticker] || {}
      : {};
  const newsRows =
    runMatches && latestRun?.news && typeof latestRun.news === "object" && ticker
      ? Array.isArray(latestRun.news[ticker]?.articles)
        ? latestRun.news[ticker].articles
        : []
      : [];
  // Technical snapshot — fetched from /market/technicals during collection,
  // stored under `technicals[ticker]` in run_state. Endpoint may not be
  // deployed yet → `null` is the normal degraded state, NOT an error.
  const technical =
    runMatches && latestRun?.technicals && typeof latestRun.technicals === "object" && ticker
      ? latestRun.technicals[ticker] || null
      : null;
  const quality =
    runMatches && latestRun?.quality?.by_ticker && typeof latestRun.quality.by_ticker === "object" && ticker
      ? latestRun.quality.by_ticker[ticker] || null
      : null;
  const enrichmentFailures =
    runMatches && Array.isArray(latestRun?.enrichment?.failures)
      ? latestRun.enrichment.failures.filter((f) => asText(f?.ticker).toUpperCase() === ticker)
      : [];
  // v0.3 (#23): the canonical Yahoo symbol resolved from ISIN at collection
  // time. Surfaced into `details.resolvedSymbol` so the line-modal can render
  // a small "ticker · venue" hint when the canonical symbol carries a Yahoo
  // exchange suffix the user wouldn't otherwise see. Falls through as null
  // when no resolution happened (legacy rows, older server, watchlist
  // without ISIN) — the modal then renders exactly as before.
  const resolvedSymbol = asText(row?.resolved_symbol) || null;
  return {
    line_id: lineId,
    position: row
      ? {
          nom: asText(row?.nom),
          quantite: row?.quantite ?? null,
          prix_revient: row?.prix_revient ?? null,
          poids_pct: row?.poids_pct ?? null,
          prix_actuel: row?.prix_actuel ?? null,
          plus_moins_value_pct: row?.plus_moins_value_pct ?? null,
          // Finary rows carry `valeur_actuelle`, CSV rows `valorisation`.
          valorisation: row?.valorisation ?? row?.valeur_actuelle ?? null,
          // Quote currency of a line left without an EUR price (foreign
          // quote not converted) — out of totals, labelled in the UI.
          [UNCONVERTED_QUOTE_FIELD]: row?.[UNCONVERTED_QUOTE_FIELD] ?? null,
          // Finary price far from the market spot (both EUR prices).
          [SPOT_DIVERGENCE_FIELD]: row?.[SPOT_DIVERGENCE_FIELD] ?? null
        }
      : null,
    ticker,
    resolvedSymbol,
    market:
      market && typeof market === "object"
        ? {
            prix_actuel: market?.prix_actuel ?? null,
            // Quote currency: without it a USD quote would read as EUR.
            currency: market?.currency ?? null,
            pe_ratio: market?.pe_ratio ?? null,
            revenue_growth: market?.revenue_growth ?? null,
            profit_margin: market?.profit_margin ?? null,
            debt_to_equity: market?.debt_to_equity ?? null,
            // P1-57 — GICS sector slug surfaced into the line modal so the chip
            // renders without an extra fetch. Additive field per the snapshot
            // UI contract — never replaces existing market keys.
            sector: typeof market?.sector === "string" ? market.sector : null
          }
        : {},
    news: newsRows.map(normalizeNewsItem),
    quality: quality
      ? {
          missing_market_fundamentals: Array.isArray(quality.missing_market_fundamentals)
            ? quality.missing_market_fundamentals
            : [],
          news_quality_score: quality.news_quality_score ?? null,
          needs_enrichment: quality.needs_enrichment === true,
          reasons: Array.isArray(quality.reasons) ? quality.reasons : []
        }
      : null,
    enrichmentIssues: enrichmentFailures.map((f) => ({
      scope: asText(f?.scope),
      error_code: asText(f?.error_code),
      message: asText(f?.message),
      provider: asText(f?.provider),
      upstream_status: f?.upstream_status ?? null
    })),
    marketSource: market?.source || null,
    // Additive per snapshot UI contract — never mutates existing keys.
    technicalSnapshot: technical,
    analysis: {
      analyse_technique: asText(rec?.analyse_technique),
      analyse_fondamentale: asText(rec?.analyse_fondamentale),
      analyse_sentiment: asText(rec?.analyse_sentiment),
      raisons_principales: Array.isArray(rec?.raisons_principales) ? rec.raisons_principales : [],
      risques: Array.isArray(rec?.risques) ? rec.risques : [],
      catalyseurs: Array.isArray(rec?.catalyseurs) ? rec.catalyseurs : [],
      deep_news_summary: asText(rec?.deep_news_summary),
      deep_news_selected_url: asText(rec?.deep_news_selected_url)
    }
  };
}

function normalizeRecommendation(rec, index, latestRun) {
  const ticker = asText(rec?.ticker, "N/A");
  const name = asText(rec?.nom || rec?.name);
  const signal = asText(rec?.signal, "N/A");
  const conviction = asText(rec?.conviction, "N/A");
  // Watchlist Curation v2 (D1): verdict_validation lives inside the
  // recommendation object (valide | a_surveiller | ecartee). Only watchlist
  // proposals carry it; held positions leave it empty.
  const verdictValidation = asText(rec?.verdict_validation);
  const summary = asText(rec?.summary || rec?.synthese || rec?.analyse, "No summary.");
  const action = asText(rec?.action_recommandee || rec?.action || rec?.decision, "N/A");
  const type = asText(rec?.type, "position");
  const id = asText(rec?.id, `${ticker}_${index + 1}`);
  // Hydrate from position if rec doesn't carry memoire_ligne (LLM recs don't)
  const positionMatch = !rec?.memoire_ligne && latestRun?.portfolio?.positions
    ? (Array.isArray(latestRun.portfolio.positions)
        ? latestRun.portfolio.positions.find((p) => asText(p?.ticker).toUpperCase() === ticker.toUpperCase())
        : null)
    : null;
  const lineMemory = normalizeLineMemory(
    rec?.memoire_ligne || rec?.line_memory || positionMatch?.memoire_ligne,
    rec
  );
  // P1-61 — target_weight_pct is LLM-supplied (may be null/absent).
  // current_weight_pct + weight_delta_pct are Rust-computed (present on
  // every reco that flows through `enrich_recommendations_with_weight`,
  // absent on collected-only entries that bypass the synthesis funnel).
  // We surface them as numbers when finite, otherwise null — the chip
  // renderer treats null as "no chip".
  const targetWeightPct = numberOrNull(rec?.target_weight_pct);
  const currentWeightPct = numberOrNull(rec?.current_weight_pct);
  const weightDeltaPct = numberOrNull(rec?.weight_delta_pct);
  return {
    id,
    lineId: asText(rec?.line_id || id, id),
    // The run this line was analysed in (« En discuter » reads its facts there).
    runId: asText(rec?.run_id),
    ticker,
    name,
    signal,
    conviction,
    verdictValidation,
    summary,
    action,
    type,
    reanalyseAfter: asText(rec?.reanalyse_after),
    reanalyseReason: asText(rec?.reanalyse_reason),
    // When the line was last analysed in full, and the light check that kept
    // its card since (services/stable_lines.rs).
    fullAnalysisDate: asText(rec?.analyse_complete?.date),
    check: rec?.verification?.date
      ? { date: asText(rec.verification.date), reason: asText(rec.verification.raison), note: asText(rec.verification.constat) }
      : null,
    keywords: normalizeKeywords(rec?.badges_keywords),
    targetWeightPct,
    currentWeightPct,
    weightDeltaPct,
    // Per-line provenance recorded by the backend (line_provenance.rs).
    lineProvenance: normalizeLineProvenance(rec?.line_provenance),
    // P2-6 flag stamped by the validator (« données partielles »).
    dataQuality: asText(rec?.data_quality),
    lineMemory,
    details: normalizeAnalysisDetails(rec, latestRun)
  };
}

/// P1-61 — return a finite number or null. Used to coerce LLM/Rust-supplied
/// weight fields. Rejects NaN/Infinity so downstream renderers never face a
/// non-finite chip value.
function numberOrNull(v) {
  if (v === null || v === undefined) return null;
  const n = typeof v === "number" ? v : Number(v);
  return Number.isFinite(n) ? n : null;
}

function buildCollectedOnlyRecommendation(row, index, latestRun) {
  const ticker = asText(row?.ticker, "N/A").toUpperCase();
  const type = asText(row?.type, "position");
  const lineId = asText(row?.line_id, `${type}:${ticker}`);
  const lineMemory = normalizeLineMemory(row?.memoire_ligne || row?.line_memory, row);
  return {
    id: asText(row?.id, lineId || `collected_${index + 1}`),
    lineId,
    runId: asText(latestRun?.run_id),
    ticker,
    name: asText(row?.nom || row?.name),
    signal: "COLLECTED",
    conviction: asText(row?.analysis_status || "pending"),
    verdictValidation: "",
    summary: "Collected data is available for this line, but no LLM recommendation was persisted.",
    action: "Inspect collected data",
    type,
    keywords: [],
    lineProvenance: normalizeLineProvenance(null),
    dataQuality: "",
    lineMemory,
    details: normalizeAnalysisDetails(
      {
        line_id: lineId,
        ticker,
        nom: row?.nom || row?.name,
        type,
        analyse_technique: "",
        analyse_fondamentale: "",
        analyse_sentiment: "",
        raisons_principales: [],
        risques: [],
        catalyseurs: [],
        deep_news_summary: asText(row?.deep_news_summary),
        deep_news_selected_url: asText(row?.deep_news_selected_url)
      },
      latestRun
    )
  };
}

function buildCollectedOnlyRecommendations(latestRun, existingRecommendations = []) {
  const positions = Array.isArray(latestRun?.portfolio?.positions) ? latestRun.portfolio.positions : [];
  if (positions.length === 0) {
    return [];
  }
  const seenLineIds = new Set(
    (Array.isArray(existingRecommendations) ? existingRecommendations : [])
      .map((row) => asText(row?.line_id || row?.lineId || row?.id))
      .filter(Boolean)
  );
  const seenTickers = new Set(
    (Array.isArray(existingRecommendations) ? existingRecommendations : [])
      .map((row) => asText(row?.ticker).toUpperCase())
      .filter(Boolean)
  );
  return positions
    .filter((row) => {
      // Finary states 0 share: not analysed, so nothing to show or to wait for.
      if (row?.ligne_soldee === true) return false;
      const ticker = asText(row?.ticker).toUpperCase();
      const type = asText(row?.type, "position");
      const lineId = asText(row?.line_id, `${type}:${ticker}`);
      if (!ticker) {
        return false;
      }
      return !seenLineIds.has(lineId) && !seenTickers.has(ticker);
    })
    .map((row, index) => buildCollectedOnlyRecommendation(row, index, latestRun));
}

function normalizeActionItem(item, index) {
  const quantity = asNumber(item?.quantity, null);
  const priceLimit = asNumber(item?.limit_price ?? item?.price_limit ?? item?.priceLimit ?? item?.limitPrice, null);
  const estimatedAmountEur = asNumber(item?.estimated_amount_eur ?? item?.estimatedAmountEur, null);
  return {
    id: asText(item?.id, `action_${index + 1}`),
    priority: asText(item?.priority, String(index + 1)),
    action: asText(item?.action || item?.signal, "ACTION"),
    ticker: asText(item?.ticker, ""),
    nom: asText(item?.nom || item?.name, ""),
    orderType: asText(item?.order_type || item?.orderType, "MARKET"),
    quantity,
    priceLimit,
    estimatedAmountEur,
    rationale: asText(item?.rationale || item?.reason, "No rationale provided.")
  };
}

function hasSubstantiveReportPayload(payload) {
  if (!payload || typeof payload !== "object") {
    return false;
  }
  return Boolean(
    asText(payload.synthese_marche) ||
      (Array.isArray(payload.actions_immediates) && payload.actions_immediates.length > 0) ||
      (Array.isArray(payload.recommandations) && payload.recommandations.length > 0)
  );
}

function hasSubstantiveRunPayload(run) {
  if (!run || typeof run !== "object") {
    return false;
  }
  return Boolean(
    hasSubstantiveReportPayload(run?.composed_payload) ||
      (Array.isArray(run?.pending_recommandations) && run.pending_recommandations.length > 0)
  );
}

// ── Unified data source resolution (replaces multi-path fallback cascade) ──
function hasRecos(source) {
  return source && typeof source === "object"
    && Array.isArray(source.recommandations) && source.recommandations.length > 0;
}
function sameRunId(report, run) {
  if (!report || !run) return false;
  const a = String(report.run_id || "").trim();
  const b = String(run.run_id || "").trim();
  return a !== "" && a === b;
}
function resolveDataSource(latestRun, latestReport) {
  if (hasRecos(latestRun?.composed_payload)) return "composed";
  if (Array.isArray(latestRun?.pending_recommandations) && latestRun.pending_recommandations.length > 0) return "pending";
  if (sameRunId(latestReport, latestRun) && hasRecos(latestReport?.payload)) return "artifact";
  return "empty";
}

function parseTimestamp(value) {
  const parsed = Date.parse(String(value || ""));
  return Number.isFinite(parsed) ? parsed : null;
}

function normalizeThemeLabel(value) {
  return asText(value).replace(/\s+/g, " ").trim();
}

function aggregateRisksFromRecommendations(recommendations = []) {
  const riskMap = new Map();
  for (const rec of recommendations) {
    const ticker = asText(rec?.ticker).toUpperCase();
    const risks = Array.isArray(rec?.details?.analysis?.risques)
      ? rec.details.analysis.risques
      : [];
    for (const rawRisk of risks) {
      const label = normalizeThemeLabel(rawRisk);
      if (!label) continue;
      if (!riskMap.has(label)) {
        riskMap.set(label, { risk: label, count: 0, tickers: new Set() });
      }
      const row = riskMap.get(label);
      row.count += 1;
      if (ticker) row.tickers.add(ticker);
    }
  }
  return [...riskMap.values()]
    .map((entry) => ({
      risk: entry.risk,
      count: entry.count,
      tickers: [...entry.tickers].sort(),
    }))
    .sort((a, b) => {
      if (b.count !== a.count) return b.count - a.count;
      return a.risk.localeCompare(b.risk);
    });
}

// P3-52 (2026-05-23) — find the first cross-account theme that meets
// the concentration threshold (`accountCount >= 2 && totalCount >= 4`).
// Returns the matching row or null. Used by the home view to decide
// whether to emit `theme-concentration-detected` and wake the
// `alfred-theme-concentration` overlay trigger (previously dead code).
//
// The thresholds match the trigger's intent : at least 2 accounts
// exposed AND at least 4 distinct positions sharing the theme — both
// criteria together prevent noise from a single account's loud
// sector vs a real cross-portfolio concentration risk.
export function findConcentrationThemeToTrigger(globalThemes) {
  if (!Array.isArray(globalThemes)) return null;
  for (const row of globalThemes) {
    if (!row || typeof row !== "object") continue;
    const accountCount = Number(row.accountCount || 0);
    const totalCount = Number(row.totalCount || 0);
    if (accountCount >= 2 && totalCount >= 4) {
      return {
        theme: row.theme,
        totalCount,
        accountCount,
        accounts: Array.isArray(row.accounts) ? row.accounts : [],
      };
    }
  }
  return null;
}

/**
 * P3-64 (2026-05-23) — pure dedup decision for the
 * theme-concentration-detected event emission.
 *
 * Returns `true` when the orchestrator should fire `notify(...)` on
 * the Alfred overlay, `false` when it must suppress.
 *
 * Behavior :
 *   - If `concentratedTheme` is null → return false (nothing to fire).
 *   - If `currentSnapshotKey` equals `lastNotifiedSnapshotKey` → return
 *     false (already notified for this snapshot ; suppresses re-renders).
 *   - Otherwise → return true (new snapshot, new run, or first time).
 *
 * The caller is responsible for updating its
 * `lastNotifiedSnapshotKey` slot to `currentSnapshotKey` after firing,
 * and for actually invoking `notify()`. This helper makes the
 * decision testable in isolation.
 *
 * Semantics note : `currentSnapshotKey` is computed from
 * `computeHomeSnapshotKey(snapshot)` which INCLUDES `snapshot.runs.length`.
 * That means a freshly completed run legitimately rotates the key and
 * triggers a fresh notify — this is intended ("new run = new context").
 * The overlay's own 24h cooldown is the second line of defense against
 * noisy re-fires.
 */
export function shouldNotifyConcentration(currentSnapshotKey, lastNotifiedSnapshotKey, concentratedTheme) {
  if (!concentratedTheme) return false;
  if (currentSnapshotKey && currentSnapshotKey === lastNotifiedSnapshotKey) return false;
  return true;
}

// P0-20 (2026-05-23) — exported so the home page (`app.js` welcome
// view) can render top cross-portfolio themes directly without
// duplicating the aggregation logic. Consumed via the named import.
export function buildCrossAccountThemeView(snapshot, currentAccount = "") {
  const runs = Array.isArray(snapshot?.runs) ? snapshot.runs : [];
  const latestByAccount = new Map();
  for (const run of runs) {
    const account = asText(run?.account);
    if (!account) continue;
    const runTs = parseTimestamp(run?.updated_at || run?.saved_at || run?.created_at || run?.date) || 0;
    const prev = latestByAccount.get(account);
    if (!prev || runTs > prev.ts) {
      latestByAccount.set(account, { run, ts: runTs });
    }
  }

  const themeMap = new Map();
  for (const [account, holder] of latestByAccount.entries()) {
    const themes = holder?.run?.composed_payload?.theme_concentration?.themes;
    if (!Array.isArray(themes)) continue;
    for (const rawTheme of themes) {
      const label = normalizeThemeLabel(rawTheme?.theme);
      if (!label) continue;
      if (!themeMap.has(label)) {
        themeMap.set(label, { theme: label, totalCount: 0, accounts: new Set() });
      }
      const entry = themeMap.get(label);
      entry.totalCount += asNumber(rawTheme?.count, 0) || 0;
      entry.accounts.add(account);
    }
  }

  const rows = [...themeMap.values()]
    .map((entry) => ({
      theme: entry.theme,
      totalCount: entry.totalCount,
      accountCount: entry.accounts.size,
      accounts: [...entry.accounts].sort(),
      inCurrentAccount: currentAccount ? entry.accounts.has(currentAccount) : false,
    }))
    .sort((a, b) => {
      if (b.accountCount !== a.accountCount) return b.accountCount - a.accountCount;
      if (b.totalCount !== a.totalCount) return b.totalCount - a.totalCount;
      return a.theme.localeCompare(b.theme);
    });
  return rows.slice(0, 8);
}

function buildThemeRiskInsight({ snapshot, latestRun, recommendations, themeConcentration }) {
  const themeRows = Array.isArray(themeConcentration?.themes)
    ? [...themeConcentration.themes]
        .map((entry) => ({
          theme: normalizeThemeLabel(entry?.theme),
          count: asNumber(entry?.count, 0) || 0,
          tickers: Array.isArray(entry?.tickers) ? entry.tickers.filter(Boolean) : [],
        }))
        .filter((entry) => entry.theme)
        .sort((a, b) => (b.count || 0) - (a.count || 0))
    : [];
  const topThemes = themeRows.slice(0, 5);
  const riskRows = aggregateRisksFromRecommendations(recommendations);
  const topRisks = riskRows.slice(0, 5);
  const currentAccount = asText(latestRun?.account);
  const globalThemes = buildCrossAccountThemeView(snapshot, currentAccount);
  const sharedThemeCount = topThemes.filter((theme) =>
    globalThemes.some((row) => row.theme === theme.theme && row.accountCount > 1)
  ).length;

  const highlights = [];
  if (topThemes.length > 0) {
    highlights.push(
      `${topThemes.length} thème${topThemes.length > 1 ? "s" : ""} dominant${topThemes.length > 1 ? "s" : ""} (max ${topThemes[0].count} positions sur ${topThemes[0].theme}).`
    );
  }
  if (topRisks.length > 0) {
    highlights.push(
      `${topRisks.length} risque${topRisks.length > 1 ? "s" : ""} récurrent${topRisks.length > 1 ? "s" : ""} identifié${topRisks.length > 1 ? "s" : ""}; ${topRisks[0].risk}.`
    );
  }
  if (globalThemes.length > 0) {
    highlights.push(
      sharedThemeCount > 0
        ? `${sharedThemeCount} thème${sharedThemeCount > 1 ? "s" : ""} est/sont aussi concentré(s) dans d'autres comptes.`
        : "Les thèmes concentrés semblent plutôt spécifiques à ce compte."
    );
  }

  return {
    topThemes,
    topRisks,
    globalThemes,
    sharedThemeCount,
    highlights,
  };
}

export function buildReportViewModel(dashboardPayload, extras = {}) {
  const snapshot = dashboardPayload?.snapshot || {};
  const latestRun = snapshot.latest_run || null;
  const latestRunSummary =
    snapshot.latest_run_summary && typeof snapshot.latest_run_summary === "object"
      ? snapshot.latest_run_summary
      : {};
  const latestReport = snapshot.latest_report || null;
  const reportHistory = Array.isArray(snapshot.report_history) ? snapshot.report_history : [];
  const latestReportPayload = latestReport?.payload || {};
  const latestHistoricalReport =
    reportHistory.find((report) => hasSubstantiveReportPayload(report?.payload || {})) ||
    reportHistory[0] ||
    null;
  const latestSummary = snapshot.latest_report_summary || {};
  const currentRunPayload =
    latestRun && typeof latestRun === "object" && latestRun.composed_payload && typeof latestRun.composed_payload === "object"
      ? latestRun.composed_payload
      : {};
  const runStatus = asText(latestRunSummary?.status || latestRun?.status).toLowerCase();

  // Unified data source resolution — single cascade, no multi-path fallbacks
  const dataSource = resolveDataSource(latestRun, latestReport);
  const primaryPayload =
    dataSource === "composed" ? currentRunPayload
    : dataSource === "artifact" ? (latestReport?.payload || {})
    : {};
  const effectiveRecommendationsSource =
    dataSource === "composed" ? currentRunPayload.recommandations
    : dataSource === "pending" ? latestRun.pending_recommandations
    : dataSource === "artifact" ? (latestReport?.payload?.recommandations || [])
    : [];
  // Backward compat aliases used downstream
  const latestRunIsAuthoritative = dataSource === "composed" || dataSource === "pending";
  const effectiveArtifactReport = dataSource === "artifact" ? latestReport : null;
  const effectiveArtifactPayload = effectiveArtifactReport?.payload || {};
  const effectiveRunId = latestRun?.run_id || effectiveArtifactReport?.run_id || null;
  const themeConcentration = (latestRunIsAuthoritative
    ? currentRunPayload.theme_concentration
    : effectiveArtifactPayload.theme_concentration) || null;

  const recommendations = Array.isArray(effectiveRecommendationsSource)
    ? effectiveRecommendationsSource.map((row, index) =>
        normalizeRecommendation(
          {
            ...row,
            run_id: effectiveRunId
          },
          index,
          latestRun
        )
      )
    : [];
  const collectedOnlyRecommendations = buildCollectedOnlyRecommendations(latestRun, recommendations);
  const effectiveRecommendations = recommendations.concat(collectedOnlyRecommendations);
  const effectiveActions = Array.isArray(primaryPayload.actions_immediates) && primaryPayload.actions_immediates.length > 0
    ? primaryPayload.actions_immediates
    : Array.isArray(currentRunPayload.actions_immediates)
      ? currentRunPayload.actions_immediates
      : [];
  const NON_ACTIONABLE = new Set(["CONSERVER", "SURVEILLANCE", "HOLD", "WATCH", "MONITOR"]);
  const actionsNow = Array.isArray(effectiveActions)
    ? effectiveActions.map(normalizeActionItem).filter((a) => !NON_ACTIONABLE.has((a.action || "").toUpperCase()))
    : [];
  // Enrich action names from recommendations or positions
  const positions = latestRun?.portfolio?.positions || [];
  for (const action of actionsNow) {
    if (action.nom) continue;
    const upper = (action.ticker || "").toUpperCase();
    const rec = effectiveRecommendations.find((r) => (r.ticker || "").toUpperCase() === upper);
    if (rec?.nom) { action.nom = rec.nom; continue; }
    const pos = positions.find((p) => (p.ticker || "").toUpperCase() === upper);
    if (pos?.nom) { action.nom = pos.nom; }
  }
  const hasPartialArtifacts =
    !effectiveArtifactReport &&
    (effectiveRecommendations.length > 0 ||
      actionsNow.length > 0 ||
      Boolean(asText(currentRunPayload.synthese_marche)) ||
      (Array.isArray(latestRun?.portfolio?.positions) && latestRun.portfolio.positions.length > 0));
  const isRunCompleted = runStatus === "completed" || runStatus === "completed_degraded";
  const artifactState = latestRunIsAuthoritative && isRunCompleted
    ? "final"
    : hasPartialArtifacts
      ? runStatus === "completed_degraded"
        ? "degraded"
        : "partial"
      : effectiveArtifactReport
        ? "final"
        : "empty";
  const fallbackSynthesis =
    asText(currentRunPayload.synthese_marche) ||
    (effectiveRecommendations.length > 0
      ? "Collected line data is available for the latest incomplete or failed run."
      : "");
  return {
    value: asNumber(
      primaryPayload.valeur_portefeuille,
      asNumber(currentRunPayload.valeur_portefeuille, asNumber(latestSummary.valeur_portefeuille, null))
    ),
    gain: asNumber(
      primaryPayload.plus_value_totale,
      asNumber(currentRunPayload.plus_value_totale, asNumber(latestSummary.plus_value_totale, null))
    ),
    cash: asNumber(
      primaryPayload.liquidites,
      asNumber(currentRunPayload.liquidites, asNumber(latestSummary.liquidites, null))
    ),
    recommendationCount:
      effectiveRecommendations.length > 0
        ? effectiveRecommendations.length
        : asNumber(latestSummary.recommandations_count, 0),
    synthesis: asText(
      primaryPayload.synthese_marche || currentRunPayload.synthese_marche || fallbackSynthesis,
      "No synthesis yet."
    ),
    // The plan synthesis the model wrote ("" when none) + the FR status
    // shown in its place (« Résultat » view).
    synthesisText: asText(primaryPayload.synthese_marche || currentRunPayload.synthese_marche),
    synthesisPlaceholder: effectiveRecommendations.length > 0
      ? "La synthèse du plan n'a pas été produite pour cette analyse : les lignes analysées restent consultables ci-dessous."
      : "Pas encore de synthèse pour cette analyse.",
    watchlistSummary: asText(
      primaryPayload.opportunites_watchlist || currentRunPayload.opportunites_watchlist,
      ""
    ),
    nextAnalysis: asText(
      primaryPayload.prochaine_analyse || currentRunPayload.prochaine_analyse,
      ""
    ),
    lastUpdate: asText(
      primaryPayload.date ||
        effectiveArtifactReport?.saved_at ||
        currentRunPayload.date ||
        latestRun?.updated_at ||
        latestRunSummary?.updated_at,
      "n/a"
    ),
    runId: effectiveRunId,
    artifactState,
    artifactLabel:
      artifactState === "partial"
        ? "Latest run (partial)"
        : artifactState === "degraded"
          ? "Latest run (degraded)"
          : artifactState === "final"
            ? "Report"
            : "No report",
    // Quality warnings from the synthesis validator. Surfaced as a
    // non-blocking notice in the UI — we always show the run, but flag
    // when validation caught quality issues (e.g. priority_invalid,
    // actions_immediates_too_many). Source: run_state.rs build_run_summary
    // pulls these from validation_corrections.global.
    validationWarnings: Array.isArray(latestRunSummary?.validation_warnings)
      ? latestRunSummary.validation_warnings
      : [],
    validationWarningCount: asNumber(latestRunSummary?.validation_warning_count, 0),
    account: asText(latestRun?.account || latestRunSummary?.account, null),
    accounts: Array.isArray(snapshot.latest_finary_snapshot?.accounts) ? snapshot.latest_finary_snapshot.accounts : [],
    recommendations: effectiveRecommendations,
    allocation: buildAllocation(latestRun, effectiveRecommendations),
    previousRun: buildPreviousRunDelta(reportHistory, {
      value: asNumber(
        latestRunIsAuthoritative
          ? currentRunPayload.valeur_portefeuille
          : effectiveArtifactPayload.valeur_portefeuille,
        null
      ),
      gain: asNumber(
        latestRunIsAuthoritative
          ? currentRunPayload.plus_value_totale
          : effectiveArtifactPayload.plus_value_totale,
        null
      ),
      recoCount: effectiveRecommendations.length
    }),
    actionsNow,
    // Phase 2b: theme concentration from composed_payload
    themeConcentration,
    themeRiskInsight: buildThemeRiskInsight({
      snapshot,
      latestRun,
      recommendations: effectiveRecommendations,
      themeConcentration
    }),
    // v0.2.16: OAuth-availability proposal banner kind.
    // One of "propose-native-to-codex", "propose-restore-oauth", or null.
    // Decided at splash bootstrap (oauth-proposal-policy.decideOauthProposal),
    // rendered by app.js renderOauthProposalBanner.
    oauthProposal: extras?.oauthProposal || null,
    // v0.3.2 (P1-3): token usage + estimated cost in EUR. Null when the run
    // has no run_statistics yet (pre-v0.3.2 runs, or runs that recorded
    // 0 tokens — e.g. codex OAuth runs where cost is irrelevant). The
    // renderer hides the footer when this is null.
    tokenUsage: buildTokenUsageView(latestRun),
  };
}

// Build the token-usage summary the report footer renders ("Coût estimé…").
// Source: `latestRun.run_statistics.token_usage`, written by Rust
// `run_stats::aggregate_from_progress_file`. We surface it as a structured
// object so the UI can decide to hide it (e.g. when all tokens are 0 and
// the run is codex-only with no observable cost).
//
// Exported for unit testing.
export function buildTokenUsageView(latestRun) {
  const usage = latestRun?.run_statistics?.token_usage || null;
  if (!usage || typeof usage !== "object") return null;
  const totalTokens = asNumber(usage.total_tokens, 0);
  const inputTokens = asNumber(usage.input_tokens, 0);
  const outputTokens = asNumber(usage.output_tokens, 0);
  // Part of the input served from the provider's prompt cache (priced at the
  // cached-input rate by Rust `run_stats::compute_cost_eur`).
  const cachedInputTokens = asNumber(usage.cached_input_tokens, 0);
  const costEur = asNumber(usage.cost_eur, 0);
  const model = asText(usage.model, "");
  // Suppress the section entirely when nothing was measured — keeps the
  // footer clean for pre-v0.3.2 runs that don't have run_statistics yet.
  if (totalTokens === 0 && costEur === 0) return null;
  return {
    totalTokens,
    inputTokens,
    outputTokens,
    cachedInputTokens,
    costEur,
    // Model(s) the provider reported for the run; null on older runs.
    model: model || null,
    // Pre-formatted display strings so the renderer stays trivial.
    tokensLabel: `${totalTokens.toLocaleString("fr-FR")} tokens (in ${inputTokens.toLocaleString("fr-FR")}${
      cachedInputTokens > 0 ? ` dont ${cachedInputTokens.toLocaleString("fr-FR")} en cache` : ""
    } / out ${outputTokens.toLocaleString("fr-FR")})`,
    costLabel: `Coût estimé : ${costEur.toFixed(2)} €`,
  };
}

function buildPreviousRunDelta(reportHistory, current) {
  if (!Array.isArray(reportHistory) || reportHistory.length < 2) return null;
  // Find the previous report (second entry — first is current)
  const prev = reportHistory[1]?.payload || reportHistory[1] || {};
  const prevValue = asNumber(prev.valeur_portefeuille, null);
  const prevGain = asNumber(prev.plus_value_totale, null);
  const prevRecoCount = Array.isArray(prev.recommandations) ? prev.recommandations.length : 0;
  if (prevValue === null && prevGain === null) return null;
  return {
    valueDelta: current.value != null && prevValue != null ? current.value - prevValue : null,
    gainDelta: current.gain != null && prevGain != null ? current.gain - prevGain : null,
    recoCountDelta: current.recoCount - prevRecoCount,
    prevDate: reportHistory[1]?.saved_at || null
  };
}

// Exported for unit testing. An unconverted foreign line (no EUR value) is
// out of the weights, like every Rust total (`position_eur_value`).
export function buildAllocation(latestRun, recommendations) {
  const positions = latestRun?.portfolio?.positions || [];
  const totalValue = asNumber(latestRun?.portfolio?.valeur_totale, 0);
  const cash = asNumber(latestRun?.portfolio?.liquidites, 0);
  if (totalValue <= 0 || positions.length === 0) return [];

  const recByTicker = new Map();
  for (const rec of recommendations) {
    recByTicker.set((rec.ticker || "").toUpperCase(), rec);
  }

  const items = positions
    .filter((p) => p.type !== "watchlist" && !p[UNCONVERTED_QUOTE_FIELD])
    .map((p) => {
      const ticker = asText(p.ticker).toUpperCase();
      const value = asNumber(p.valeur_actuelle, 0);
      const weight = totalValue > 0 ? (value / totalValue) * 100 : 0;
      const rec = recByTicker.get(ticker);
      const signal = rec?.signal || "";
      const tone = signal.includes("ACHAT") || signal.includes("RENFORC") ? "buy"
        : signal.includes("VENTE") || signal.includes("ALLEG") ? "sell"
        : "neutral";
      return { ticker, nom: asText(p.nom), value, weight, signal, tone };
    })
    .sort((a, b) => b.weight - a.weight);

  if (cash > 0) {
    items.push({ ticker: "CASH", nom: "Cash", value: cash, weight: (cash / totalValue) * 100, signal: "", tone: "cash" });
  }
  return items;
}

export function buildRunAnalysisOptions({
  source,
  account = "",
  csvText = "",
  csvExportPath = "",
  agentGuidelines = "",
  runMode = "full_run",
  forceFullAnalysis = false
} = {}) {
  const normalizedSource = asText(source).toLowerCase();
  const guidance = asText(agentGuidelines);
  const accountName = asText(account) || null;
  const mode = asText(runMode, "full_run");
  if (normalizedSource === "finary") {
    return {
      portfolio_source: "finary",
      account: accountName,
      force_finary_refresh: true,
      agent_guidelines: guidance || null,
      run_mode: mode,
      force_full_analysis: forceFullAnalysis === true
    };
  }
  if (normalizedSource === "finary_cached") {
    return {
      portfolio_source: "finary",
      account: accountName,
      run_on_latest_finary_snapshot: true,
      agent_guidelines: guidance || null,
      run_mode: mode,
      force_full_analysis: forceFullAnalysis === true
    };
  }
  if (normalizedSource !== "csv") {
    throw createUiCodedError("source_selection_invalid", "source_selection_invalid");
  }

  const trimmedCsv = asText(csvText);
  if (trimmedCsv) {
    return {
      portfolio_source: "csv",
      account: accountName,
      agent_guidelines: guidance || null,
      run_mode: mode,
      force_full_analysis: forceFullAnalysis === true,
      csv_upload: {
        csv_text: trimmedCsv
      }
    };
  }

  const exportPath = asText(csvExportPath);
  if (exportPath) {
    return {
      portfolio_source: "csv",
      account: accountName,
      agent_guidelines: guidance || null,
      run_mode: mode,
      force_full_analysis: forceFullAnalysis === true,
      latest_export: exportPath
    };
  }

  throw createUiCodedError("csv_input_missing", "csv_input_missing");
}
