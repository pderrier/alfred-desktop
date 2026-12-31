/**
 * Chat wizard modal — reusable LLM-driven conversation UI.
 *
 * Opens a modal with a chat interface. The LLM guides the user through a
 * decision (e.g., matching cash accounts to investment accounts). Returns
 * a Promise that resolves with the extracted result on confirm, or null on
 * cancel.
 *
 * Usage:
 *   const result = await openChatWizard({
 *     title: "Configuration d'Alfred",
 *     chatScope: { kind: "topic", topic: "…" },
 *     initialMessage: "Bienvenue…",
 *     returnHistoryOnClose: true,
 *   });
 */

import { escapeHtml } from "/desktop-shell/ui-display-utils.js";
import { CASH_NONE, CASH_WIZARD_COPY } from "/desktop-shell/cash-account-links.js";
import { debugLog as jsLog } from "/desktop-shell/debug-log.js";

/** Shown when the model answered nothing. */
export const CHAT_NO_ANSWER = "Je n'ai pas de réponse à te donner cette fois. Peux-tu reformuler ?";

/** A failed message, said plainly (never presented as an answer). */
export function chatErrorText(err) {
  return `Je n'ai pas pu te répondre. Renvoie ton message dans un instant. (Détail technique : ${err?.message || err})`;
}

/**
 * @param {Object} config
 * @param {string} config.title — Modal title
 * @param {{kind: string, runId?: string, ticker?: string, topic?: string}} config.chatScope — where the
 *   discussion takes place; Rust builds what Alfred knows from it (chat_context.rs)
 * @param {string} config.initialMessage — First assistant message shown to user
 * @param {Function} [config.extractResult] — (history) => any — parse the final answer from conversation
 * @param {boolean} [config.returnHistoryOnClose] — if true, return history array even on cancel/close (for post-chat LLM synthesis)
 * @returns {Promise<any|null>} — resolves with result on confirm, null on cancel (or history if returnHistoryOnClose)
 */
