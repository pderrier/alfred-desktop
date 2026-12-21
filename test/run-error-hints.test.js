import test from "node:test";
import assert from "node:assert/strict";
import { formatBridgeError } from "../src/shared/run-operations-controller.js";

// A run that fails because the AI provider refused every model (backend
// error code `llm_model_unavailable`, run 01a297ab1294) must show an
// actionable hint next to the message, not a bare error code.
test("llm_model_unavailable failure carries an actionable hint", () => {
  const text = formatBridgeError({
    code: "llm_model_unavailable",
    message: "no usable AI model for this account — the provider rejected: gpt-5.5"
  });
  assert.match(text, /^llm_model_unavailable: no usable AI model/);
  assert.match(text, /hint: .*ALFRED_MODEL/);
});
