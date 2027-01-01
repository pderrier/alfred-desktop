// The CLI (`alfred-cli/`) compiles the desktop's own modules. Both binaries
// must keep reading the one module list, with the same dependencies.
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

const read = (path) => readFileSync(new URL(`../${path}`, import.meta.url), "utf8");

/** Module names declared in `source`, without the `#[cfg(test)]` ones. */
function declaredModules(source) {
  const shipped = source.replace(/#\[cfg\(test\)\]\s*(?:#\[path[^\]]*\]\s*)?mod \w+\s*;/g, "");
  return [...shipped.matchAll(/^\s*(?:pub(?:\([^)]*\))?\s+)?mod (\w+)\s*;/gm)].map((m) => m[1]);
}

/** `name → specification` of the `[dependencies]` table, whitespace-normalised. */
function dependencies(manifest) {
  const table = manifest.split(/^\[dependencies\]$/m)[1].split(/^\[/m)[0];
  const entries = [...table.matchAll(/^([\w-]+)\s*=\s*(.+)$/gm)];
  return Object.fromEntries(entries.map(([, name, spec]) => [name, spec.replace(/\s+/g, " ").trim()]));
}

test("declaredModules sees plain, public and path modules, not the test ones", () => {
  const source = '#[path = "x/a.rs"]\nmod a;\npub mod b;\npub(crate) mod c;\n#[cfg(test)]\n#[path = "t.rs"]\nmod t;\n#[cfg(test)]\nmod u;\nmod inline {\n}\n';
  assert.deepEqual(declaredModules(source), ["a", "b", "c"]);
});

test("both binaries take every module from app_modules.rs and declare none of their own", () => {
  const roots = { "src-tauri/src/main.rs": "app_modules.rs", "alfred-cli/src/main.rs": "../../src-tauri/src/app_modules.rs" };
  for (const [root, list] of Object.entries(roots)) {
    const source = read(root);
    assert.ok(source.includes(`include!("${list}");`), `${root} must include ${list}`);
    assert.deepEqual(declaredModules(source), [], `${root}: declare the module in src-tauri/src/app_modules.rs`);
  }
  assert.ok(declaredModules(read("src-tauri/src/app_modules.rs")).length > 50);
});

test("the CLI has the desktop's dependencies, without Tauri", () => {
  const desktop = dependencies(read("src-tauri/Cargo.toml"));
  for (const name of Object.keys(desktop)) if (name.startsWith("tauri")) delete desktop[name];
  assert.deepEqual(dependencies(read("alfred-cli/Cargo.toml")), desktop);
});

test("no GUI library is linked into the CLI", () => {
  const packages = [...read("alfred-cli/Cargo.lock").matchAll(/^name = "([^"]+)"$/gm)].map((m) => m[1]);
  assert.deepEqual(packages.filter((name) => /^(tauri|wry|tao|gtk|gdk|webkit|javascriptcore)/.test(name)), []);
});
