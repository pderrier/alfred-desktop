import { test } from "node:test";
import assert from "node:assert/strict";
import { parseDenylist, deriveIdentifiers, scanDiff, mask } from "../scripts/check-private-data.mjs";

// All values below are fictional.
test("denylist ignores comments, blanks and too-short terms", () => {
  assert.deepEqual(parseDenylist("# private\nCompte Exemple Durand\n\nabc\n 9999999 \n"), ["Compte Exemple Durand", "9999999"]);
});

test("derives connection ids, slug uuids and contract numbers from a Finary-shaped payload", () => {
  const ids = deriveIdentifiers({
    accounts: [{ name: "Compte A", connection_id: 1234567, correlation_id: "7654321",
      slug: "compte-a-0a1b2c3d-1111-2222-3333-444455556666" }],
    note: "Contrat numéro : 12345678901",
  });
  assert.ok(ids.includes("1234567"));
  assert.ok(ids.includes("7654321"));
  assert.ok(ids.includes("0a1b2c3d-1111-2222-3333-444455556666"));
  assert.ok(ids.includes("0a1b2c3d"));
  assert.ok(ids.includes("12345678901"));
  assert.ok(!ids.includes("Compte A"), "generic labels are not auto-derived");
});

test("scan flags only added lines and commit messages, case-insensitively", () => {
  const diff = [
    "commit-msg fix: handle compte exemple durand",
    "+++ b/src/a.rs",
    "-old line with 1234567",
    "+new line with 1234567",
    " context Compte Exemple Durand",
  ].join("\n");
  const hits = scanDiff(diff, ["Compte Exemple Durand", "1234567"]);
  assert.deepEqual(hits.map((h) => [h.file, h.term]), [["(commit message)", "Compte Exemple Durand"], ["src/a.rs", "1234567"]]);
});

test("mask never prints the full term", () => {
  assert.equal(mask("1234567"), "12…67 (7 car.)");
  assert.equal(mask("abc"), "****");
});
