#!/usr/bin/env node
// Can the codex we bundle still CALL Alfred's tools with the options Alfred
// starts it with? Runs a real `codex app-server` against a fake model served
// on localhost: no credential, no token, no network, invented data.
//
// For each profile (analysis, synthesis, chat) the fake model answers the
// first request with a call to an alfred-mcp tool, then with a closing
// message. The check passes when the tool's result comes back to the model.
//
// Usage:
//   node scripts/codex-tools-check.mjs --codex <codex binary> \
//     --alfred <alfred-desktop-backend binary> [--work <empty dir>] [--model <slug>]
//
// Options and instructions are read from src-tauri/src/codex.rs, so the check
// covers what ships. Exit 1 when a tool cannot be called.

import http from "node:http";
import { spawn } from "node:child_process";
import { mkdirSync, mkdtempSync, readFileSync, writeFileSync, existsSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const option = (name) => {
  const i = process.argv.indexOf(`--${name}`);
  return i > 0 ? process.argv[i + 1] : undefined;
};
const CODEX = option("codex");
const ALFRED = option("alfred");
if (!CODEX || !ALFRED) {
  console.error("usage: codex-tools-check.mjs --codex <binary> --alfred <binary> [--work <dir>] [--model <slug>]");
  process.exit(2);
}
const MODEL = option("model");
const WORK = option("work") ? resolve(option("work")) : mkdtempSync(join(tmpdir(), "codex-tools-check-"));

// ── What ships ──────────────────────────────────────────────────────────────

const RUST = readFileSync(join(ROOT, "src-tauri/src/codex.rs"), "utf8");
function between(start, end) {
  const from = RUST.indexOf(start);
  if (from < 0) throw new Error(`codex.rs: « ${start} » not found`);
  return RUST.slice(from + start.length, RUST.indexOf(end, from + start.length));
}
const strings = (block) => [...block.matchAll(/"((?:[^"\\]|\\.)*)"/gs)].map((m) => m[1].replace(/\\\n\s*/g, "").replace(/\\"/g, '"'));
const NO_AGENT_TOOLS = strings(between("const NO_AGENT_TOOLS: &[&str] = &[", "];"));
const SYNTHESIS_TOOLS = strings(between("const SYNTHESIS_TOOLS: &[&str] = &[", "];"));
const [BASE_INSTRUCTIONS] = strings(between("const ALFRED_THREAD: ThreadOptions = ThreadOptions {", "};"));
const [APPROVAL] = strings(between("const ALFRED_MCP_APPROVAL_OVERRIDE: &str =", ";"));

// ── Invented run ────────────────────────────────────────────────────────────

const RUN_ID = "0123456789ab";
const DATA = join(WORK, "data");
const CODEX_HOME = join(WORK, "codex-home");
for (const dir of [join(DATA, "runtime-state"), CODEX_HOME]) mkdirSync(dir, { recursive: true });
if (existsSync(join(CODEX_HOME, "auth.json"))) throw new Error("the codex home must hold no credential");
writeFileSync(join(DATA, "runtime-state", `${RUN_ID}.json`), JSON.stringify({
  run_id: RUN_ID,
  account: "PEA Exemple",
  agent_guidelines: "Investir prudemment.",
  portfolio: { valeur_totale: 300, positions: [{ ticker: "ACME", nom: "Acme SA", type: "position", quantite: 3, prix_actuel: 100, prix_revient: 80, valeur_actuelle: 300 }] },
  market: { ACME: { prix_actuel: 100, currency: "EUR", source: "exemple:spot" } },
  pending_recommandations: [{ line_id: "position:ACME", ticker: "ACME", type: "position", signal: "CONSERVER", conviction: "moderee", synthese: "Marqueur-Acme : conserver." }],
}));

const PROFILES = [
  { name: "analysis", tool: "get_line_data", args: { run_id: RUN_ID, line_id: "position:ACME" }, web: true },
  { name: "synthesis", tool: "get_run_context", args: { run_id: RUN_ID }, only: SYNTHESIS_TOOLS, web: false },
  { name: "chat", tool: "get_line_dossier", args: { run_id: RUN_ID, ticker: "ACME" }, only: ["get_line_dossier"], web: true },
];

// ── Fake model (OpenAI Responses API, streamed) ─────────────────────────────

