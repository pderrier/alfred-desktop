/**
 * Contract test — every Tauri `invoke` argument key in the frontend must match
 * a parameter of the Rust `#[tauri::command]` it targets.
 *
 * Why: Tauri v2 deserialises command arguments by the camelCase form of each
 * Rust parameter name (unless the command opts into
 * `#[tauri::command(rename_all = "snake_case")]`). A JS payload carrying
 * `run_id` for a Rust `run_id: String` parameter is REJECTED before the
 * command body ever runs — the invoke just rejects with "missing required key
 * runId". That exact bug silently broke `watchlist_confirm_local` for every
 * user (the modal always showed "Échec de la confirmation").
 *
 * What it checks (static, no runtime needed):
 *   1. Parses every `#[tauri::command]` fn in `src-tauri/src/**.rs` and derives
 *      the accepted JS keys (camelCase, or verbatim for rename_all snake_case).
 *      Injected params (State, AppHandle, Window, …) are not JS-visible.
 *   2. Scans `src/**.js` for every invoke site naming a Rust command:
 *        - `<fn>("cmd", { …literal… })` / `<fn>("cmd")`
 *        - `invokeWithFallback(invoke, ["cmd", …] | names, actions, { …literal… } | undefined, …)`
 *        - `<fn>("cmd", someVariable)` → must be declared in PAYLOAD_BUILDERS,
 *          whose builder's returned object literal is checked instead.
 *   3. Asserts: every top-level key is an accepted key, and every required
 *      (non-`Option<…>`) parameter is supplied.
 */
import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync, readdirSync, statSync } from "node:fs";
import { join, relative, dirname } from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = join(dirname(fileURLToPath(import.meta.url)), "..");
const RUST_DIR = join(ROOT, "src-tauri", "src");
const JS_DIR = join(ROOT, "src");

/**
 * Invoke sites that pass a variable instead of an object literal. Each entry
 * names the pure function that builds that variable; its `return { … }` literal
 * is the payload checked against the Rust signature.
 */
const PAYLOAD_BUILDERS = {
  watchlist_confirm_local: {
    file: "src/desktop-shell/app-watchlist-confirm-modal.js",
    fn: "buildConfirmPayload",
  },
};

/** Parameter types Tauri injects itself — never sent from JS. */
const INJECTED_TYPE = /^(?:tauri::)?(?:State|AppHandle|Window|WebviewWindow|Webview|ipc::Channel|Channel)\b/;

function walk(dir, ext, out = []) {
  for (const name of readdirSync(dir)) {
    const p = join(dir, name);
    if (statSync(p).isDirectory()) walk(p, ext, out);
    else if (p.endsWith(ext)) out.push(p);
  }
  return out;
}

const snakeToCamel = (s) => s.replace(/_([a-z0-9])/g, (_, c) => c.toUpperCase());

/** Index of the char closing the bracket opened at `open` (string-aware). */
function matchBracket(src, open) {
  const pairs = { "(": ")", "{": "}", "[": "]" };
  const stack = [];
  for (let i = open; i < src.length; i++) {
    const c = src[i];
    if (c === '"' || c === "'" || c === "`") {
      for (i++; i < src.length && src[i] !== c; i++) if (src[i] === "\\") i++;
      continue;
    }
    if (c === "/" && src[i + 1] === "/") { i = src.indexOf("\n", i); if (i < 0) break; continue; }
    if (c === "/" && src[i + 1] === "*") { i = src.indexOf("*/", i) + 1; continue; }
    if (pairs[c]) stack.push(pairs[c]);
    else if (c === ")" || c === "}" || c === "]") {
      if (stack.pop() !== c) throw new Error(`unbalanced bracket at ${i}`);
      if (stack.length === 0) return i;
    }
  }
  throw new Error(`unclosed bracket at ${open}`);
}

