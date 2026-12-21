/**
 * « Limite d'usage atteinte » — what « Lancer une analyse » opens while the
 * ChatGPT plan is limited.
 *
 * Explains why an analysis can't start now (with the reset time when
 * known) and offers the one explicit way around it:
 *   - an API key is saved → « Utiliser ma clé API pour cette analyse
 *     (facturé à l'usage) »: bills THIS analysis to the key, nothing else;
 *   - no key → « Ajouter une clé API dans les réglages ».
 * Past runs, the synthesis and the orders stay usable behind it.
 *
 * Same modal-overlay / modal-card pattern as app-delete-run-modal.js.
 * Resolves "use-api-key" | "add-api-key" | null (closed).
 */

import { escapeHtml } from "/desktop-shell/ui-display-utils.js";
import { USAGE_COPY } from "/desktop-shell/llm-usage-view.js";

/**
 * @param {{ message: string, offer: "use-api-key"|"add-api-key" }} gate
 *   a blocked `decideRunStart` result
 * @returns {Promise<"use-api-key"|"add-api-key"|null>}
 */
export function openUsageLimitModal(gate) {
  return new Promise((resolve) => {
    const overlay = document.createElement("div");
    overlay.className = "modal-overlay";
    overlay.style.zIndex = "10000";
    overlay.dataset.testid = "usage-limit-modal";
    overlay.innerHTML = buildUsageLimitModalHtml(gate);
    document.body.appendChild(overlay);

    let resolved = false;
    function finish(value) {
      if (resolved) return;
      resolved = true;
      overlay.remove();
      resolve(value);
    }
    overlay.querySelector(".usage-limit-offer-btn")?.addEventListener("click", () => finish(gate.offer));
    for (const btn of overlay.querySelectorAll(".usage-limit-close-btn")) {
      btn.addEventListener("click", () => finish(null));
    }
    overlay.addEventListener("click", (event) => {
      if (event.target === overlay) finish(null);
    });
  });
}

/** Modal markup for a blocked run start (pure — render-checked). */
export function buildUsageLimitModalHtml({ message, offer } = {}) {
  const useKey = offer === "use-api-key";
  const offerLabel = useKey ? USAGE_COPY.useApiKey : USAGE_COPY.addApiKey;
  const offerNote = useKey ? USAGE_COPY.useApiKeyNote : USAGE_COPY.addApiKeyNote;
  return `
    <div class="modal-card usage-limit-card" role="dialog" aria-labelledby="usage-limit-title">
      <div class="usage-limit-head">
        <span class="usage-limit-dot" aria-hidden="true"></span>
        <h3 id="usage-limit-title">${escapeHtml(USAGE_COPY.runBlockedTitle)}</h3>
        <button class="usage-limit-close-btn usage-limit-x" type="button" title="${escapeHtml(USAGE_COPY.close)}">&times;</button>
      </div>
      <div class="usage-limit-body">
        <p>${escapeHtml(message || "")}</p>
        <p class="usage-limit-note">${escapeHtml(USAGE_COPY.limitedHint)}</p>
      </div>
      <div class="usage-limit-offer">
        <button class="usage-limit-offer-btn cmd-btn" type="button">${escapeHtml(offerLabel)}</button>
        <p class="usage-limit-note">${escapeHtml(offerNote)}</p>
      </div>
      <div class="usage-limit-actions">
        <button class="usage-limit-close-btn cmd-btn ghost-btn" type="button">${escapeHtml(USAGE_COPY.close)}</button>
      </div>
    </div>
  `;
}