let current = null;
const server = http.createServer((req, res) => {
  const chunks = [];
  req.on("data", (c) => chunks.push(c));
  req.on("end", () => {
    if (req.method !== "POST" || !req.url.endsWith("/responses")) {
      res.writeHead(404).end("{}");
      return;
    }
    const raw = Buffer.concat(chunks);
    const body = JSON.parse(raw.toString("utf8"));
    current.requests.push({ body, bytes: raw.length });
    const id = `resp_${current.requests.length}`;
    const item = current.requests.length === 1
      ? current.call(body)
      : { type: "message", role: "assistant", id: "msg_1", content: [{ type: "output_text", text: "Terminé." }] };
    res.writeHead(200, { "content-type": "text/event-stream" });
    const send = (type, data) => res.write(`event: ${type}\ndata: ${JSON.stringify({ type, ...data })}\n\n`);
    send("response.created", { response: { id } });
    send("response.output_item.done", { output_index: 0, item });
    send("response.completed", { response: { id, usage: { input_tokens: 0, output_tokens: 0, total_tokens: 0 } } });
    res.end();
  });
});
await new Promise((r) => server.listen(0, "127.0.0.1", r));
const BASE_URL = `http://127.0.0.1:${server.address().port}/v1`;

/** Tool blocks of a request: beside the input or inside it, per model. */
const toolBlocks = (body) => [
  ...(body.tools || []),
  ...body.input.filter((i) => i.type === "additional_tools").flatMap((i) => i.tools),
];

/** Every tool of a request, flattened (codex groups tools in namespaces). */
const toolsOf = (body) => toolBlocks(body).flatMap((t) => t.type === "namespace"
  ? t.tools.map((inner) => ({ ...inner, namespace: t.name }))
  : [t]);

