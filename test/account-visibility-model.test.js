import test from "node:test";
import assert from "node:assert/strict";
import {
  partitionSidebarAccounts,
  HIDDEN_REASON_LABELS,
} from "../src/desktop-shell/account-visibility-model.js";

const ARCHIVED = "Compte historique archivé 07.01.2026";

// Prod-shaped dashboard meta (anonymised): two archived-history accounts
// sharing a display name, one live account hidden by the user.
const finaryMeta = {
  accounts: [{ name: "Plan Epargne en Action" }],
  hidden_accounts: [
    { key: "compte-historique-archive-07-01-2026-aaaa", name: ARCHIVED, reason: "archived_history", total_value: 4635 },
    { key: "compte-historique-archive-07-01-2026-bbbb", name: ARCHIVED, reason: "archived_history", total_value: 900 },
    { key: "gestion-libre-1", name: "GESTION LIBRE", reason: "user", total_value: 7260 },
  ],
  account_keys: { "Plan Epargne en Action": ["plan-epargne-en-action-1111"] },
};

test("visible Finary accounts carry their keys, CSV accounts have none", () => {
  const { visible } = partitionSidebarAccounts(
    [{ name: "Plan Epargne en Action", runs: [] }, { name: "Mon CSV", runs: [] }],
    finaryMeta,
  );
  assert.deepEqual(visible.map((a) => [a.name, a.keys]), [
    ["Plan Epargne en Action", ["plan-epargne-en-action-1111"]],
    ["Mon CSV", []],
  ]);
});

test("hidden accounts with runs move to the hidden list, keeping their runs", () => {
  const runs = [{ run_id: "r1" }];
  const { visible, hidden } = partitionSidebarAccounts([{ name: ARCHIVED, runs }], finaryMeta);
  assert.equal(visible.length, 0);
  const archived = hidden.find((a) => a.name === ARCHIVED);
  assert.deepEqual(archived.runs, runs, "existing runs stay readable");
  assert.deepEqual(archived.keys, [
    "compte-historique-archive-07-01-2026-aaaa",
    "compte-historique-archive-07-01-2026-bbbb",
  ]);
  assert.equal(archived.total_value, 5535);
  assert.equal(archived.hidden_reason, "archived_history");
});

test("hidden accounts without runs still get a restore entry", () => {
  const { hidden } = partitionSidebarAccounts([], finaryMeta);
  assert.deepEqual(hidden.map((a) => [a.name, a.hidden_reason]), [
    [ARCHIVED, "archived_history"],
    ["GESTION LIBRE", "user"],
  ]);
  assert.ok(hidden.every((a) => Array.isArray(a.runs)));
});

test("a name also carried by a visible account is never hidden", () => {
  const meta = {
    hidden_accounts: [{ key: "cto-2", name: "CTO", reason: "user", total_value: 1 }],
    account_keys: { CTO: ["cto-1"] },
  };
  const { visible, hidden } = partitionSidebarAccounts([{ name: "CTO", runs: [] }], meta);
  assert.deepEqual(visible.map((a) => a.name), ["CTO"]);
  assert.equal(hidden.length, 0);
});

test("missing visibility meta (older snapshot) leaves everything visible", () => {
  const { visible, hidden } = partitionSidebarAccounts([{ name: "PEA", runs: [] }], {});
  assert.deepEqual(visible.map((a) => [a.name, a.keys]), [["PEA", []]]);
  assert.equal(hidden.length, 0);
});

test("reason labels are FR copy", () => {
  assert.equal(HIDDEN_REASON_LABELS.archived_history, "Archivé par Finary");
  assert.equal(HIDDEN_REASON_LABELS.user, "Masqué par toi");
});
