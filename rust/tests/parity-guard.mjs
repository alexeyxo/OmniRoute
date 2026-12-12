// Check the comparison itself against regressions seen in the original release.
import { compare } from "./stage-one/compare.mjs";
import { verify } from "./parity.mjs";
import { readFileSync } from "node:fs";
import assert from "node:assert/strict";
import test from "node:test";

const reference = JSON.parse(
  readFileSync(new URL("../../performance/parity.json", import.meta.url))
);
test("Local reports reject missing storage, dropped audio, and incorrect validation status", () => {
  assert(reference.overlay);
  verify(reference);
  for (const change of [
    (r) => (r.extra.ts.observations.archiveHasDatabase = false),
    (r) => (r.extra.ts.observations.audioFileForwarded = false),
    (r) =>
      (r.extra.ts.checks.find(
        (x) => x.action === "PUT /api/settings/memory" && x.status === 400
      ).status = 500),
  ]) {
    const copy = structuredClone(reference);
    change(copy);
    assert.throws(() => verify(copy), assert.AssertionError);
  }
});
test("A2A comparison rejects a changed terminal event, nested field, media type or HTTP status", () => {
  const row = {
    route: "POST /api/a2a/tasks/[id]/cancel",
    status: 200,
    mime: "application/json",
    v: { task: { state: "cancelled" } },
    terminal: "cancelled",
  };
  for (const change of [
    { terminal: "failed" },
    { v: { task: { state: "failed" } } },
    { mime: "text/event-stream" },
    { status: 201 },
  ]) {
    assert.throws(() => compare([[{ ...row, ...change }], [row]]), /Local API differences/);
  }
});
