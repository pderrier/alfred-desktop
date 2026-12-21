/**
 * Frontend → `debug.log` bridge.
 *
 * `debugLog` forwards a line to the Rust `js_log_local` command, which appends
 * it to the app's debug.log as `[js] <message>` — the file users attach to bug
 * reports. Logging is best-effort: it never throws and never blocks the
 * caller (no Tauri bridge, or a failing invoke, are both no-ops).
 *
 * `logInvokeFailure` is the one place a caught Tauri `invoke` rejection is
 * recorded: console (devtools) + debug.log. A caught invoke error must never
 * vanish silently — the watchlist confirm bug (args rejected by Tauri for
 * months, user only saw a generic "Échec") was invisible for exactly that
 * reason.
 */

export function debugLog(message) {
  const invoke = globalThis.window?.__TAURI__?.core?.invoke;
  if (typeof invoke !== "function") return;
  try {
    Promise.resolve(invoke("js_log_local", { message: String(message) })).catch(() => {});
  } catch {
    // best-effort logging only
  }
}

export function logInvokeFailure(command, error) {
  const detail = error?.message || (typeof error === "string" ? error : JSON.stringify(error));
  console.error(`[invoke] ${command} failed:`, error);
  debugLog(`invoke ${command} failed: ${detail}`);
}
