import assert from "node:assert/strict";
import test from "node:test";
import { ensureCollection, normalizeQdrantConfig } from "../../src/lib/memory/qdrant.ts";

test("only a missing Qdrant collection triggers a create request", async (t) => {
  const cfg = normalizeQdrantConfig({
    qdrantHost: "localhost",
    qdrantApiKey: "fixture-key",
    qdrantCollection: "test",
    qdrantQuantization: "int8",
  });
  const calls: string[] = [];
  let status = 200;
  t.mock.method(globalThis, "fetch", async (_url: string, init: RequestInit) => {
    calls.push(String(init.method));
    if (init.method === "PUT") {
      assert.deepEqual(JSON.parse(String(init.body)).vectors, { size: 3, distance: "Cosine" });
      return new Response("{}", { status: 200 });
    }
    return new Response("unavailable fixture-key", { status });
  });
  await ensureCollection(cfg, 3);
  for (status of [401, 403, 429, 500, 503]) {
    await assert.rejects(ensureCollection(cfg, 3), { message: "unavailable ***" });
  }
  assert.deepEqual(calls, Array(6).fill("GET"));
  status = 404;
  await ensureCollection(cfg, 3);
  assert.deepEqual(calls.slice(6), ["GET", "PUT"]);
});
