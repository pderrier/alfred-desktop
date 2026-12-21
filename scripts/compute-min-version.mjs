#!/usr/bin/env node
// Compute the `min_version` floor for the desktop update manifest.
//
// Why: an optional release used to publish `min_version: null`, which erased
// the floor set by the previous mandatory release — users still below that
// mandatory version then saw the new release as optional (2026-12-21, v0.4.18).
//
// Rule (first match wins):
//   1. explicit `min_version` workflow input            → that value
//   2. this release is mandatory                         → this release's version
//   3. optional release → carry the previous manifest's floor forward:
//      max(previous.min_version, previous.version if previous.mandatory)
//   4. nothing known                                     → null
//
// Usage (CI): node scripts/compute-min-version.mjs <version> <mandatory> <explicit> <previous-manifest-url>
// Prints a JSON literal: "x.y.z" or null.

export function versionLessThan(a, b) {
  const pa = String(a).split(".").map((n) => parseInt(n, 10) || 0);
  const pb = String(b).split(".").map((n) => parseInt(n, 10) || 0);
  for (let i = 0; i < Math.max(pa.length, pb.length); i++) {
    const x = pa[i] || 0;
    const y = pb[i] || 0;
    if (x !== y) return x < y;
  }
  return false;
}

function maxVersion(a, b) {
  if (!a) return b || null;
  if (!b) return a;
  return versionLessThan(a, b) ? b : a;
}

export function computeMinVersion({ version, mandatory, explicit, previous }) {
  const explicitTrimmed = String(explicit || "").trim();
  if (explicitTrimmed) return explicitTrimmed;
  if (String(mandatory) === "true") return version;
  if (!previous || typeof previous !== "object") return null;
  const prevFloor = previous.mandatory === true ? previous.version : null;
  const floor = maxVersion(previous.min_version || null, prevFloor || null);
  // A floor can never exceed the release being published.
  if (floor && versionLessThan(version, floor)) return version;
  return floor;
}

async function main() {
  const [version, mandatory, explicit, prevUrl] = process.argv.slice(2);
  if (!version) {
    console.error("usage: compute-min-version.mjs <version> <mandatory> <explicit> <previous-manifest-url>");
    process.exit(2);
  }
  let previous = null;
  if (prevUrl && !String(explicit || "").trim() && String(mandatory) !== "true") {
    try {
      const res = await fetch(prevUrl);
      if (!res.ok) throw new Error(`HTTP ${res.status}`);
      previous = await res.json();
    } catch (e) {
      // Fail closed: an optional release must not silently drop the floor.
      console.error(`compute-min-version: cannot read previous manifest (${e.message})`);
      process.exit(1);
    }
  }
  const floor = computeMinVersion({ version, mandatory, explicit, previous });
  process.stdout.write(floor ? JSON.stringify(floor) : "null");
}

if (import.meta.url === `file://${process.argv[1]}`) {
  main();
}