export function openChatWizard(config) {
  const { title, chatScope, initialMessage, extractResult, returnHistoryOnClose, onDone } = config;

  return new Promise((resolve) => {
    // ── State ───────────────────────────────────────────────
    const history = [];
    let sending = false;
    let resolved = false;

    function finish(value) {
      const vtype = Array.isArray(value) ? `array(${value.length})` : value === null ? "null" : typeof value;
      jsLog(`chat-wizard finish: resolved=${resolved} value=${vtype}`);
      if (resolved) {
        jsLog(`chat-wizard finish: SKIPPED — already resolved`);
        return;
      }
      resolved = true;
      cleanup();
      resolve(value);
    }

    // ── Build DOM ───────────────────────────────────────────
    const overlay = document.createElement("div");
    overlay.className = "modal-overlay";
    overlay.style.zIndex = "10000";

    overlay.innerHTML = `
      <div class="modal-card" style="width:min(40rem,calc(100vw - 2rem));max-height:min(80vh,48rem);display:flex;flex-direction:column;padding:0">
        <div style="display:flex;align-items:center;justify-content:space-between;padding:1rem 1.2rem 0.6rem;border-bottom:1px solid rgba(73,100,126,0.3)">
          <h3 style="margin:0;font-size:1rem;color:var(--sea-text,#e0e8f0)">${escapeHtml(title)}</h3>
          <button class="cw-close-btn" style="background:none;border:none;color:var(--sea-muted,#8a9bb0);font-size:1.2rem;cursor:pointer;padding:0.2rem 0.4rem" title="Fermer">&times;</button>
        </div>
        <div class="cw-messages" style="flex:1;overflow-y:auto;padding:1rem 1.2rem;display:flex;flex-direction:column;gap:0.6rem;min-height:12rem"></div>
        <div style="display:flex;gap:0.5rem;padding:0.8rem 1.2rem;border-top:1px solid rgba(73,100,126,0.3);align-items:flex-end">
          <textarea class="cw-input" rows="2" placeholder="Écris à Alfred…" style="flex:1;background:rgba(10,17,24,0.6);border:1px solid rgba(73,100,126,0.4);border-radius:8px;color:var(--sea-text,#e0e8f0);padding:0.5rem 0.7rem;font-size:0.85rem;resize:none;font-family:inherit"></textarea>
          <button class="cw-send-btn cmd-btn" style="white-space:nowrap;padding:0.5rem 1rem">Envoyer</button>
        </div>
        <div class="cw-actions" style="display:none;padding:0 1.2rem 1rem;gap:0.5rem;justify-content:flex-end">
          <button class="cw-confirm-btn cmd-btn">Confirmer</button>
          <button class="cw-reject-btn cmd-btn ghost-btn">Refuser</button>
        </div>
      </div>
    `;

    document.body.appendChild(overlay);

    const messagesDiv = overlay.querySelector(".cw-messages");
    const inputEl = overlay.querySelector(".cw-input");
    const sendBtn = overlay.querySelector(".cw-send-btn");
    const closeBtn = overlay.querySelector(".cw-close-btn");
    const confirmBtn = overlay.querySelector(".cw-confirm-btn");
    const rejectBtn = overlay.querySelector(".cw-reject-btn");

    // ── Helpers ─────────────────────────────────────────────

    function addBubble(role, text) {
      const bubble = document.createElement("div");
      const isAssistant = role === "assistant";
      bubble.style.cssText = `
        max-width:85%;
        padding:0.6rem 0.9rem;
        border-radius:12px;
        font-size:0.85rem;
        line-height:1.45;
        white-space:pre-wrap;
        word-break:break-word;
        ${isAssistant
          ? "align-self:flex-start;background:rgba(73,100,126,0.25);color:var(--sea-text,#e0e8f0)"
          : "align-self:flex-end;background:rgba(56,132,244,0.2);color:var(--sea-text,#e0e8f0)"
        }
      `;
      bubble.textContent = text;
      messagesDiv.appendChild(bubble);
      messagesDiv.scrollTop = messagesDiv.scrollHeight;
      return bubble;
    }

    function showTypingIndicator() {
      const bubble = document.createElement("div");
      bubble.className = "cw-typing-indicator";
      bubble.style.cssText = `
        align-self:flex-start;
        padding:0.6rem 1.2rem;
        border-radius:12px;
        background:rgba(73,100,126,0.25);
        display:flex;gap:0.3rem;align-items:center;
      `;
      for (let i = 0; i < 3; i++) {
        const dot = document.createElement("span");
        dot.style.cssText = `
          width:6px;height:6px;border-radius:50%;
          background:var(--sea-text,#e0e8f0);opacity:0.4;
          animation:cw-bounce 1.2s ease-in-out ${i * 0.2}s infinite;
        `;
        bubble.appendChild(dot);
      }
      messagesDiv.appendChild(bubble);
      messagesDiv.scrollTop = messagesDiv.scrollHeight;
      // Inject keyframes once
      if (!document.getElementById("cw-typing-keyframes")) {
        const style = document.createElement("style");
        style.id = "cw-typing-keyframes";
        style.textContent = `@keyframes cw-bounce{0%,60%,100%{opacity:0.3;transform:translateY(0)}30%{opacity:1;transform:translateY(-4px)}}`;
        document.head.appendChild(style);
      }
      return bubble;
    }

    function removeTypingIndicator() {
      const el = messagesDiv.querySelector(".cw-typing-indicator");
      if (el) el.remove();
    }

    function showConfirmReject() {
      const actionsDiv = overlay.querySelector(".cw-actions");
      if (actionsDiv) actionsDiv.style.display = "flex";
      confirmBtn.style.display = "";
      rejectBtn.style.display = "";
    }

    function showDoneButton() {
      const actionsDiv = overlay.querySelector(".cw-actions");
      if (!actionsDiv) return;
      // Hide confirm/reject, show a single "Done" button
      confirmBtn.style.display = "none";
      rejectBtn.style.display = "none";
      if (!actionsDiv.querySelector(".cw-done-btn")) {
        const doneBtn = document.createElement("button");
        doneBtn.className = "cw-done-btn cmd-btn";
        doneBtn.textContent = onDone ? "Terminer et enregistrer" : "Terminer";
        doneBtn.addEventListener("click", async (e) => {
          e.stopPropagation();
          jsLog(`chat-wizard: Done button clicked, history.length=${history.length} onDone=${!!onDone}`);
          if (onDone) {
            // Resolve only after onDone settles to avoid races in caller fallback logic.
            cleanup();
            resolved = true;
            try {
              await onDone(history);
            } catch (err) {
              jsLog(`chat-wizard: onDone failed: ${err?.message || err}`);
            } finally {
              resolve(null);
            }
          } else {
            finish(history);
          }
        });
        actionsDiv.appendChild(doneBtn);
      }
      actionsDiv.style.display = "flex";
    }

    function setInputEnabled(enabled) {
      inputEl.disabled = !enabled;
      sendBtn.disabled = !enabled;
      sendBtn.textContent = enabled ? "Envoyer" : "…";
    }

    async function sendMessage() {
      const text = inputEl.value.trim();
      if (!text || sending) return;

      sending = true;
      setInputEnabled(false);
      inputEl.value = "";

      // User bubble
      addBubble("user", text);
      history.push({ role: "user", content: text });
      showTypingIndicator();

      // Call backend
      try {
        const tauriInvoke = window?.__TAURI__?.core?.invoke;
        if (!tauriInvoke) throw new Error("application indisponible");

        const result = await tauriInvoke("chat_wizard_send_local", {
          scope: chatScope,
          history: history.slice(0, -1), // all prior messages (the latest user msg is passed separately)
          userMessage: text,
        });

        removeTypingIndicator();
        const response = result?.response || CHAT_NO_ANSWER;
        addBubble("assistant", response);
        history.push({ role: "assistant", content: response });

        // Decision flows (extractResult): show Confirm/Reject
        // Q&A flows: show "Done" button to proceed to save
        if (history.filter((m) => m.role === "assistant").length >= 2) {
          if (extractResult) {
            showConfirmReject();
          } else {
            showDoneButton();
          }
        }
      } catch (err) {
        removeTypingIndicator();
        addBubble("assistant", chatErrorText(err));
      }

      sending = false;
      setInputEnabled(true);
      inputEl.focus();
    }

    function cleanup() {
      overlay.remove();
    }

    // ── Events ──────────────────────────────────────────────

    sendBtn.addEventListener("click", sendMessage);
    inputEl.addEventListener("keydown", (e) => {
      if (e.key === "Enter" && !e.shiftKey) {
        e.preventDefault();
        sendMessage();
      }
    });

    const cancelValue = () => returnHistoryOnClose ? history : null;

    closeBtn.addEventListener("click", () => { jsLog("chat-wizard: X button clicked"); finish(cancelValue()); });
    overlay.addEventListener("click", (e) => {
      if (e.target === overlay) { jsLog("chat-wizard: backdrop clicked"); finish(cancelValue()); }
    });

    confirmBtn.addEventListener("click", () => {
      const result = extractResult ? extractResult(history) : history;
      finish(result);
    });

    rejectBtn.addEventListener("click", () => finish(cancelValue()));

    // ── Show initial message ────────────────────────────────

    addBubble("assistant", initialMessage);
    history.push({ role: "assistant", content: initialMessage });
    inputEl.focus();
  });
}

