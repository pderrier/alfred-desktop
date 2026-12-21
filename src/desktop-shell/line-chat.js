/**
 * Line chat — « En discuter » on a position or an action, the conversation
 * summary, and the « Enregistrer dans la mémoire » panel. Moved from the
 * former line modal (app-line-modal.js) in v0.5.0.
 */
import { escapeHtml } from "/desktop-shell/ui-display-utils.js";
import { openChatWizard } from "/desktop-shell/app-chat-wizard.js";
import { saveDiscussionThread } from "/desktop-shell/discussion-memory.js";
import { buildPositionContext } from "/desktop-shell/line-detail-helpers.js";

/**
 * Open the chat about one line; on close, offer to save what was learnt into
 * the line memory (and keep the thread under « Discussions »).
 */
export async function openLineDiscussion(rec) {
  if (!rec) return;
  const ticker = rec.ticker || "N/A";
  const name = rec.name || "";
  const label = name ? `${name} (${ticker})` : ticker;
  let doneHandled = false;
  await openChatWizard({
    title: `En discuter — ${ticker}`,
    systemContext: buildPositionContext(rec),
    initialMessage: `Je peux répondre à tes questions sur ${label}. La recommandation actuelle est ${rec.signal || "N/A"} (${rec.conviction || "N/A"}). Que veux-tu savoir ?`,
    discussionScope: `line:${ticker}`,
    discussionMetadata: { ticker, name },
    returnHistoryOnClose: true,
    onDone: async (history) => {
      doneHandled = true;
      const hadConversation = history.some((m) => m.role === "user");
      const prefill = hadConversation ? await synthesizeChatForMemoryWithUI(ticker, name, history) : null;
      if (prefill?.keyReasoning || prefill?.userNote) {
        saveDiscussionThread({
          scope: `line:${ticker}`,
          title: `Ligne ${ticker}`,
          summary: prefill?.keyReasoning || "",
          note: prefill?.userNote || "",
          metadata: { ticker, name },
        });
      }
      showSaveToMemoryPanel(rec, prefill);
    },
  });
  if (!doneHandled) showSaveToMemoryPanel(rec, null);
}

// ── LLM chat synthesis for save pre-fill ────────────────────────

/**
 * Synthesize with a visible loading overlay so the user knows something is happening.
 */
export async function synthesizeChatForMemoryWithUI(ticker, name, chatHistory) {
  const overlay = document.createElement("div");
  overlay.className = "modal-overlay";
  overlay.style.zIndex = "10001";
  overlay.innerHTML = `
    <div class="modal-card" style="width:min(24rem,calc(100vw - 2rem));padding:2rem;text-align:center">
      <div class="pipeline-spinner" style="margin:0 auto 1rem;width:1.5rem;height:1.5rem"></div>
      <p style="color:var(--sea-text,#e0e8f0);font-size:0.9rem;margin:0">Alfred résume la discussion\u2026</p>
    </div>
  `;
  document.body.appendChild(overlay);
  try {
    const result = await synthesizeChatForMemory(ticker, name, chatHistory);
    return result;
  } finally {
    overlay.remove();
  }
}

/**
 * Synthesize a chat conversation into memory_narrative + user_note via LLM.
 * Returns { keyReasoning, userNote } or null on failure.
 */