/** Drop line and block comments (entries never contain comment-like strings). */
const stripComments = (s) => s.replace(/\/\*[\s\S]*?\*\//g, "").replace(/\/\/[^\n]*/g, "");

/** Split `body` on top-level commas (string/bracket aware). */
function splitTopLevel(body) {
  const parts = [];
  let start = 0;
  for (let i = 0; i < body.length; i++) {
    const c = body[i];
    if (c === '"' || c === "'" || c === "`") {
      for (i++; i < body.length && body[i] !== c; i++) if (body[i] === "\\") i++;
    } else if (c === "(" || c === "{" || c === "[" ) {
      i = matchBracket(body, i);
    } else if (c === "<") {
      // Rust generics in signatures: skip to the matching '>'.
      let depth = 1;
      for (i++; i < body.length && depth > 0; i++) {
        if (body[i] === "<") depth++;
        else if (body[i] === ">") depth--;
      }
      i--;
    } else if (c === ",") {
      parts.push(body.slice(start, i));
      start = i + 1;
    }
  }
  parts.push(body.slice(start));
  return parts.map((p) => stripComments(p).trim()).filter(Boolean);
}

/** Top-level keys of an object literal `{ … }` source (spread → "..."). */
function objectLiteralKeys(literal) {
  const inner = literal.trim().replace(/^\{/, "").replace(/\}$/, "");
  return splitTopLevel(inner).map((entry) => {
    if (entry.startsWith("...")) return "...";
    const m = entry.match(/^(?:["']([^"']+)["']|([A-Za-z_$][\w$]*))\s*(?::|$)/);
    if (!m) throw new Error(`unparseable object entry: ${entry}`);
    return m[1] || m[2];
  });
}

// ── Rust side ─────────────────────────────────────────────────────────

function parseRustCommands() {
  const commands = new Map();
  for (const file of walk(RUST_DIR, ".rs")) {
    const src = readFileSync(file, "utf8");
    const re = /#\[tauri::command(?:\(([^)]*)\))?\]\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+(\w+)\s*(?:<[^>]*>)?\s*\(/g;
    let m;
    while ((m = re.exec(src))) {
      const attr = m[1] || "";
      const snake = /rename_all\s*=\s*"snake_case"/.test(attr);
      const open = re.lastIndex - 1;
      const close = matchBracket(src, open);
      const params = splitTopLevel(src.slice(open + 1, close)).map((p) => {
        const [, name, ty] = p.match(/^(?:mut\s+)?(\w+)\s*:\s*([\s\S]+)$/);
        return { name, ty: ty.trim() };
      });
      const visible = params.filter((p) => !INJECTED_TYPE.test(p.ty));
      commands.set(m[2], {
        file: relative(ROOT, file),
        params: visible.map((p) => ({
          key: snake ? p.name : snakeToCamel(p.name),
          rustName: p.name,
          optional: /^Option\s*</.test(p.ty),
        })),
      });
    }
  }
  return commands;
}

// ── JS side ───────────────────────────────────────────────────────────

/** Source of `function <fn>(…) { … }`'s `return { … }` literal. */
function builderReturnLiteral(file, fn) {
  const src = readFileSync(join(ROOT, file), "utf8");
  const start = src.indexOf(`function ${fn}(`);
  assert.ok(start >= 0, `${file}: function ${fn} not found`);
  const bodyOpen = src.indexOf("{", matchBracket(src, src.indexOf("(", start)));
  const body = src.slice(bodyOpen, matchBracket(src, bodyOpen) + 1);
  const ret = body.indexOf("return {");
  assert.ok(ret >= 0, `${file}: ${fn} has no 'return {' literal`);
  const lit = body.indexOf("{", ret);
  return body.slice(lit, matchBracket(body, lit) + 1);
}

/**
 * Every invoke site in the frontend: `{ file, line, command, keys }` where
 * `keys` is null for "no argument object passed".
 */
function collectInvokeSites(commandNames) {
  const sites = [];
  for (const file of walk(JS_DIR, ".js")) {
    const src = readFileSync(file, "utf8");
    const rel = relative(ROOT, file);
    const lineOf = (i) => src.slice(0, i).split("\n").length;

    // invokeWithFallback(invoke, commandNames, acceptedActions, args, opts)
    const fb = /invokeWithFallback\s*\(/g;
    let m;
    while ((m = fb.exec(src))) {
      if (/function\s+$/.test(src.slice(Math.max(0, m.index - 20), m.index))) continue; // the definition
      const open = fb.lastIndex - 1;
      const args = splitTopLevel(src.slice(open + 1, matchBracket(src, open)));
      // 2nd arg = the commands tried in order: an array literal, or the
      // identifier of the nearest preceding `const <ident> = [ … ]`.
      let namesSrc = args[1];
      if (!namesSrc.startsWith("[")) {
        const decls = [...src.slice(0, m.index).matchAll(new RegExp(`const\\s+${namesSrc}\\s*=\\s*(\\[[^\\]]*\\])`, "g"))];
        assert.ok(decls.length, `${rel}:${lineOf(m.index)} cannot resolve command list \`${namesSrc}\``);
        namesSrc = decls[decls.length - 1][1];
      }
      const names = [...namesSrc.matchAll(/["']([\w:-]+)["']/g)].map((x) => x[1]);
      const payload = args[3];
      for (const command of names.filter((n) => commandNames.has(n))) {
        sites.push({
          file: rel,
          line: lineOf(m.index),
          command,
          keys: !payload || payload === "undefined" ? null : payload.startsWith("{") ? objectLiteralKeys(payload) : { variable: payload },
        });
      }
    }

    // <callee>("cmd" [, args])
    const direct = /\(\s*["']([a-z][a-z0-9_]*)["']\s*([,)])/g;
    while ((m = direct.exec(src))) {
      const command = m[1];
      if (!commandNames.has(command)) continue;
      const before = src.slice(Math.max(0, m.index - 40), m.index);
      if (!/(?:invoke|inv|tauriInv\w*|Invoke\w*)\s*(?:\?\.)?\s*$/.test(before)) continue;
      let keys = null;
      if (m[2] === ",") {
        const rest = src.slice(direct.lastIndex).trimStart();
        if (rest.startsWith("{")) {
          const at = src.indexOf("{", direct.lastIndex);
          keys = objectLiteralKeys(src.slice(at, matchBracket(src, at) + 1));
        } else {
          keys = { variable: rest.match(/^[\w$.]+/)?.[0] || rest.slice(0, 20) };
        }
      }
      sites.push({ file: rel, line: lineOf(m.index), command, keys });
    }
  }
  return sites;
}

// ── The contract ──────────────────────────────────────────────────────

const COMMANDS = parseRustCommands();
const SITES = collectInvokeSites(new Set(COMMANDS.keys()));

/** Problems for one site (empty array = conforms). */
function checkSite(site) {
  const cmd = COMMANDS.get(site.command);
  let keys = site.keys;
  if (keys && !Array.isArray(keys)) {
    const builder = PAYLOAD_BUILDERS[site.command];
    if (!builder) {
      return [`passes variable \`${keys.variable}\` — declare its builder in PAYLOAD_BUILDERS so the keys are checked`];
    }
    keys = objectLiteralKeys(builderReturnLiteral(builder.file, builder.fn));
  }
  keys = keys || [];
  if (keys.includes("...")) return ["spreads into the args object — keys cannot be verified statically"];
  const accepted = new Map(cmd.params.map((p) => [p.key, p]));
  const problems = [];
  for (const k of keys) {
    if (!accepted.has(k)) {
      const hint = cmd.params.find((p) => p.rustName === k);
      problems.push(hint ? `key \`${k}\` must be \`${hint.key}\` (Tauri camelCase)` : `unknown key \`${k}\``);
    }
  }
  for (const p of cmd.params) {
    if (!p.optional && !keys.includes(p.key)) problems.push(`missing required key \`${p.key}\``);
  }
  return problems;
}

test("Rust command parser finds the registered commands", () => {
  assert.ok(COMMANDS.size >= 50, `only ${COMMANDS.size} #[tauri::command] fns parsed`);
  assert.deepEqual(
    COMMANDS.get("watchlist_confirm_local").params.map((p) => p.key),
    ["runId", "account", "confirmedItems", "addedTickers", "feedback"],
  );
});

test("invoke site scanner sees the frontend call sites", () => {
  const seen = new Set(SITES.map((s) => s.command));
  for (const c of [
    "watchlist_confirm_local", "save_user_preferences_local", "run_by_id_local", "validate_isin_local",
    // v0.5.0 workspace: orders CSV export, live line names, line accuracy scorecard
    "export_orders_csv_local", "account_positions_local", "get_signal_scorecard_local",
  ]) {
    assert.ok(seen.has(c), `scanner missed invoke site for ${c}`);
  }
});

test("export_orders_csv_local takes the account and the CSV text", () => {
  assert.deepEqual(COMMANDS.get("export_orders_csv_local").params.map((p) => p.key), ["account", "csv"]);
  const site = SITES.find((s) => s.command === "export_orders_csv_local");
  assert.ok(site, "the result view must invoke export_orders_csv_local");
  assert.deepEqual(checkSite(site), []);
});

test("llm_usage_status_local takes an optional engine; every site passes it, nothing else", () => {
  const cmd = COMMANDS.get("llm_usage_status_local");
  assert.ok(cmd, "llm_usage_status_local must be a #[tauri::command]");
  assert.deepEqual(cmd.params.map((p) => [p.key, p.optional]), [["engine", true]]);
  const sites = SITES.filter((s) => s.command === "llm_usage_status_local");
  assert.ok(sites.length >= 2, "the splash and the account status read the usage");
  for (const site of sites) assert.deepEqual(checkSite(site), []);
  // The removed 1-token `codex exec` probe has no caller left.
  assert.ok(!COMMANDS.has("probe_codex_quota_local"));
  assert.ok(!SITES.some((s) => s.command === "probe_codex_quota_local"));
});

test("every frontend invoke passes exactly the Rust command's camelCase args", () => {
  const failures = [];
  for (const site of SITES) {
    for (const problem of checkSite(site)) {
      failures.push(`${site.file}:${site.line} ${site.command}: ${problem}`);
    }
  }
  assert.deepEqual(failures, []);
});