// ── Cash account links — structured dropdown UI ─────────────────

/**
 * Modal asking, for each investment account, which cash account holds its
 * liquidity. Opened only through `cash-account-links.js`
 * (`createCashLinkPrompter().promptNow`), which also saves the answers.
 *
 * @param {Array<{ investment: object, cashAccounts: object[] }>} rows
 *   from `buildCashWizardRows` — each account with its own candidates
 * @returns {Promise<object|null>} `{ investmentName: cashSlug | "__none__" }`
 *   for the rows the user answered, or null when closed without saving
 */
export function openCashMatchingWizard(rows) {
  return new Promise((resolve) => {
    const overlay = document.createElement("div");
    overlay.className = "modal-overlay";
    overlay.style.zIndex = "10000";

    const rowsHtml = rows.map((row, index) => {
      const name = row.investment.name || "";
      const suggestion = suggestCashAccount(row);
      const options = row.cashAccounts.map((c) => {
        const value = c.slug || c.name;
        const label = `${escapeHtml(c.name)} — ${formatEuro(c.fiats_sum || 0)}`;
        return `<option value="${escapeHtml(value)}"${value === suggestion ? " selected" : ""}>${label}</option>`;
      }).join("");
      return `
        <div class="cm-row" style="display:flex;flex-direction:column;gap:0.3rem">
          <label for="cm-select-${index}" style="font-size:0.85rem;font-weight:600;color:var(--sea-text,#e0e8f0)">${escapeHtml(CASH_WIZARD_COPY.question(name))}</label>
          <select class="cm-select" id="cm-select-${index}" data-row="${index}" style="padding:0.5rem 0.7rem;background:rgba(10,17,24,0.6);border:1px solid rgba(73,100,126,0.4);border-radius:8px;color:var(--sea-text,#e0e8f0);font-size:0.85rem;font-family:inherit">
            <option value=""${suggestion ? "" : " selected"} disabled>Choisis…</option>
            ${options}
            <option value="${CASH_NONE}">${escapeHtml(CASH_WIZARD_COPY.none)}</option>
          </select>
        </div>`;
    }).join("");

    overlay.innerHTML = `
      <div class="modal-card" role="dialog" aria-modal="true" aria-labelledby="cm-title" style="width:min(36rem,calc(100vw - 2rem));max-height:min(70vh,40rem);display:flex;flex-direction:column;padding:0">
        <div style="display:flex;align-items:center;justify-content:space-between;padding:1rem 1.2rem 0.6rem;border-bottom:1px solid rgba(73,100,126,0.3)">
          <h3 id="cm-title" style="margin:0;font-size:1rem;color:var(--sea-text,#e0e8f0)">${escapeHtml(CASH_WIZARD_COPY.title)}</h3>
          <button class="cm-close-btn" style="background:none;border:none;color:var(--sea-muted,#8a9bb0);font-size:1.2rem;cursor:pointer;padding:0.2rem 0.4rem" title="${escapeHtml(CASH_WIZARD_COPY.close)}">&times;</button>
        </div>
        <div style="flex:1;overflow-y:auto;padding:1rem 1.2rem;display:flex;flex-direction:column;gap:1rem">
          <p style="margin:0;font-size:0.8rem;color:var(--sea-muted,#8a9bb0)">${escapeHtml(CASH_WIZARD_COPY.intro)}</p>
          ${rowsHtml}
        </div>
        <div style="display:flex;gap:0.5rem;padding:0.8rem 1.2rem;border-top:1px solid rgba(73,100,126,0.3);justify-content:flex-end">
          <button class="cm-cancel-btn cmd-btn ghost-btn">${escapeHtml(CASH_WIZARD_COPY.cancel)}</button>
          <button class="cm-confirm-btn cmd-btn">${escapeHtml(CASH_WIZARD_COPY.confirm)}</button>
        </div>
      </div>
    `;
    document.body.appendChild(overlay);

    const selects = Array.from(overlay.querySelectorAll(".cm-select"));
    const confirmBtn = overlay.querySelector(".cm-confirm-btn");
    const answered = () => selects.filter((sel) => sel.value);
    const syncConfirm = () => {
      const enabled = answered().length > 0;
      confirmBtn.disabled = !enabled;
      confirmBtn.style.opacity = enabled ? "1" : "0.6";
      confirmBtn.style.cursor = enabled ? "pointer" : "not-allowed";
    };
    selects.forEach((sel) => sel.addEventListener("change", syncConfirm));
    syncConfirm();

    let resolved = false;
    function finish(value) {
      if (resolved) return;
      resolved = true;
      overlay.remove();
      resolve(value);
    }

    confirmBtn.addEventListener("click", () => {
      const answers = {};
      for (const sel of answered()) {
        answers[rows[Number(sel.dataset.row)].investment.name] = sel.value;
      }
      finish(answers);
    });
    overlay.querySelector(".cm-cancel-btn")?.addEventListener("click", () => finish(null));
    overlay.querySelector(".cm-close-btn")?.addEventListener("click", () => finish(null));
    overlay.addEventListener("click", (e) => {
      if (e.target === overlay) finish(null);
    });
  });
}

/**
 * Pre-selection: the single "espèce" candidate sharing a significant word
 * with the investment account name (e.g. "Compte espèce PEA" for a PEA);
 * otherwise nothing is pre-selected.
 */
function suggestCashAccount(row) {
  const invLower = (row.investment.name || "").toLowerCase();
  const invWords = invLower.split(/\s+/).filter((w) => w.length > 2);
  const candidates = row.cashAccounts.filter((c) => {
    const cashLower = (c.name || "").toLowerCase();
    if (!cashLower.includes("espèce") && !cashLower.includes("espece")) return false;
    const cashWords = cashLower.split(/\s+/).filter((w) => w.length > 2 && !["compte", "espèces", "especes"].includes(w));
    return invWords.some((w) => cashLower.includes(w)) || cashWords.some((w) => invLower.includes(w));
  });
  return candidates.length === 1 ? (candidates[0].slug || candidates[0].name) : "";
}

function formatEuro(n) {
  return new Intl.NumberFormat("fr-FR", { style: "currency", currency: "EUR" }).format(n);
}
