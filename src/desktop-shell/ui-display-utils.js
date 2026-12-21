// ── Shared text utilities (deduplicated from 3+ modules) ────────

export function asText(value, fallback = "") {
  const normalized = String(value || "").trim();
  return normalized || fallback;
}

export function asNumber(value, fallback = null) {
  if (typeof value === "number" && Number.isFinite(value)) return value;
  return fallback;
}

export function escapeHtml(text) {
  return String(text || "").replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/"/g, "&quot;");
}

export function truncate(text, max = 120) {
  const s = String(text || "");
  return s.length > max ? s.slice(0, max) + "\u2026" : s;
}

// ── Formatting ──────────────────────────────────────────────────

export function formatCurrency(value) {
  if (typeof value !== "number" || !Number.isFinite(value)) {
    return "—";
  }
  return new Intl.NumberFormat("fr-FR", {
    style: "currency",
    currency: "EUR",
    maximumFractionDigits: 2
  }).format(value);
}

export function mergeEvents(snapshotEvents = [], uiEvents = []) {
  const merged = [...(Array.isArray(snapshotEvents) ? snapshotEvents : []), ...(Array.isArray(uiEvents) ? uiEvents : [])];
  merged.sort((a, b) => String(b?.ts || "").localeCompare(String(a?.ts || "")));
  return merged.slice(0, 50);
}