/** Names offered to the model, those callable from an `exec` script included. */
const toolNames = (body) => toolsOf(body).flatMap((t) => [
  t.name || t.type,
  ...[...(t.description || "").matchAll(/^### `(\w+)`/gm)].map((m) => `exec:${m[1]}`),
]);

/** The model's call to `tool`: in code mode, a script which also reports the
 *  tools it can see (that is how the model finds Alfred's). */
function callOf(body, tool, args) {
  if (toolsOf(body).some((t) => t.name === "exec")) {
    const input = [
      'text("VISIBLE " + ALL_TOOLS.map((t) => t.name).filter((n) => n.startsWith("mcp__")).join(","));',
      `text(JSON.stringify(await tools.mcp__alfred_mcp__${tool}(${JSON.stringify(args)})));`,
    ].join("\n");
    return { type: "custom_tool_call", id: "ctc_1", call_id: "call_1", name: "exec", input };
  }
  return {
    type: "function_call", id: "fc_1", call_id: "call_1", namespace: "mcp__alfred_mcp", name: tool,
    arguments: JSON.stringify(args),
  };
}

// ── One turn ────────────────────────────────────────────────────────────────

async function turn(profile, { slim }) {
  const mcpArgs = ["--mcp-server", "--data-dir", DATA, ...(profile.only ? ["--tools", profile.only.join(",")] : [])];
  const config = [
    `mcp_servers.alfred-mcp.command='${resolve(ALFRED)}'`,
    `mcp_servers.alfred-mcp.args=[${mcpArgs.map((a) => `'${a}'`).join(", ")}]`,
    `mcp_servers.alfred-mcp.env={ALFRED_API_ENABLED="0"}`,
    APPROVAL,
    ...(slim ? NO_AGENT_TOOLS : []),
    ...(profile.web ? [] : ['web_search="disabled"']),
    'model_provider="fake"',
    // Named like the real provider: codex only offers the web search to it.
    `model_providers.fake={name="OpenAI", base_url="${BASE_URL}", wire_api="responses"}`,
    "analytics.enabled=false",
    ...(MODEL ? [`model="${MODEL}"`] : []),
  ];
  const seen = { requests: [], call: (body) => callOf(body, profile.tool, profile.args) };
  current = seen;
  const child = spawn(CODEX, ["app-server", ...config.flatMap((c) => ["-c", c])], {
    cwd: WORK,
    env: { PATH: process.env.PATH, HOME: WORK, CODEX_HOME },
    stdio: ["pipe", "pipe", "pipe"],
  });
  let stderr = "";
  child.stderr.on("data", (d) => { stderr = (stderr + d).slice(-2000); });
  const waiting = [];
  let buffer = "";
  child.stdout.on("data", (data) => {
    buffer += data;
    const lines = buffer.split("\n");
    buffer = lines.pop();
    for (const line of lines.filter(Boolean)) {
      const message = JSON.parse(line);
      for (const w of [...waiting]) if (w.match(message)) { waiting.splice(waiting.indexOf(w), 1); w.done(message); }
    }
  });
  const until = (what, match) => new Promise((done, fail) => {
    const timer = setTimeout(() => fail(new Error(`${profile.name}: no ${what}\n${stderr}`)), 90_000);
    const settle = (f) => (v) => { clearTimeout(timer); f(v); };
    waiting.push({ match, done: settle(done) });
    child.once("exit", (code) => settle(fail)(new Error(`${profile.name}: codex exited ${code}\n${stderr}`)));
  });
  const send = (message) => child.stdin.write(`${JSON.stringify(message)}\n`);
  const request = async (id, method, params) => {
    const answer = until(method, (m) => m.id === id && !m.method);
    send({ id, method, params });
    const { result, error } = await answer;
    if (error) throw new Error(`${profile.name}: ${method} refused: ${JSON.stringify(error)}`);
    return result;
  };
  try {
    await request(1, "initialize", { clientInfo: { name: "codex-tools-check", version: "0" } });
    send({ method: "initialized" });
    const thread = await request(2, "thread/start", {
      approvalPolicy: "never", ephemeral: true, ...(slim ? { baseInstructions: BASE_INSTRUCTIONS } : {}),
    });
    const finished = until("turn/completed", (m) => m.method === "turn/completed");
    await request(3, "turn/start", { threadId: thread.thread.id, input: [{ type: "text", text: "Bonjour." }] });
    const { params } = await finished;
    return { ...seen, model: thread.model, status: params.turn.status, error: params.turn.error };
  } finally {
    child.removeAllListeners("exit");
    child.kill();
  }
}

/** What the tool answered, as the model reads it in its second request. */
function toolOutput(run) {
  const output = run.requests[1]?.body.input.find((i) => /_call_output$/.test(i.type) && i.call_id === "call_1")?.output;
  return typeof output === "string" ? output : (output || []).map((o) => o.text || "").join("\n");
}

/** Instructions of a request: beside the input or as its developer messages. */
const instructionsOf = (body) => (body.instructions || "") + body.input
  .filter((i) => i.role === "developer" && i.type === "message")
  .flatMap((i) => i.content.map((c) => c.text || "")).join("\n");

const failures = [];
for (const profile of PROFILES) {
  for (const slim of [false, true]) {
    const run = await turn(profile, { slim });
    const [first] = run.requests;
    if (!first) throw new Error(`${profile.name}: no request reached the model (${JSON.stringify(run.error)})`);
    const label = `${profile.name} ${slim ? "as shipped" : "codex defaults"}`;
    writeFileSync(join(WORK, `${label.replace(/ /g, "-")}.json`), JSON.stringify(run.requests.map((r) => r.body), null, 1));
    const names = toolNames(first.body);
    const web = names.some((n) => /web/.test(n));
    const output = toolOutput(run);
    const answered = output.includes("ACME");
    const visible = output.match(/VISIBLE (\S*)/)?.[1].split(",").map((n) => n.replace("mcp__alfred_mcp__", ""));
    console.log([
      `== ${label} (${run.model})`,
      `   request ${first.bytes} bytes: tools ${JSON.stringify(toolBlocks(first.body)).length}, instructions ${instructionsOf(first.body).length}`,
      `   tools: ${names.join(" ")}`,
      ...(visible ? [`   alfred-mcp tools visible: ${visible.join(" ")}`] : []),
      `   ${profile.tool}: ${answered ? "answered, result read by the model" : `NO ANSWER: ${output.slice(0, 300)}`}; web search ${web ? "offered" : "not offered"}`,
    ].join("\n"));
    if (!slim) continue;
    if (!answered) failures.push(`${profile.name}: ${profile.tool} did not answer`);
    if (web !== profile.web) failures.push(`${profile.name}: web search ${web ? "offered" : "missing"}`);
    if (profile.only && visible && [...visible].sort().join() !== [...profile.only].sort().join()) {
      failures.push(`${profile.name}: visible tools ${visible} instead of ${profile.only}`);
    }
    const coding = names.filter((n) => /exec_command|write_stdin|view_image|spawn_agent/.test(n));
    if (coding.length) failures.push(`${profile.name}: coding tools still offered: ${coding}`);
  }
}
server.close();
if (failures.length) {
  console.error(`CODEX TOOLS CHECK FAILED:\n${failures.join("\n")}`);
  process.exit(1);
}
console.log(`codex tools check ok (requests kept in ${WORK})`);
process.exit(0);
