/**
 * Discussions with Alfred: the `chatScope` contract between the UI and Rust,
 * and what Alfred says first (line-chat.js, app-alfred-triggers.js,
 * app-chat-wizard.js, line-detail-panel.js).
 */
import test from "node:test";
import assert from "node:assert/strict";
import { register } from "node:module";
import { readFileSync, readdirSync } from "node:fs";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const SRC_ROOT = pathToFileURL(path.join(ROOT, "src") + "/").href;
register(
  "data:text/javascript," +
    encodeURIComponent(
      `export async function resolve(spec, ctx, next){` +
        `if(spec.startsWith("/desktop-shell/")){` +
        `return next(${JSON.stringify(SRC_ROOT)}+spec.slice(1), ctx);}` +
        `return next(spec, ctx);}`
    ),
  import.meta.url
);

const { lineChatScope, lineOpening, readSavedMemory } = await import("../src/desktop-shell/line-chat.js");
const { chatErrorText } = await import("../src/desktop-shell/app-chat-wizard.js");
const { stalePositionsChat } = await import("../src/desktop-shell/app-alfred-triggers.js");
const { userNoteHtml } = await import("../src/desktop-shell/line-detail-panel.js");

const camel = (name) => name.replace(/_([a-z])/g, (_, c) => c.toUpperCase());

/** Keys and kinds `chat_context::ChatScope` accepts, read from the Rust source. */
function rustChatScope() {
  const source = readFileSync(path.join(ROOT, "src-tauri/src/chat_context.rs"), "utf8");
  const [, attributes, body] = source.match(/#\[serde\(([^)]*)\)\]\s*pub struct ChatScope \{([\s\S]*?)\n\}/);
  assert.match(attributes, /rename_all = "camelCase"/);
  assert.match(attributes, /deny_unknown_fields/, "a misspelled key is an error, not a missing fact");
  const keys = [...body.matchAll(/^\s*pub (\w+):/gm)].map((m) => camel(m[1]));
  const build = source.slice(source.indexOf("pub(crate) fn build(scope: &ChatScope)"));
  const kinds = [...build.slice(0, build.indexOf("chat_scope_unknown")).matchAll(/^\s*((?:"\w+"(?: \| )?)+) =>/gm)]
    .flatMap((m) => [...m[1].matchAll(/"(\w+)"/g)].map((k) => k[1]));
  return { keys, kinds: new Set(kinds) };
}

/** The top-level keys of the object literal starting at `source[open]`. */
function literalKeys(source, open) {
  const keys = [];
  let depth = 0;
  let quote = "";
  let atKey = false;
  for (let i = open; i < source.length; i++) {
    const c = source[i];
    if (quote) {
      if (c === "\\") i++;
      else if (c === quote) quote = "";
      continue;
    }
    if (`"'\``.includes(c)) { quote = c; atKey = false; continue; }
    if ("{[(".includes(c)) { depth++; atKey = depth === 1; continue; }
    if ("}])".includes(c)) { depth--; if (depth === 0) return keys; continue; }
    if (c === "," && depth === 1) { atKey = true; continue; }
    const m = atKey && depth === 1 ? /^[A-Za-z_]\w*/.exec(source.slice(i)) : null;
    if (m) { keys.push(m[0]); i += m[0].length - 1; atKey = false; }
  }
  throw new Error("unterminated literal");
}

test("every chatScope the UI sends has the keys and the kind Rust reads", () => {
  const rust = rustChatScope();
  assert.deepEqual(rust.keys, ["kind", "runId", "ticker", "topic"]);
  assert.deepEqual([...rust.kinds].sort(), ["global", "line", "synthesis", "topic"]);
  const dir = path.join(ROOT, "src/desktop-shell");
  const seen = new Set();
  for (const file of readdirSync(dir).filter((f) => f.endsWith(".js"))) {
    const source = readFileSync(path.join(dir, file), "utf8");
    for (const m of source.matchAll(/\{\s*kind: "(global|line|synthesis|topic)"/g)) {
      const keys = literalKeys(source, m.index);
      for (const key of keys) assert.ok(rust.keys.includes(key), `${file}: unknown chatScope key ${key}`);
      if (m[1] === "line" || m[1] === "synthesis") assert.ok(keys.includes("runId"), `${file}: ${m[1]} without runId`);
      if (m[1] === "line") assert.ok(keys.includes("ticker"), `${file}: line without ticker`);
      seen.add(m[1]);
    }
    for (const m of source.matchAll(/chatScope: \{\s*(\w+)/g)) assert.equal(m[1], "kind", `${file}: a chatScope starts with its kind`);
  }
  assert.deepEqual([...seen].sort(), [...rust.kinds].sort(), "every place of a discussion was checked");
});

test("Alfred opens a line discussion in French words, never raw codes", () => {
  const rec = { runId: "r1", ticker: "ACME", signal: "ALLEGEMENT", conviction: "moderee" };
  assert.deepEqual(lineChatScope(rec), { kind: "line", runId: "r1", ticker: "ACME" });
  assert.equal(
    lineOpening(rec, "Acme (ACME)"),
    "Parlons de Acme (ACME). À ma dernière analyse, mon avis était : Allègement (conviction modérée). Qu'est-ce que tu veux creuser ?"
  );
  assert.match(lineOpening({ signal: "N/A", conviction: "N/A" }, "X"), /: pas d'avis arrêté \(conviction non précisée\)/);
});

test("a failed answer says what to do first, the technical detail last", () => {
  assert.equal(
    chatErrorText(new Error("chat_timeout")),
    "Je n'ai pas pu te répondre. Renvoie ton message dans un instant. (Détail technique : chat_timeout)"
  );
});

test("stale positions: Alfred only knows how many", () => {
  const chat = stalePositionsChat(3);
  assert.equal(chat.chatMessage, "3 positions n'ont pas été analysées récemment. Veux-tu qu'on commence par tes lignes les plus lourdes ?");
  assert.match(chat.chatTopic, /récemment \(3\)\. Tu ne sais pas lesquelles : conseille-lui de relancer une analyse/);
  assert.match(stalePositionsChat(1).chatMessage, /^1 position n'a pas été analysée récemment\./);
  assert.match(stalePositionsChat(2, "Deux lignes attendent.").chatMessage, /^Deux lignes attendent\. Veux-tu/);
});

test("the note of the line panel comes from the live memory", async () => {
  const calls = [];
  globalThis.window = { __TAURI__: { core: { invoke: async (name, args) => { calls.push([name, args]); return { note: "Je vise 45 EUR.", date: "2026-05-04" }; } } } };
  try {
    const scope = { kind: "line", runId: "r1", ticker: "ACME" };
    const saved = await readSavedMemory(scope);
    assert.deepEqual(calls, [["get_discussion_memory_local", { scope }]]);
    assert.match(userNoteHtml(saved), /<b>4 mai.*<\/b> · Je vise 45 EUR\./);
  } finally {
    delete globalThis.window;
  }
  assert.match(userNoteHtml({ note: "Il veut <garder>.", reworded: true }), /Ce que tu avais dit \(reformulé\) : Il veut &lt;garder&gt;/);
  assert.match(userNoteHtml({ note: "" }), /Pas encore de note/);
});
