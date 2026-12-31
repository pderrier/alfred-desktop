/**
 * Alfred Trigger Catalog — Named trigger definitions and context builders.
 *
 * Phase A: Welcome / demo trigger (alfred-welcome).
 * Phase B: Reactive triggers — error guidance (alfred-error-analysis-failed)
 *          and post-analysis summary (alfred-run-completed). These declare
 *          `autoFireOn` so the overlay bus fires them automatically when
 *          matching events arrive via notify().
 * Phase C: Proactive triggers — idle suggestions, stale positions, onboarding
 *          incomplete, and unlinked cash accounts. These use async contextBuilders
 *          that query backend state and return null when nothing to show.
 * Phase D: Additional triggers (registered but disabled, ready for future enabling).
 *
 * Usage:
 *   import { registerDefaultTriggers } from "/desktop-shell/app-alfred-triggers.js";
 *   registerDefaultTriggers(alfredOverlay);
 */

import { openChatWizard } from "/desktop-shell/app-chat-wizard.js";
import { CASH_WIZARD_COPY, buildCashWizardRows } from "/desktop-shell/cash-account-links.js";
import { buildNarrationContext, buildLinesProgressContext, gateRunProgressPopup } from "/desktop-shell/app-alfred-narration-context.js";
import { buildRunStageContext } from "/desktop-shell/app-alfred-run-stage-context.js";

// ── Positions not analysed recently ────────────────────────────

/** « 3 positions n'ont pas été analysées récemment. » */
export function stalePositionsSentence(count) {
  return count > 1
    ? `${count} positions n'ont pas été analysées récemment.`
    : `${count} position n'a pas été analysée récemment.`;
}

/** The discussion offered with a count of stale positions (only the count is known). */
export function stalePositionsChat(count, message = stalePositionsSentence(count)) {
  return {
    chatTopic:
      `Des positions n'ont pas été analysées récemment (${count}). Tu ne sais pas lesquelles : ` +
      "conseille-lui de relancer une analyse, et de regarder d'abord ses lignes les plus lourdes.",
    chatMessage: `${message} Veux-tu qu'on commence par tes lignes les plus lourdes ?`
  };
}

// ── Onboarding chat wizard ─────────────────────────────────────

const ONBOARDING_TOPIC = `L'utilisateur vient de lancer l'application pour la première fois et n'a pas encore configuré son compte.

Guide-le à travers les 3 étapes de configuration, une à la fois. Sois accueillant, concis et utile.

**Étape 1 : Source du portefeuille**
Demande à l'utilisateur comment il souhaite connecter son portefeuille :
- **Finary** (synchronisation automatique) : Alfred ouvrira une fenêtre de connexion Finary dans le navigateur. L'utilisateur se connecte normalement sur finary.com et Alfred récupère la session automatiquement. Aucun token ou cookie à copier manuellement.
- **Import CSV** : il peut importer un fichier CSV avec ses positions. Explique le format attendu (colonnes : ISIN ou ticker, quantité, prix d'achat). Après la configuration, il pourra utiliser le bouton "Import CSV" dans l'interface.

**Étape 2 : Connexion à OpenAI (moteur d'analyse)**
Explique les choix (mêmes libellés que dans les Réglages) :
- **Moteur Codex (recommandé)** — le moteur éprouvé : l'outil Codex d'OpenAI se connecte et mène l'analyse, au choix avec :
  - **Abonnement ChatGPT** : connexion à son compte ChatGPT (Plus ou Pro) dans le navigateur ; les analyses utilisent son abonnement.
  - **Clé API OpenAI** : facturée à l'usage sur son compte développeur OpenAI (platform.openai.com), indépendamment de tout abonnement ChatGPT. Il peut coller sa clé (sk-...) dans la conversation.
- **Bêta — moteur d'analyse natif d'Alfred** : sans dépendance à Codex, encore en évaluation ; il s'active plus tard dans les Réglages (Connexion à OpenAI).
Recommande « Moteur Codex · Abonnement ChatGPT » s'il a un abonnement ChatGPT, sinon la clé API.

**Étape 3 : Première analyse**
Une fois les choix faits, propose de lancer la première analyse du portefeuille. Explique que l'analyse prend environ 2-3 minutes et couvre : évaluation fondamentale, actualités récentes, diversification, et recommandations.

Règles :
- Parle en français.
- Une étape à la fois — ne submerge pas l'utilisateur.
- Si l'utilisateur dit "skip" ou veut passer une étape, accepte et passe à la suivante.
- Sois encourageant et montre que la configuration est simple.
- Ne demande PAS de données sensibles. La connexion Finary se fait via le navigateur, pas par token.`;

