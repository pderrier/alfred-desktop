import test from "node:test";
import assert from "node:assert/strict";
import { formatBridgeError } from "../src/shared/run-operations-controller.js";
import { inferCodedErrorFromText } from "../src/shared/bridge-client.js";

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

// Broken-network incident (2026-12-26): the Finary login succeeded in the
// browser but Alfred could not reach Finary — the toast must name the network.
test("finary_network_unreachable carries a connection hint", () => {
  const text = formatBridgeError({
    code: "finary_network_unreachable",
    message: "finary_network_unreachable:Finary login was completed in the browser but Alfred could not reach the Finary servers to validate it (timed out)"
  });
  assert.match(text, /^finary_network_unreachable: /);
  assert.match(text, /hint: Alfred n'arrive pas à joindre les serveurs Finary/);
});

// No run on a cached snapshot whose foreign amounts may read as euros.
test("finary_snapshot_outdated tells the user to reconnect Finary", () => {
  const text = "finary_snapshot_outdated:cached data of an older version, and Finary could not be reached";
  const code = inferCodedErrorFromText(text);
  assert.equal(code, "finary_snapshot_outdated");
  assert.match(formatBridgeError({ code, message: text }), /hint: .*reconnecte Finary, puis relance l'analyse/);
});

// The Rust error strings must survive the bridge's code inference intact,
// otherwise the hint / redeem copy keyed on the code never shows.
test("network error strings infer their transport code through the bridge", () => {
  assert.equal(
    inferCodedErrorFromText(
      "finary_network_unreachable:Finary login was completed in the browser but Alfred could not reach the Finary servers to validate it (https://api.example.test/users/me: Network Error: timed out reading response)"
    ),
    "finary_network_unreachable"
  );
  assert.equal(
    inferCodedErrorFromText(
      "alfred_api_request_failed:https://api.example.test/redeem: Network Error: timed out reading response"
    ),
    "alfred_api_request_failed"
  );
});
