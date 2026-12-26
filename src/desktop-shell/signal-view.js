/**
 * Signal & conviction presentation — one FR label and one chip colour per
 * signal, shared by the live line list, the actions, the positions list and
 * the line detail. Pure module (unit-tested in test/signal-view.test.js).
 *
 * Chip colours (spec §5): CONSERVER neutral, ALLEGEMENT amber, SURVEILLANCE
 * blue, RENFORCEMENT / ACHAT green, VENTE red. Watchlist-curation verdicts map
 * onto the same families (ENTRER / ACHAT_SUR_REPLI green, SURVEILLER blue,
 * ECARTER neutral).
 */

const SIGNALS = {
  ACHAT_FORT: { label: "Achat fort", tone: "buy" },
  ACHAT: { label: "Achat", tone: "buy" },
  RENFORCEMENT: { label: "Renforcement", tone: "buy" },
  ENTRER: { label: "Entrer", tone: "buy" },
  ACHAT_SUR_REPLI: { label: "Achat sur repli", tone: "buy" },
  CONSERVER: { label: "Conserver", tone: "hold" },
  ALLEGEMENT: { label: "Allègement", tone: "trim" },
  VENTE: { label: "Vente", tone: "sell" },
  SURVEILLANCE: { label: "Surveillance", tone: "watch" },
  SURVEILLER: { label: "Surveiller", tone: "watch" },
  ECARTER: { label: "Écarter", tone: "hold" },
};

/** Canonical signal key (upper case, accents stripped), or "" when absent. */
export function signalKey(raw) {
  return String(raw || "")
    .normalize("NFD")
    .replace(/[̀-ͯ]/g, "")
    .trim()
    .toUpperCase()
    .replace(/[\s-]+/g, "_");
}

/** True when the signal is one Alfred knows (i.e. a real recommendation). */
export function isKnownSignal(raw) {
  return Object.prototype.hasOwnProperty.call(SIGNALS, signalKey(raw));
}

/** FR label of a signal (unknown values are shown as-is, capitalised). */
export function signalLabel(raw) {
  const key = signalKey(raw);
  if (SIGNALS[key]) return SIGNALS[key].label;
  const s = String(raw || "").trim().toLowerCase();
  return s ? s.charAt(0).toUpperCase() + s.slice(1) : "";
}

/** Chip tone of a signal: buy | hold | trim | sell | watch. */
export function signalTone(raw) {
  return SIGNALS[signalKey(raw)]?.tone || "hold";
}

const CONVICTIONS = { FAIBLE: "faible", MODEREE: "modérée", FORTE: "forte", DEGRADEE: "dégradée" };

/** FR label of a conviction (« modérée »…), "" when absent or unknown. */
export function convictionLabel(raw) {
  return CONVICTIONS[signalKey(raw)] || "";
}

function escapeHtml(value) {
  return String(value ?? "")
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;");
}

/** HTML of a signal chip, optionally suffixed (« · 3 », « · modérée »). */
export function signalChipHtml(raw, suffix = "", extraClass = "") {
  const label = signalLabel(raw);
  if (!label) return "";
  const cls = ["chip", "ai", `sig-${signalTone(raw)}`, extraClass].filter(Boolean).join(" ");
  return `<span class="${cls}">${escapeHtml(label)}${suffix ? ` · ${escapeHtml(suffix)}` : ""}</span>`;
}

/** Count recommendations per signal, in a stable display order. */
export function countSignals(recommendations) {
  const order = Object.keys(SIGNALS);
  const counts = new Map();
  for (const rec of Array.isArray(recommendations) ? recommendations : []) {
    const key = signalKey(rec?.signal);
    if (!SIGNALS[key]) continue;
    counts.set(key, (counts.get(key) || 0) + 1);
  }
  return [...counts.entries()]
    .sort((a, b) => order.indexOf(a[0]) - order.indexOf(b[0]))
    .map(([signal, count]) => ({ signal, label: SIGNALS[signal].label, tone: SIGNALS[signal].tone, count }));
}

// ── Signal filter (« Résultat » positions + actions) ─────────────────────

/**
 * Next signal filter after a click on `clicked` (a signal, or "" / null for
 * « Toutes »): clicking the active signal again — or « Toutes » — clears it.
 * @returns {string|null} canonical signal key, null = no filter
 */
export function toggleSignalFilter(current, clicked) {
  const key = clicked ? signalKey(clicked) : "";
  if (!key || !SIGNALS[key] || key === current) return null;
  return key;
}

/** The items (recommendations, order rows — anything with `signal`) shown under `filter`. */
export function filterBySignal(items, filter) {
  const list = Array.isArray(items) ? items : [];
  return filter ? list.filter((item) => signalKey(item?.signal) === filter) : list;
}

/**
 * The signal counts as filter buttons: « Toutes · N » then one chip per
 * signal present (count always visible), `aria-pressed` on the active one.
 */
export function signalFilterBarHtml(counts, active) {
  const list = Array.isArray(counts) ? counts : [];
  if (list.length === 0) return "";
  const total = list.reduce((sum, c) => sum + c.count, 0);
  const all = `<button type="button" class="chip sigfilter all" data-sigfilter="" aria-pressed="${!active}">Toutes · ${total}</button>`;
  return all + list.map((c) => `<button type="button" class="chip ai sig-${c.tone} sigfilter" data-sigfilter="${escapeHtml(c.signal)}" aria-pressed="${c.signal === active}" title="Afficher seulement « ${escapeHtml(c.label)} »">${escapeHtml(c.label)} · ${c.count}</button>`).join("");
}