const ONBOARDING_INITIAL_MESSAGE = `Bienvenue ! Je suis Alfred, ton conseiller.

Je te guide dans la configuration, en 3 étapes rapides :
1. Connecter ton portefeuille (Finary ou CSV)
2. Choisir le moteur d'analyse
3. Lancer ta première analyse

Commençons ! Comment veux-tu connecter ton portefeuille ?
- Finary : synchronisation automatique de tes comptes
- CSV : import manuel de tes positions`;

/**
 * Launch the onboarding chat wizard modal.
 * On completion (close/done), delegates to the app-level processOnboardingResult
 * (exposed as window.__processOnboardingResult) which handles intent extraction,
 * API key saving, Finary connection, and first-run triggering.
 * Falls back to basic onboarding_complete save if the bridge isn't registered yet.
 */
async function launchOnboardingWizard() {
  const invoke = window.__TAURI__?.core?.invoke;

  const history = await openChatWizard({
    title: "Configuration d'Alfred",
    chatScope: { kind: "topic", topic: ONBOARDING_TOPIC },
    initialMessage: ONBOARDING_INITIAL_MESSAGE,
    returnHistoryOnClose: true,
  });

  // Delegate to app.js rich result processor if available
  if (typeof window.__processOnboardingResult === "function") {
    await window.__processOnboardingResult(history || []);
    return;
  }

  // Fallback: just mark onboarding complete
  if (invoke) {
    try {
      await invoke("save_user_preferences_local", {
        prefs: { onboarding_complete: true },
      });
    } catch { /* non-critical */ }
  }
}

/**
 * Register all default triggers with the Alfred overlay bus.
 * @param {Object} overlay — the overlay API returned by initAlfredOverlay()
 * @param {{isLiveRunOnScreen?: () => boolean}} [view] — whether the live view
 *   of the running analysis is on screen (its popups are then redundant)
 */