export async function synthesizeChatForMemory(ticker, name, chatHistory) {
  if (!Array.isArray(chatHistory)) return null;
  const userMessages = chatHistory.filter((m) => m.role === "user");
  if (userMessages.length === 0) return null;

  const formatted = chatHistory
    .map((m) => `${m.role === "user" ? "User" : "Assistant"}: ${m.content}`)
    .join("\n\n");

  const prompt = `Given this conversation about ${ticker}${name ? ` (${name})` : ""}, extract:
1. KEY_REASONING: The main analytical insight or thesis update (1-3 sentences)
2. USER_NOTE: Any personal observation or decision the user expressed (1-2 sentences, or empty if none)

Conversation:
${formatted}

Respond exactly as:
KEY_REASONING: ...
USER_NOTE: ...`;

  try {
    const invoke = window?.__TAURI__?.core?.invoke;
    if (!invoke) return null;
    const result = await invoke("chat_wizard_send_local", {
      context: "You extract structured insights from portfolio analysis conversations. Be concise and faithful to what was discussed.",
      history: [],
      userMessage: prompt,
    });
    const response = result?.response || "";
    const krMatch = response.match(/KEY_REASONING:\s*([\s\S]*?)(?=\nUSER_NOTE:|$)/);
    const unMatch = response.match(/USER_NOTE:\s*([\s\S]*?)$/);
    const keyReasoning = krMatch?.[1]?.trim() || "";
    const userNote = unMatch?.[1]?.trim() || "";
    return {
      keyReasoning: keyReasoning && keyReasoning.toLowerCase() !== "empty" ? keyReasoning : "",
      userNote: userNote && userNote.toLowerCase() !== "empty" ? userNote : "",
    };
  } catch (err) {
    console.error("chat_synthesis_failed", err);
    return null;
  }
}

// ── Save to Memory panel ────────────────────────────────────────

/**
 * Show an inline overlay panel where the user can persist insights
 * from a chat drill-down back into line-memory.json.
 * Fields: memory_narrative (textarea), user_note (textarea), news_themes (checkboxes).
 *
 * @param {Object} rec — the recommendation / position record
 * @param {Object} [prefill] — optional LLM-generated pre-fill values
 * @param {string} [prefill.keyReasoning] — suggested memory narrative text
 * @param {string} [prefill.userNote] — suggested personal note text
 */
