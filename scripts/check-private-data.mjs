#!/usr/bin/env node
// Guard against publishing the maintainer's private data (account names,
// balances, Finary ids, contract numbers, addresses…) in this PUBLIC repo.
//
// The denylist NEVER lives in the repo. Terms come from:
//   1. a private file: $ALFRED_PRIVATE_DENYLIST or ~/.config/alfred/private-denylist.txt
//      (one literal term per line, `#` comments allowed);
//   2. identifiers derived from the local Alfred install when present
//      ($ALFRED_DATA_DIR, or the default app-data dirs): Finary connection /
//      correlation ids, account slugs and uuids, contract numbers. Generic
//      account labels are NOT auto-derived (too many false positives).
//
// Usage:
//   node scripts/check-private-data.mjs --range <git-range>   (used by pre-push)
//   node scripts/check-private-data.mjs --staged
// Exit 1 when a term is found; the term itself is masked in the output.

import { execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

export function parseDenylist(text) {
  return String(text || "")
    .split(/\r?\n/)
    .map((l) => l.trim())
    .filter((l) => l && !l.startsWith("#") && l.length >= 4);
}

const UUID = /[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/gi;

/** Derive private identifiers from a Finary snapshot / raw payload object. */
export function deriveIdentifiers(obj) {
  const out = new Set();
  const visit = (v, key) => {
    if (Array.isArray(v)) return v.forEach((x) => visit(x, key));
    if (v && typeof v === "object") return Object.entries(v).forEach(([k, x]) => visit(x, k));
    const s = v == null ? "" : String(v);
    if (!s) return;
    if (/^(connection_id|correlation_id|account_id|id)$/.test(key || "") && /^\d{7,}$/.test(s)) out.add(s);
    if (key === "slug") {
      for (const m of s.match(UUID) || []) { out.add(m); out.add(m.slice(0, 8)); }
    }
    for (const m of s.match(UUID) || []) out.add(m);
    for (const m of s.match(/Contrat num[ée]ro\s*:\s*(\d{6,})/gi) || []) out.add(m.replace(/\D/g, ""));
  };
  visit(obj);
  return [...out];
}

function defaultDataDirs() {
  const dirs = [];
  if (process.env.ALFRED_DATA_DIR) dirs.push(process.env.ALFRED_DATA_DIR);
  const home = os.homedir();
  dirs.push(path.join(home, "AppData", "Roaming", "alfred-desktop"));
  dirs.push(path.join(home, ".local", "share", "alfred-desktop"));
  dirs.push(path.join(home, "Library", "Application Support", "alfred-desktop"));
  // WSL: the Windows install
  try { for (const u of fs.readdirSync("/mnt/c/Users")) dirs.push(path.join("/mnt/c/Users", u, "AppData", "Roaming", "alfred-desktop")); } catch {}
  return dirs;
}

export function loadTerms() {
  const terms = new Set();
  const file = process.env.ALFRED_PRIVATE_DENYLIST || path.join(os.homedir(), ".config", "alfred", "private-denylist.txt");
  try { parseDenylist(fs.readFileSync(file, "utf8")).forEach((t) => terms.add(t)); } catch {}
  for (const dir of defaultDataDirs()) {
    for (const f of ["source-sync/finary-raw-latest.json", "user-preferences.json"]) {
      try { deriveIdentifiers(JSON.parse(fs.readFileSync(path.join(dir, f), "utf8"))).forEach((t) => terms.add(t)); } catch {}
    }
  }
  return [...terms];
}

/** Scan unified-diff text (+ commit messages). Returns [{term, file, line}]. */
export function scanDiff(diffText, terms) {
  const hits = [];
  let file = "";
  const lowered = terms.map((t) => [t, t.toLowerCase()]);
  for (const line of String(diffText).split("\n")) {
    if (line.startsWith("+++ ")) { file = line.slice(6); continue; }
    if (/(^|\/)(Cargo\.lock|package-lock\.json)$/.test(file) && !line.startsWith("commit-msg ")) continue;
    if (line.startsWith("commit-msg ")) file = "(commit message)";
    if (!(line.startsWith("+") || line.startsWith("commit-msg ")) || line.startsWith("+++")) continue;
    const l = line.toLowerCase();
    for (const [t, tl] of lowered) if (l.includes(tl)) hits.push({ term: t, file, line: line.slice(0, 160) });
  }
  return hits;
}

export const mask = (t) => (t.length <= 4 ? "****" : `${t.slice(0, 2)}…${t.slice(-2)} (${t.length} car.)`);

function main() {
  const args = process.argv.slice(2);
  const terms = loadTerms();
  if (terms.length === 0) {
    console.error("check-private-data: no private denylist found (~/.config/alfred/private-denylist.txt) and no local Alfred data — nothing to check.");
    process.exit(0);
  }
  let diff = "";
  if (args[0] === "--range") {
    const revs = args.slice(1); // e.g. ["<old>..<new>"] or ["<sha>", "--not", "--remotes"]
    diff = execFileSync("git", ["log", "-p", "--no-color", "--format=commit-msg %s%n%b", ...revs], { encoding: "utf8", maxBuffer: 512 * 1024 * 1024 });
  } else {
    diff = execFileSync("git", ["diff", "--cached", "--no-color"], { encoding: "utf8", maxBuffer: 512 * 1024 * 1024 });
  }
  const hits = scanDiff(diff, terms);
  if (hits.length) {
    console.error(`✗ Private data found in what you are about to publish (${hits.length} occurrence(s)):`);
    const seen = new Set();
    for (const h of hits) {
      const k = `${h.file}|${h.term}`;
      if (seen.has(k)) continue; seen.add(k);
      console.error(`  ${h.file}: term ${mask(h.term)}`);
    }
    console.error("  Replace it with fictional values (same shape), then retry. Do not bypass with --no-verify.");
    process.exit(1);
  }
  console.error(`✓ check-private-data: ${terms.length} private terms, nothing found.`);
}

if (import.meta.url === `file://${process.argv[1]}`) main();
