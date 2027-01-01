// bump-version.sh must stop on a crate that does not compile, and say why.
import { test } from "node:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { chmodSync, cpSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { delimiter, join } from "node:path";
import { fileURLToPath } from "node:url";

const SCRIPTS = fileURLToPath(new URL("../scripts", import.meta.url));
const MANIFESTS = {
  "package.json": '{\n  "version": "1.0.0"\n}\n',
  "src-tauri/Cargo.toml": '[package]\nname = "app"\nversion = "1.0.0"\n',
  "src-tauri/tauri.conf.json": '{ "version": "1.0.0" }\n',
  "src-tauri/tauri.windows.conf.json": '{ "version": "1.0.0" }\n',
  "src-tauri/tauri.macos.conf.json": '{ "version": "1.0.0" }\n',
  "alfred-cli/Cargo.toml": '[package]\nname = "cli"\nversion = "1.0.0"\n',
  "README.md": "[v1.0.0](https://example.test/alfred/release/windows)\n",
};

/** A throwaway project whose `cargo` fails in `brokenCrate`. */
function project(t, brokenCrate = "none") {
  const dir = mkdtempSync(join(tmpdir(), "bump-version-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  for (const sub of ["src-tauri", "alfred-cli", "bin"]) mkdirSync(join(dir, sub));
  for (const [file, text] of Object.entries(MANIFESTS)) writeFileSync(join(dir, file), text);
  cpSync(SCRIPTS, join(dir, "scripts"), { recursive: true });
  const calls = join(dir, "cargo-calls");
  writeFileSync(join(dir, "bin/cargo"), `#!/usr/bin/env bash
crate="$(basename "$PWD")"
echo "$crate $1" >> "${calls}"
if [ "$crate" = "${brokenCrate}" ]; then echo "error[E0583]: file not found for module" >&2; exit 101; fi
`);
  chmodSync(join(dir, "bin/cargo"), 0o755);
  return {
    run: (script, ...args) => spawnSync("bash", [join(dir, "scripts", script), ...args], {
      encoding: "utf8",
      env: { ...process.env, PATH: `${join(dir, "bin")}${delimiter}${process.env.PATH}` },
    }),
    read: (file) => readFileSync(join(dir, file), "utf8"),
    cargoCalls: () => (existsSync(calls) ? readFileSync(calls, "utf8").trim().split("\n") : []),
  };
}

for (const crate of ["src-tauri", "alfred-cli"]) {
  test(`a broken ${crate} stops the bump with the compiler error and no version changed`, (t) => {
    const p = project(t, crate);
    const result = p.run("bump-version.sh", "1.1.0");
    assert.notEqual(result.status, 0);
    assert.match(result.stderr, /error\[E0583\]/);
    assert.match(result.stderr, new RegExp(`${crate} does not compile`));
    for (const [file, text] of Object.entries(MANIFESTS)) assert.equal(p.read(file), text, file);
  });
}

test("when both crates compile, every version moves", (t) => {
  const p = project(t);
  const result = p.run("bump-version.sh", "1.1.0");
  assert.equal(result.status, 0, result.stderr);
  for (const file of Object.keys(MANIFESTS)) {
    assert.match(p.read(file), /1\.1\.0/, file);
    assert.doesNotMatch(p.read(file), /1\.0\.0/, file);
  }
  assert.deepEqual(p.cargoCalls(), ["src-tauri check", "alfred-cli check", "src-tauri update", "alfred-cli update"]);
});

test("the release workflows' version sync never compiles", (t) => {
  const p = project(t, "alfred-cli");
  const result = p.run("sync-version-from-tag.sh", "refs/tags/v1.1.0");
  assert.equal(result.status, 0, result.stderr);
  assert.match(p.read("alfred-cli/Cargo.toml"), /version = "1\.1\.0"/);
  assert.deepEqual(p.cargoCalls(), []);
});