export function showSaveToMemoryPanel(rec, prefill) {
  if (!rec) return;
  const ticker = rec.ticker || "";
  const memory = rec.lineMemory || {};
  const existingReasoning = memory.memory_narrative || "";
  const existingThemes = Array.isArray(memory.news_themes) ? memory.news_themes : [];
  // Merge existing reasoning with prefill if both present
  const prefillReasoning = prefill?.keyReasoning || "";
  const mergedReasoning = existingReasoning && prefillReasoning
    ? `${existingReasoning}\n---\n${prefillReasoning}`
    : prefillReasoning || existingReasoning;
  const mergedNote = prefill?.userNote || "";
  // Merge run badges with existing themes for checkbox list
  const analysis = rec.details?.analysis || {};
  const runBadges = Array.isArray(analysis.badges_keywords) ? analysis.badges_keywords : [];
  const allThemes = [...new Set([...existingThemes, ...runBadges])].filter(Boolean);

  // Build overlay
  const overlay = document.createElement("div");
  overlay.className = "modal-overlay";
  overlay.style.zIndex = "10001"; // above chat wizard

  const themesHtml = allThemes.length > 0
    ? allThemes.map((t) => {
        const checked = existingThemes.includes(t) ? "checked" : "";
        const id = `stm-theme-${t.replace(/\W/g, "_")}`;
        return `<label class="stm-theme-label" for="${id}">
          <input type="checkbox" id="${id}" value="${escapeHtml(t)}" ${checked} class="stm-theme-cb" />
          ${escapeHtml(t)}
        </label>`;
      }).join("")
    : `<span class="stm-empty-hint">Aucun thème.</span>`;

  overlay.innerHTML = `
    <div class="modal-card" style="width:min(36rem,calc(100vw - 2rem));max-height:min(70vh,42rem);display:flex;flex-direction:column;padding:0">
      <div style="display:flex;align-items:center;justify-content:space-between;padding:1rem 1.2rem 0.6rem;border-bottom:1px solid var(--line)">
        <h3 style="margin:0;font-size:1rem;color:var(--sea-text,#e0e8f0)">Enregistrer dans la mémoire \u2014 ${escapeHtml(ticker)}</h3>
        <button class="stm-cancel-btn" style="background:none;border:none;color:var(--sea-muted,#8a9bb0);font-size:1.2rem;cursor:pointer;padding:0.2rem 0.4rem" title="Annuler">&times;</button>
      </div>
      <div style="flex:1;overflow-y:auto;padding:1rem 1.2rem;display:flex;flex-direction:column;gap:1rem">
        <div>
          <label style="display:block;font-size:0.8rem;color:var(--sea-muted,#8a9bb0);margin-bottom:0.3rem">Mémoire de la ligne</label>
          <textarea class="stm-key-reasoning" rows="4" style="width:100%;background:var(--surface);border:1px solid var(--line);border-radius:8px;color:var(--sea-text,#e0e8f0);padding:0.5rem 0.7rem;font-size:0.85rem;resize:vertical;font-family:inherit">${escapeHtml(mergedReasoning)}</textarea>
        </div>
        <div>
          <label style="display:block;font-size:0.8rem;color:var(--sea-muted,#8a9bb0);margin-bottom:0.3rem">Note personnelle</label>
          <textarea class="stm-user-note" rows="3" placeholder="Ta note sur cette ligne\u2026" style="width:100%;background:var(--surface);border:1px solid var(--line);border-radius:8px;color:var(--sea-text,#e0e8f0);padding:0.5rem 0.7rem;font-size:0.85rem;resize:vertical;font-family:inherit">${escapeHtml(mergedNote)}</textarea>
        </div>
        <div>
          <label style="display:block;font-size:0.8rem;color:var(--sea-muted,#8a9bb0);margin-bottom:0.3rem">Thèmes d'actualité</label>
          <div class="stm-themes-grid" style="display:flex;flex-wrap:wrap;gap:0.4rem 0.8rem">${themesHtml}</div>
        </div>
      </div>
      <div style="display:flex;gap:0.5rem;padding:0.8rem 1.2rem;border-top:1px solid var(--line);justify-content:flex-end">
        <button class="stm-cancel-btn ghost-btn" type="button">Annuler</button>
        <button class="stm-confirm-btn cmd-btn" type="button">Enregistrer</button>
      </div>
    </div>
  `;

  document.body.appendChild(overlay);

  const confirmBtn = overlay.querySelector(".stm-confirm-btn");
  const cancelBtns = overlay.querySelectorAll(".stm-cancel-btn");
  const reasoningEl = overlay.querySelector(".stm-key-reasoning");
  const noteEl = overlay.querySelector(".stm-user-note");

  function close() { overlay.remove(); }

  // Cancel: close without saving
  for (const btn of cancelBtns) btn.addEventListener("click", close);
  // Only allow backdrop dismiss after a mousedown+mouseup cycle on the overlay itself
  // This prevents stale click events from prior overlays from closing this one
  let backdropMouseDown = false;
  overlay.addEventListener("mousedown", (e) => { if (e.target === overlay) backdropMouseDown = true; });
  overlay.addEventListener("mouseup", (e) => {
    if (e.target === overlay && backdropMouseDown) close();
    backdropMouseDown = false;
  });

  // Confirm: collect fields and call Tauri command
  confirmBtn.addEventListener("click", async () => {
    const memoryNarrative = reasoningEl.value.trim() || null;
    const userNote = noteEl.value.trim() || null;
    const checkedThemes = [...overlay.querySelectorAll(".stm-theme-cb:checked")]
      .map((cb) => cb.value);
    const newsThemes = checkedThemes.length > 0 ? checkedThemes : null;

    // Nothing to save
    if (!memoryNarrative && !userNote && !newsThemes) {
      close();
      return;
    }

    confirmBtn.disabled = true;
    confirmBtn.textContent = "Enregistrement\u2026";

    try {
      const invoke = window?.__TAURI__?.core?.invoke;
      if (!invoke) throw new Error("Tauri not available");
      await invoke("update_line_memory_local", {
        ticker,
        memoryNarrative,
        userNote,
        newsThemes,
      });
      close();
    } catch (err) {
      confirmBtn.textContent = "Échec \u2014 réessayer";
      confirmBtn.disabled = false;
      console.error("save_to_memory_failed", err);
    }
  });

  // Focus the reasoning textarea
  reasoningEl?.focus();
}