export function registerDefaultTriggers(overlay, { isLiveRunOnScreen = () => false } = {}) {
  if (!overlay || typeof overlay.registerTrigger !== "function") return;
  // Run-progress popups repeat the live view: shown only when it is not seen
  // (another account or run, settings or a dialog over it, window minimised).
  const runPopupWhere = () => ({
    liveRunOnScreen: isLiveRunOnScreen(),
    windowVisible: typeof document === "undefined" || document.visibilityState === "visible",
  });

  // ── Phase A: Welcome / demo trigger ────────────────────────────
  overlay.registerTrigger({
    id: "alfred-welcome",
    priority: 1,
    cooldown: 86400000, // 24 hours
    label: "Bienvenue",
    contextBuilder: () => ({
      initialMessage:
        "Bienvenue\u00a0! Je suis Alfred, ton conseiller. " +
        "Je te signalerai ce qui compte.",
      actions: [
        { label: "OK", dismiss: true }
      ]
    }),
    enabled: true
  });

  // ── Phase B: Reactive triggers ─────────────────────────────────

  overlay.registerTrigger({
    id: "alfred-error-analysis-failed",
    priority: 8,
    cooldown: 0,
    autoFireOn: "run-failed",
    label: "Analyse interrompue",
    contextBuilder: (extra) => {
      const errorMsg = extra?.message || extra?.error || "Cause inconnue.";
      const guidance = "Causes fréquentes : connexion à OpenAI expirée, réseau coupé, limite d'utilisation atteinte.";
      return {
        initialMessage: `L'analyse ne s'est pas terminée. ${errorMsg}\n\n${guidance}`,
        actions: [
          {
            label: "Relancer l'analyse",
            callback: () => {
              document.getElementById("cmd-run-analysis")?.click();
            }
          },
          {
            label: "Voir les réglages",
            callback: () => {
              // Navigate to the settings tab
              const settingsLink = document.querySelector('[data-tab="settings"]');
              if (settingsLink) {
                settingsLink.click();
              }
            }
          },
          { label: "Compris", dismiss: true }
        ],
        chatTopic:
          `L'analyse de son portefeuille vient d'échouer avec cette erreur : ${errorMsg}. ` +
          `Aide-le à comprendre et dis-lui quoi faire. ${guidance}`,
        chatMessage: `L'analyse ne s'est pas terminée : ${errorMsg}\n\nRegardons ensemble comment la relancer.`
      };
    },
    enabled: true
  });

  overlay.registerTrigger({
    id: "alfred-run-completed",
    priority: 5,
    cooldown: 0,
    autoFireOn: "run-completed",
    label: "Analyse terminée",
    contextBuilder: async (extra) => {
      // Fetch stale positions and run diff from Tauri backend
      const invoke = window.__TAURI__?.core?.invoke;
      let staleCount = 0;
      let signalChanges = 0;
      let diffSummaryText = "";

      if (invoke) {
        try {
          const staleResult = await invoke("get_stale_positions_local");
          staleCount = staleResult?.stale_count || 0;
        } catch (e) {
          console.warn("[Alfred] get_stale_positions_local failed:", e);
        }

        try {
          const diff = await invoke("get_run_diff_local");
          if (diff?.has_previous && diff.summary) {
            const s = diff.summary;
            signalChanges = s.signal_changes || 0;
            const parts = [];
            if (signalChanges > 0) {
              parts.push(`${signalChanges} signa${signalChanges > 1 ? "ux ont changé" : "l a changé"}`);
            }
            if (s.significant_moves > 0) {
              parts.push(`${s.significant_moves} mouvement${s.significant_moves > 1 ? "s" : ""} de cours marquant${s.significant_moves > 1 ? "s" : ""}`);
            }
            diffSummaryText = parts.join(", ");
          }
        } catch (e) {
          console.warn("[Alfred] get_run_diff_local failed:", e);
        }
      }

      // Build the summary message
      const highlights = [];
      if (diffSummaryText) {
        highlights.push(diffSummaryText);
      }
      if (staleCount > 0) {
        highlights.push(
          `${staleCount} position${staleCount > 1 ? "s" : ""} à réanalyser`
        );
      }

      let message = "Ton analyse est prête.";
      if (highlights.length > 0) {
        message += " " + highlights.join(" · ") + ".";
      } else {
        message += " Aucun signal n'a changé.";
      }

      return {
        initialMessage: message,
        actions: [
          { label: "En parler avec Alfred", chat: true },
          {
            label: "Voir le détail",
            callback: () => {
              const diffSection = document.querySelector(".run-diff-section") ||
                                  document.getElementById("run-diff-container");
              if (diffSection) {
                diffSection.scrollIntoView({ behavior: "smooth", block: "start" });
              }
            }
          },
          { label: "OK", dismiss: true }
        ],
        chatTopic:
          "Son analyse vient de se terminer. " +
          (signalChanges > 0 ? `Signaux modifiés depuis la précédente : ${signalChanges}. ` : "Aucun signal n'a changé. ") +
          (staleCount > 0 ? `Positions à réanalyser : ${staleCount}. ` : "") +
          "Dis-lui ce qui compte le plus et ce que tu lui conseilles de faire.",
        chatMessage: `${message} Veux-tu que je t'explique ce que je te conseille, et pourquoi ?`
      };
    },
    enabled: true
  });

  // ── Phase C: Proactive triggers ─────────────────────────────────

  overlay.registerTrigger({
    id: "alfred-stale-positions",
    priority: 3,
    cooldown: 43200000, // 12 hours
    autoFireOn: "dashboard-loaded",
    label: "Positions à revoir",
    contextBuilder: async (_extra) => {
      const invoke = window.__TAURI__?.core?.invoke;
      if (!invoke) return null;
      try {
        const result = await invoke("get_stale_positions_local");
        const staleCount = result?.stale_count || 0;
        if (staleCount === 0) return null; // nothing to show
        const oldestDays = result?.oldest_days_overdue || result?.oldest_days || 0;
        let message = stalePositionsSentence(staleCount);
        if (oldestDays > 0) {
          message += ` La plus ancienne a ${oldestDays} jour${oldestDays > 1 ? "s" : ""} de retard.`;
        }
        return {
          initialMessage: message,
          actions: [
            {
              label: "Lancer une analyse",
              callback: () => {
                document.getElementById("cmd-run-analysis")?.click();
              }
            },
            {
              label: "Voir les positions",
              callback: () => {
                const table = document.getElementById("positions-panel");
                if (table) table.scrollIntoView({ behavior: "smooth", block: "start" });
              }
            },
            { label: "Fermer", dismiss: true }
          ],
          ...stalePositionsChat(staleCount, message)
        };
      } catch (e) {
        console.warn("[Alfred] get_stale_positions_local failed:", e);
        return null;
      }
    },
    enabled: true
  });

  overlay.registerTrigger({
    id: "alfred-idle-suggestion",
    priority: 2,
    cooldown: 1800000, // 30 minutes
    autoFireOn: "idle",
    label: "Suggestion",
    contextBuilder: async (_extra) => {
      const invoke = window.__TAURI__?.core?.invoke;
      let staleCount = 0;
      if (invoke) {
        try {
          const result = await invoke("get_stale_positions_local");
          staleCount = result?.stale_count || 0;
        } catch { /* ignore */ }
      }
      if (staleCount > 0) {
        return {
          initialMessage: `${staleCount} position${staleCount > 1 ? "s" : ""} à réanalyser. On regarde ensemble ?`,
          actions: [
            {
              label: "Voir les positions",
              callback: () => {
                const table = document.getElementById("positions-panel");
                if (table) table.scrollIntoView({ behavior: "smooth", block: "start" });
              }
            },
            { label: "En parler avec Alfred", chat: true },
            { label: "Plus tard", dismiss: true }
          ],
          ...stalePositionsChat(staleCount)
        };
      }
      return {
        initialMessage:
          "Veux-tu qu'on reprenne ensemble ta dernière analyse ?",
        actions: [
          {
            label: "Voir les positions",
            callback: () => {
              const table = document.getElementById("positions-panel");
              if (table) table.scrollIntoView({ behavior: "smooth", block: "start" });
            }
          },
          { label: "En parler avec Alfred", chat: true },
          { label: "Plus tard", dismiss: true }
        ],
        chatTopic: "Il a un moment devant lui : propose-lui le point le plus utile à regarder dans son portefeuille.",
        chatMessage: "On peut reprendre ta dernière analyse, ou parler d'une ligne qui te préoccupe. Par quoi commence-t-on ?"
      };
    },
    enabled: true
  });

  overlay.registerTrigger({
    id: "alfred-onboarding-incomplete",
    priority: 7,
    cooldown: 0, // fires once, then marked handled
    autoFireOn: "app-ready",
    label: "Configuration",
    contextBuilder: async (_extra) => {
      const invoke = window.__TAURI__?.core?.invoke;
      if (!invoke) return null;
      try {
        const prefs = await invoke("get_user_preferences_local");
        if (prefs?.onboarding_complete === true) return null; // already done
      } catch { /* no prefs yet — show the prompt */ }

      // Launch the chat wizard directly — no intermediate panel.
      // Fire-and-forget: the wizard handles its own lifecycle.
      launchOnboardingWizard();

      // Return null so the overlay bus does not show a panel.
      return null;
    },
    enabled: true,
  });

  overlay.registerTrigger({
    id: "alfred-unlinked-cash",
    priority: 4,
    cooldown: 86400000, // 24 hours
    autoFireOn: "dashboard-loaded",
    label: "Comptes espèces",
    contextBuilder: async (extra) => {
      const invoke = window.__TAURI__?.core?.invoke;
      if (!invoke) return null;
      const finaryMeta = extra?.finaryMeta || extra || {};
      const groups = Array.isArray(finaryMeta.ambiguous_cash_groups)
        ? finaryMeta.ambiguous_cash_groups
        : [];
      if (groups.length === 0) return null;
      // The automatic question was already offered this session: no nudge
      // on top of it.
      if (window.__cashLinks?.offeredThisSession?.()) return null;
      let pending = 0;
      try {
        const prefs = await invoke("get_user_preferences_local") || {};
        pending = buildCashWizardRows(groups, prefs?.cash_account_links || {}).length;
      } catch { return null; }
      if (pending === 0) return null; // every account already answered
      return {
        initialMessage: CASH_WIZARD_COPY.nudge(pending),
        actions: [
          {
            label: CASH_WIZARD_COPY.linkNow,
            // Same opener + save path as the automatic question.
            callback: () => { window.__cashLinks?.promptNow?.(); }
          },
          { label: CASH_WIZARD_COPY.later, dismiss: true, snoozeDuration: 86400000 }
        ],
        chatTopic:
          `${pending} compte(s) d'investissement n'ont pas encore de compte espèces lié. ` +
          "Explique-lui pourquoi ce lien compte pour connaître les liquidités de chaque compte.",
        chatMessage: CASH_WIZARD_COPY.nudge(pending)
      };
    },
    enabled: true
  });

  // ── Item 11: Mid-run overlay commentary ──────────────────────────

  overlay.registerTrigger({
    id: "alfred-analysis-progress",
    priority: 2,
    cooldown: 30000, // 30s between messages to avoid spam
    autoFireOn: "line-analyzed",
    label: "Analyse en cours",
    contextBuilder: gateRunProgressPopup(buildLinesProgressContext, runPopupWhere),
    enabled: true
  });

  // ── Item 11b: LLM-narrated mid-run commentary ────────────────────
  // Fired by Rust run_narrator every ~10s when new SSE events arrived.
  // Higher priority than the template trigger above so the LLM message wins
  // when both could fire in the same window. If no run-narration event
  // arrives (LLM disabled, degraded mode, or no new events) the template
  // trigger keeps showing the basic counter — fully additive fallback.
  overlay.registerTrigger({
    id: "alfred-analysis-narration",
    priority: 3,
    cooldown: 9000,
    autoFireOn: "run-narration",
    label: "Analyse en cours",
    contextBuilder: gateRunProgressPopup(buildNarrationContext, runPopupWhere),
    enabled: true
  });

  // ── Item 11c: Early-run stage toasts (P1-2) ─────────────────────
  //
  // During the Finary fetch + market enrichment phase the LLM narrator has
  // nothing to summarize yet (no SSE events from line analysis). This
  // trigger picks up the granular Rust stages (`finary_fetching`,
  // `snapshot_received`, `enriching_market`) and fires short toasts so the
  // user isn't staring at a blank screen for the first ~10s of a run.
  //
  // Priority 1 keeps it strictly below the narration trigger (priority 3)
  // and the template progress trigger (priority 2) — once line analysis
  // starts those take over naturally. Cooldown 5 s caps verbosity (each
  // batch of enrichment lines won't spam a toast every tick).
  overlay.registerTrigger({
    id: "alfred-run-stage-toast",
    priority: 1,
    cooldown: 5000,
    autoFireOn: "run-stage",
    label: "Analyse en cours",
    contextBuilder: gateRunProgressPopup(buildRunStageContext, runPopupWhere),
    enabled: true
  });

  // ── Phase D triggers — alfred-theme-concentration wired in P3-52 ──
  //
  // P3-52 (2026-05-23) — the `theme-concentration-detected` event is
  // now emitted from `app.js` welcome view after `buildCrossAccountThemeView`
  // produces a row passing the (`accountCount >= 2 && totalCount >= 4`)
  // threshold. Per-snapshot dedup prevents re-fire on welcome re-renders.

  overlay.registerTrigger({
    id: "alfred-theme-concentration",
    priority: 5,
    cooldown: 86400000, // 24 hours
    label: "Concentration",
    contextBuilder: (extra) => {
      const count = extra?.themeCount || "Plusieurs";
      const themes = extra?.themes || [];
      const themeList = themes.length > 0 ? themes.join(", ") : "plusieurs thèmes";
      return {
        initialMessage:
          `${count} thèmes reviennent sur plusieurs de tes lignes (${themeList}). ` +
          "Elles risquent de bouger ensemble. On en parle ?",
        actions: [
          { label: "En parler avec Alfred", chat: true },
          { label: "Plus tard", dismiss: true }
        ],
        chatTopic:
          `Thèmes concentrés dans son portefeuille : ${themeList}. ` +
          "Dis-lui quel risque commun cela crée et ce que tu lui conseilles.",
        chatMessage: `Plusieurs de tes lignes dépendent des mêmes thèmes : ${themeList}. Regardons ce que ça change pour ton risque.`
      };
    },
    autoFireOn: "theme-concentration-detected",
    enabled: true
  });

  // ── Accuracy Nudge — post-run check for signals that aged badly ──
  overlay.registerTrigger({
    id: "alfred-accuracy-nudge",
    priority: 4,
    cooldown: 0, // per-run (fires once per run completion)
    autoFireOn: "run-completed-with-data",
    label: "Retour sur mes signaux",
    contextBuilder: (extra) => {
      const recommendations = extra?.recommendations;
      if (!Array.isArray(recommendations) || recommendations.length === 0) return null;

      // Per-ticker 24h cooldown via localStorage
      const COOLDOWN_KEY = "alfred-accuracy-nudge-cooldowns";
      const COOLDOWN_MS = 86400000; // 24 hours
      const now = Date.now();
      let tickerCooldowns = {};
      try { tickerCooldowns = JSON.parse(localStorage.getItem(COOLDOWN_KEY) || "{}"); } catch { /* ignore */ }

      const BULLISH_SIGNALS = new Set(["RENFORCER", "CONSERVER", "ACHETER", "BUY", "HOLD", "REINFORCE"]);
      const BEARISH_SIGNALS = new Set(["ALLEGER", "VENDRE", "SELL", "REDUCE"]);
      const THRESHOLD_PCT = 10;

      const misaligned = [];
      for (const rec of recommendations) {
        const lm = rec.lineMemory || rec.memoire_ligne || {};
        const pt = lm.price_tracking;
        if (!pt || pt.return_since_signal_pct == null) continue;
        const returnPct = Number(pt.return_since_signal_pct);
        if (!Number.isFinite(returnPct)) continue;
        const signal = String(rec.signal || "").toUpperCase();
        const isBullish = BULLISH_SIGNALS.has(signal);
        const isBearish = BEARISH_SIGNALS.has(signal);
        // Misalignment: bullish signal but price dropped, or bearish signal but price rose
        const misalignedAmt = isBullish ? -returnPct : isBearish ? returnPct : 0;
        const ticker = rec.ticker || rec.nom || "?";
        if (misalignedAmt >= THRESHOLD_PCT) {
          const lastNudged = tickerCooldowns[ticker] || 0;
          if (now - lastNudged < COOLDOWN_MS) continue;
          misaligned.push({ ticker, signal, returnPct, misalignedAmt });
        }
      }
      if (misaligned.length === 0) return null;

      // Cap at top 2 worst-performing
      misaligned.sort((a, b) => b.misalignedAmt - a.misalignedAmt);
      const top = misaligned.slice(0, 2);

      // Record per-ticker cooldown
      for (const m of top) { tickerCooldowns[m.ticker] = now; }
      try { localStorage.setItem(COOLDOWN_KEY, JSON.stringify(tickerCooldowns)); } catch { /* ignore */ }

      const lines = top.map((m) => {
        const dir = m.returnPct >= 0 ? "+" : "";
        return `${m.ticker} : cours ${dir}${m.returnPct.toFixed(1)} % depuis mon signal ${m.signal}`;
      });

      const firstTicker = top[0].ticker;
      return {
        initialMessage:
          `Le marché m'a donné tort sur ${top.length === 1 ? firstTicker : `${top.length} positions`}.\n\n` +
          lines.join("\n") +
          "\n\nOn y revient ?",
        actions: top.map((m) => ({
          label: `Revoir ${m.ticker}`,
          callback: () => {
            if (window.__openLineMemoryModal) {
              const rec = recommendations.find((r) => (r.ticker || r.nom) === m.ticker);
              if (rec) window.__openLineMemoryModal(rec);
            }
          },
        })).concat([
          { label: "Fermer", dismiss: true },
        ]),
        chatTopic:
          "Tes signaux que le cours a contredits :\n" +
          top.map((m) => `- ${m.ticker} : signal ${m.signal}, cours ${m.returnPct.toFixed(1)} % depuis`).join("\n") +
          "\nDis-lui si tu maintiens ta conviction ou s'il faut changer d'avis.",
        chatMessage: `Le cours a contredit mon signal sur ${top.length} position${top.length > 1 ? "s" : ""}. Voyons si je maintiens mon avis.`,
      };
    },
    enabled: true,
  });

  overlay.registerTrigger({
    id: "alfred-run-diff-highlight",
    priority: 4,
    cooldown: 0,
    label: "Signaux modifiés",
    contextBuilder: (extra) => {
      const changes = extra?.signalChanges || 0;
      const upgrades = extra?.upgrades || 0;
      const downgrades = extra?.downgrades || 0;
      let detail = `${changes} signa${changes > 1 ? "ux ont changé" : "l a changé"} depuis la dernière analyse`;
      if (upgrades > 0 || downgrades > 0) {
        detail += ` (${upgrades} plus favorable${upgrades > 1 ? "s" : ""}, ${downgrades} moins favorable${downgrades > 1 ? "s" : ""})`;
      }
      return {
        initialMessage: `${detail}. On les regarde ?`,
        actions: [
          { label: "En parler avec Alfred", chat: true },
          { label: "Plus tard", dismiss: true }
        ],
        chatTopic: `${detail}. Explique-lui les plus importants.`,
        chatMessage: `${detail}. Je te montre les plus importants.`
      };
    },
    autoFireOn: "run-diff-available",
    enabled: false // Phase D — ready for Phase C to enable
  });

  overlay.registerTrigger({
    id: "alfred-scorecard-review",
    priority: 3,
    cooldown: 604800000, // 7 days
    label: "Justesse des signaux",
    contextBuilder: (extra) => {
      const trend = extra?.trend || "en évolution";
      const accuracy = extra?.accuracy != null ? `${extra.accuracy}%` : "à revoir";
      return {
        initialMessage:
          `Justesse de mes signaux : ${accuracy} (tendance : ${trend}). ` +
          "Veux-tu qu'on les passe en revue ?",
        actions: [
          { label: "En parler avec Alfred", chat: true },
          { label: "Plus tard", dismiss: true }
        ],
        chatTopic: `Justesse de tes signaux : ${accuracy}, tendance : ${trend}. Dis-lui ce que cela implique pour ses décisions.`,
        chatMessage: `Justesse de mes signaux : ${accuracy}, tendance : ${trend}. Voyons ce que ça change pour tes décisions.`
      };
    },
    autoFireOn: "scorecard-review-due",
    enabled: false // Phase D — ready for Phase C to enable
  });

  // ── Strategy Refinement — proactive help building investment guidelines ──
  overlay.registerTrigger({
    id: "alfred-strategy-refine",
    priority: 4,
    cooldown: 86400000 * 7, // 7 days
    label: "Ta stratégie",
    enabled: true,
    contextBuilder: async (extra) => {
      try {
        const invoke = window.__TAURI__?.core?.invoke;
        if (!invoke) return null;
        const prefs = await invoke("get_user_preferences_local") || {};
        const account = extra?.account || window.__selectedAccount || "";
        const guidelines = (prefs?.guidelines_by_account?.[account] || "").trim();
        const gl = guidelines.toLowerCase();
        // Check which strategy aspects are covered (not just length)
        const aspects = [
          { key: "horizon", patterns: /horizon|terme|court[\s-]?terme|long[\s-]?terme|moyen[\s-]?terme|short[\s-]?term|long[\s-]?term|medium[\s-]?term|\d+\s*ans?|\d+\s*years?|dur[eé]e|temporalit|placement.*dur|p[eé]riode|holding period/ },
          { key: "risk", patterns: /risque|risk|conservat|agress|defensive|d[eé]fensif|balanced|[eé]quilibr|prudent|dynamique|mod[eé]r[eé]|tol[eé]rance|volatilit|s[eé]curit|protection|drawdown|perte max/ },
          { key: "style", patterns: /value|croissance|growth|dividende|dividend|income|rendement|passif|passive|index|etf|stock.pick|fond|opcvm|buy.and.hold|momentum|quality|contrarian|small.cap|large.cap|mid.cap|blend/ },
          { key: "sectors", patterns: /secteur|sector|tech|sant[eé]|health|[eé]nergie|energy|financ|industriel|pharma|luxe|d[eé]fense|immobilier|reit|consumer|consomm|telecom|mat[eé]riaux|materials|automobile|a[eé]ro|spatial|ia\b|intelligence artificielle|biotech|crypto|minier|utilities|infra/ },
          { key: "geography", patterns: /g[eé]ograph|europe|france|fran[cç]ais|us\b|usa|am[eé]ric|mondial|global|[eé]mergent|emerging|asie|asia|japon|japan|chine|china|international|domestique|zone euro|eurozone|uk|royaume.uni|nordic|scandina|afrique|latam|br[eé]sil/ },
          { key: "constraints", patterns: /pea|cto|compte[\s-]?titre|enveloppe|fiscal|tax|assurance[\s-]?vie|av\b|per\b|[eé]ligib|wrapper|d[eé]duction|imp[oô]t|niche|plafond|versement|retrait/ },
          { key: "goals", patterns: /objectif|goal|retraite|retirement|immobilier|[eé]pargne|patrimoine|wealth|compl[eé]ment.*revenu|rente|capital|ind[eé]pendance|libert[eé]|[eé]tudes|education|enfant|child|succession|h[eé]ritage|achat|maison|house|voyage|projet|s[eé]curit[eé].*financi/ },
        ];
        const covered = aspects.filter(a => a.patterns.test(gl));
        const missing = aspects.filter(a => !a.patterns.test(gl));
        // Don't fire if 5+ aspects are covered
        if (covered.length >= 5) return null;
        const isEmpty = guidelines.length === 0;
        const missingLabels = { horizon: "ton horizon", risk: "ta tolérance au risque", style: "ton style d'investissement", sectors: "tes secteurs préférés", geography: "tes zones géographiques", constraints: "le type de compte (PEA, CTO)", goals: "tes objectifs" };
        const missingList = missing.slice(0, 3).map(a => missingLabels[a.key]).join(", ");
        const msg = isEmpty
          ? "J'analyse ton portefeuille sans connaître ta stratégie. " +
            "Quelques questions suffisent pour la définir : risque, horizon, secteurs, objectifs."
          : `Ta stratégie couvre ${covered.length} aspects sur 7. ` +
            `Il me manque : ${missingList}${missing.length > 3 ? "…" : ""}. ` +
            "Mieux je te connais, plus mes conseils te ressemblent.";
        return {
          initialMessage: msg,
          actions: [
            {
              label: "Préciser ma stratégie",
              primary: true,
              chat: true,
              chatTopic:
                "Tu l'aides à définir sa stratégie d'investissement, une question à la fois :\n" +
                "1. Horizon : court (moins d'un an), moyen (1 à 5 ans) ou long terme\n" +
                "2. Risque : prudent, équilibré ou dynamique\n" +
                "3. Style : value, croissance, dividendes, indiciel ou mixte\n" +
                "4. Secteurs à privilégier ou à éviter\n" +
                "5. Zones géographiques\n" +
                "6. Contraintes du compte (PEA, CTO)\n" +
                "7. Objectifs : retraite, achat immobilier, études, patrimoine\n" +
                "8. Ce qui l'inquiète en ce moment\n\n" +
                (guidelines ? `Ce qu'il a déjà écrit : « ${guidelines} ». Pars de là et ne repose pas ces questions.\n` : "") +
                (missing.length < 7 ? `Déjà couvert : ${covered.map(a => a.key).join(", ")}. À compléter : ${missing.map(a => a.key).join(", ")}.\n` : "") +
                "Quand tu as ses réponses, termine par un résumé dans ce format exact, sans rien après :\n" +
                "STRATEGIE :\nHorizon : …\nRisque : …\nStyle : …\nSecteurs : …\nGéographie : …\nContraintes : …\nObjectifs : …\nNotes : …",
              chatMessage: isEmpty
                ? "Définissons ta stratégie. Première question : tu investis à quel horizon ? Moins d'un an, 1 à 5 ans, ou plus long terme ?"
                : `Ta stratégie est déjà bien avancée. ${missing.length > 0 ? `Parlons de ce qui me manque, à commencer par ${missingLabels[missing[0].key]}.` : "Que veux-tu préciser ?"}`
            },
            { label: "Plus tard", dismiss: true }
          ],
          // After chat, extract the STRATEGIE block and save to guidelines
          onChatComplete: async (history) => {
            try {
              const lastAssistant = [...history].reverse().find(m => m.role === "assistant");
              if (!lastAssistant) return;
              const strategyMatch = lastAssistant.content.match(/STRAT[EÉ]GIE\s*:\s*\n([\s\S]*?)(?:\n\n|$)/i);
              if (strategyMatch) {
                const strategy = strategyMatch[1].trim();
                // Per-account patch (merged server-side).
                await invoke("save_user_preferences_local", {
                  prefs: { guidelines_by_account: { [account]: strategy } },
                });
                window.__SHELL_LAYOUT?.showToast?.("Stratégie enregistrée : la prochaine analyse en tiendra compte.", "success");
              }
            } catch { /* best effort */ }
          }
        };
      } catch { return null; }
    },
    autoFireOn: "run-wizard-opened"
  });
}
