/**
 * Discussions with Alfred — « En discuter » on a line, on the plan synthesis
 * or on the home summary: the chat, what is kept of it, and the « Enregistrer
 * dans la mémoire » panel.
 *
 * The UI only says where the discussion takes place (`chatScope`: kind,
 * runId, ticker, topic). Rust assembles the facts (chat_context.rs), reads
 * what the user said out of the discussion (chat_wizard.rs) and stores it
 * where no analysis overwrites it (user_memory.rs).
 */
import { escapeHtml } from "/desktop-shell/ui-display-utils.js";
import { openChatWizard } from "/desktop-shell/app-chat-wizard.js";
import { saveDiscussionThread } from "/desktop-shell/discussion-memory.js";
import { convictionLabel, isKnownSignal, signalLabel } from "/desktop-shell/signal-view.js";

/** Where a discussion about a line takes place. */
export function lineChatScope(rec) {
  return { kind: "line", runId: rec.runId, ticker: rec.ticker || "N/A" };
}

/** Alfred's first words about a line. */
export function lineOpening(rec, label) {
  const signal = isKnownSignal(rec.signal) ? signalLabel(rec.signal) : "pas d'avis arrêté";
  const conviction = convictionLabel(rec.conviction) || "non précisée";
  return `Parlons de ${label}. À ma dernière analyse, mon avis était : ${signal} (conviction ${conviction}). Qu'est-ce que tu veux creuser ?`;
}

/**
 * What the user already saved about this scope, from the live memory (a run
 * only carries a copy of it). `null` when it could not be read.
 * @returns {Promise<{note: string, date: string, reworded: boolean, themes: string[]}|null>}
 */
export async function readSavedMemory(scope) {
  const invoke = window?.__TAURI__?.core?.invoke;
  if (!invoke) return null;
  try {
    return await invoke("get_discussion_memory_local", { scope });
  } catch (err) {
    console.error("read_discussion_memory_failed", err);
    return null;
  }
}

/**
 * Open a discussion; on « Terminer », keep the thread under « Discussions »
 * and, when `memory` is given, offer to save what was said.
 *
 * @param {Object} config
 * @param {string} config.title
 * @param {{kind: string, runId?: string, ticker?: string, topic?: string}} config.chatScope
 * @param {string} config.subject — what is discussed, for the summary (« Acme (ACME) »)
 * @param {string} config.initialMessage
 * @param {{scope: string, title: string, metadata?: object}} config.thread
 * @param {{label: string, themes?: string[]}} [config.memory] — `themes`: news themes proposed besides the followed ones
 * @param {() => void} [config.onSaved] — the memory of this scope changed
 */
export async function openDiscussion({ title, chatScope, subject, initialMessage, thread, memory, onSaved }) {
  let doneHandled = false;
  const offerToSave = async (kept) => {
    if (memory) showSaveToMemoryPanel(chatScope, memory, kept, await readSavedMemory(chatScope), onSaved);
  };
  await openChatWizard({
    title,
    chatScope,
    initialMessage,
    returnHistoryOnClose: true,
    onDone: async (history) => {
      doneHandled = true;
      const kept = history.some((m) => m.role === "user") ? await summarizeDiscussion(subject, history) : null;
      if (kept?.reasoning || kept?.note) {
        saveDiscussionThread({ ...thread, summary: kept.reasoning || "", note: kept.note || "" });
      }
      await offerToSave(kept);
    },
  });
  if (!doneHandled) await offerToSave(null);
}

/** « En discuter » on one line. */
export async function openLineDiscussion(rec, { onSaved } = {}) {
  if (!rec) return;
  const ticker = rec.ticker || "N/A";
  const name = rec.name || "";
  const label = name ? `${name} (${ticker})` : ticker;
  const badges = Array.isArray(rec.details?.analysis?.badges_keywords) ? rec.details.analysis.badges_keywords : [];
  await openDiscussion({
    title: `En discuter — ${ticker}`,
    chatScope: lineChatScope(rec),
    subject: label,
    initialMessage: lineOpening(rec, label),
    thread: { scope: `line:${ticker}`, title: `Ligne ${ticker}`, metadata: { ticker, name } },
    memory: { label: ticker, themes: badges },
    onSaved,
  });
}

/**
 * What the user said and what was concluded, read from the discussion by
 * Rust. `null` when it could not be done: the panel then opens empty.
 * @returns {Promise<{reasoning: string, note: string}|null>}
 */
async function summarizeDiscussion(subject, history) {
  const invoke = window?.__TAURI__?.core?.invoke;
  if (!invoke) return null;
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
    return await invoke("summarize_discussion_local", { subject, history });
  } catch (err) {
    console.error("summarize_discussion_failed", err);
    return null;
  } finally {
    overlay.remove();
  }
}

// ── « Enregistrer dans la mémoire » ─────────────────────────────

const FIELD_STYLE = "width:100%;background:var(--surface);border:1px solid var(--line);border-radius:8px;color:var(--sea-text,#e0e8f0);padding:0.5rem 0.7rem;font-size:0.85rem;resize:vertical;font-family:inherit";
const LABEL_STYLE = "display:block;font-size:0.8rem;color:var(--sea-muted,#8a9bb0);margin-bottom:0.3rem";

