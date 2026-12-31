import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

const read = (path) => readFileSync(new URL(`../${path}`, import.meta.url), "utf8");

test("both bundle scripts pin the codex version Alfred was checked on, and verify it", () => {
  const sh = read("scripts/prepare-codex-bundle.sh");
  const ps1 = read("scripts/prepare-codex-bundle.ps1");
  const version = sh.match(/^CODEX_VERSION="(\d+\.\d+\.\d+)"$/m)?.[1];
  assert.ok(version, "a full version, not a range nor « latest »");
  assert.equal(ps1.match(/^\$CodexVersion = "([^"]+)"\r?$/m)?.[1], version);
  assert.match(sh, /install -g "@openai\/codex@\$\{CODEX_VERSION\}"/);
  assert.match(ps1, /install -g "@openai\/codex@\$CodexVersion"/);
  assert.match(sh, /!= "codex-cli \$\{CODEX_VERSION\}" \]/);
  assert.match(ps1, /-ne "codex-cli \$CodexVersion"\) \{\s+throw/);
  assert.ok(read("src-tauri/src/codex.rs").includes(`Checked on codex ${version}`),
    "the reduced tool list was checked on the pinned version");
});
