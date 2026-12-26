import test from "node:test";
import assert from "node:assert/strict";

import { buildTokenUsageView } from "../src/desktop-shell/report-view-model.js";

const fr = (n) => n.toLocaleString("fr-FR");

test("token footer shows the cached part of the input and keeps the cost « estimé »", () => {
  const view = buildTokenUsageView({
    run_statistics: {
      token_usage: {
        total_tokens: 356_000, input_tokens: 344_000, output_tokens: 12_000,
        cached_input_tokens: 327_000, cost_eur: 0.31, model: "gpt-5",
      },
    },
  });
  assert.equal(view.cachedInputTokens, 327_000);
  assert.equal(view.tokensLabel, `${fr(356_000)} tokens (in ${fr(344_000)} dont ${fr(327_000)} en cache / out ${fr(12_000)})`);
  assert.equal(view.costLabel, "Coût estimé : 0.31 €");
});

test("token footer without cached tokens (older runs) keeps its format", () => {
  const view = buildTokenUsageView({
    run_statistics: { token_usage: { total_tokens: 300, input_tokens: 250, output_tokens: 50, cost_eur: 0.01 } },
  });
  assert.equal(view.cachedInputTokens, 0);
  assert.equal(view.tokensLabel, `${fr(300)} tokens (in ${fr(250)} / out ${fr(50)})`);
  assert.equal(buildTokenUsageView({ run_statistics: { token_usage: { total_tokens: 0, cost_eur: 0 } } }), null);
});