/**
 * Let the user keep what matters of a discussion: his own note, the
 * conclusion, and (line only) the news themes to follow.
 * @param {object} scope — the discussion's `chatScope`
 * @param {object} memory — see `openDiscussion`
 * @param {{reasoning: string, note: string}|null} kept — pre-fill
 * @param {object|null} saved — see `readSavedMemory`
 * @param {() => void} [onSaved]
 */
function showSaveToMemoryPanel(scope, memory, kept, saved, onSaved) {
  const followed = saved?.themes || [];
  const themes = [...new Set([...followed, ...(memory.themes || [])])]
    .filter(Boolean)
    .map((name) => ({ name, checked: followed.includes(name) }));
  const usedWhen = scope.kind === "synthesis" ? "à chaque synthèse de ce compte" : "à chaque analyse";
  const overlay = document.createElement("div");
  overlay.className = "modal-overlay";
  overlay.style.zIndex = "10001"; // above chat wizard

  const themesHtml = themes.length === 0 ? "" : `
        <div>
          <label style="${LABEL_STYLE}">Thèmes d'actualité</label>
          <div class="stm-themes-grid" style="display:flex;flex-wrap:wrap;gap:0.4rem 0.8rem">${themes.map((theme) => `<label class="stm-theme-label">
          <input type="checkbox" value="${escapeHtml(theme.name)}" ${theme.checked ? "checked" : ""} class="stm-theme-cb" />
          ${escapeHtml(theme.name)}
        </label>`).join("")}</div>
        </div>`;

  overlay.innerHTML = `
    <div class="modal-card" style="width:min(36rem,calc(100vw - 2rem));max-height:min(70vh,42rem);display:flex;flex-direction:column;padding:0">
      <div style="display:flex;align-items:center;justify-content:space-between;padding:1rem 1.2rem 0.6rem;border-bottom:1px solid var(--line)">
        <h3 style="margin:0;font-size:1rem;color:var(--sea-text,#e0e8f0)">Enregistrer dans la mémoire \u2014 ${escapeHtml(memory.label)}</h3>
        <button class="stm-cancel-btn" style="background:none;border:none;color:var(--sea-muted,#8a9bb0);font-size:1.2rem;cursor:pointer;padding:0.2rem 0.4rem" title="Annuler">&times;</button>
      </div>
      <div style="flex:1;overflow-y:auto;padding:1rem 1.2rem;display:flex;flex-direction:column;gap:1rem">
        <div>
          <label style="${LABEL_STYLE}">Ta note : ce que tu penses, veux ou as décidé</label>
          <textarea class="stm-user-note" rows="3" placeholder="Alfred en tiendra compte ${usedWhen}\u2026" style="${FIELD_STYLE}">${escapeHtml(kept?.note || "")}</textarea>
          ${saved?.note ? `<p style="margin:0.3rem 0 0;font-size:0.75rem;color:var(--sea-muted,#8a9bb0)">Une nouvelle note remplace l'actuelle : « ${escapeHtml(saved.note)} »</p>` : ""}
        </div>
        <div>
          <label style="${LABEL_STYLE}">Conclusion de la discussion</label>
          <textarea class="stm-reasoning" rows="4" style="${FIELD_STYLE}">${escapeHtml(kept?.reasoning || "")}</textarea>
        </div>${themesHtml}
      </div>
      <div style="display:flex;gap:0.5rem;padding:0.8rem 1.2rem;border-top:1px solid var(--line);justify-content:flex-end">
        <button class="stm-cancel-btn ghost-btn" type="button">Annuler</button>
        <button class="stm-confirm-btn cmd-btn" type="button">Enregistrer</button>
      </div>
    </div>
  `;

  document.body.appendChild(overlay);

  const confirmBtn = overlay.querySelector(".stm-confirm-btn");
  const reasoningEl = overlay.querySelector(".stm-reasoning");
  const noteEl = overlay.querySelector(".stm-user-note");

  function close() { overlay.remove(); }

  for (const btn of overlay.querySelectorAll(".stm-cancel-btn")) btn.addEventListener("click", close);
  // Only allow backdrop dismiss after a mousedown+mouseup cycle on the overlay itself
  // This prevents stale click events from prior overlays from closing this one
  let backdropMouseDown = false;
  overlay.addEventListener("mousedown", (e) => { if (e.target === overlay) backdropMouseDown = true; });
  overlay.addEventListener("mouseup", (e) => {
    if (e.target === overlay && backdropMouseDown) close();
    backdropMouseDown = false;
  });

  confirmBtn.addEventListener("click", async () => {
    const reasoning = reasoningEl.value.trim() || null;
    const userNote = noteEl.value.trim() || null;
    const checkedThemes = [...overlay.querySelectorAll(".stm-theme-cb:checked")].map((cb) => cb.value);
    const newsThemes = checkedThemes.length > 0 ? checkedThemes : null;
    if (!reasoning && !userNote && !newsThemes) {
      close();
      return;
    }

    confirmBtn.disabled = true;
    confirmBtn.textContent = "Enregistrement\u2026";
    try {
      const invoke = window?.__TAURI__?.core?.invoke;
      if (!invoke) throw new Error("tauri_unavailable");
      await invoke("save_discussion_memory_local", { scope, reasoning, userNote, newsThemes });
      close();
      onSaved?.();
    } catch (err) {
      confirmBtn.textContent = "Échec \u2014 réessayer";
      confirmBtn.disabled = false;
      console.error("save_to_memory_failed", err);
    }
  });

  noteEl?.focus();
}
