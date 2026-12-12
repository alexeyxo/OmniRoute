import assert from "node:assert/strict";
import { setTimeout as delay } from "node:timers/promises";
import { DatabaseSync } from "node:sqlite";
import { join } from "node:path";
export async function check({ request, root, cookie, data, hits }) {
  const prefs = "/api/settings/cache-config";
  const update = (v) => request(prefs, v, true, "PUT");
  const clear = () => request("/api/cache/stats", undefined, true, "DELETE");
  const original = await request(prefs);
  const payload = {
    model: "test/synced",
    stream: false,
    messages: [{ role: "user", content: "test-cache" }],
  };
  async function call(extra = {}, headers = {}, status = 200) {
    const r = await fetch(root + "/v1/chat/completions", {
      method: "POST",
      headers: { cookie, "content-type": "application/json", ...headers },
      body: JSON.stringify({ ...payload, ...extra }),
      signal: AbortSignal.timeout(10000),
    });
    const text = await r.text();
    assert.equal(r.status, status, text.slice(0, 180));
    if (status === 200 && !extra.stream)
      assert.equal(JSON.parse(text).choices[0].message.content, "hi");
    if (extra.stream) assert.match(text, /\[DONE\]/);
    return {
      usage: status === 200 && !extra.stream ? JSON.parse(text).usage : undefined,
      hit: r.headers.get("x-omniroute-cache"),
      replay: r.headers.get("x-omniroute-idempotent"),
    };
  }
  await clear();
  await update({
    semanticCacheEnabled: true,
    semanticCacheMaxSize: 2,
    semanticCacheTTL: 30000,
    idempotencyWindowMs: 5000,
  });
  let start = hits();
  const count = (await request("/api/usage/history")).totalRequests;
  const batch = await Promise.all(
    Array.from({ length: 8 }, () => call({ temperature: 0.4 }, { "idempotency-key": "batch" }))
  );
  assert.equal(hits() - start, 1);
  assert.equal(batch.filter((r) => r.replay === "true").length, 7);
  assert.equal((await request("/api/usage/history")).totalRequests, count + 1);
  await call({ temperature: 0.5 }, { "idempotency-key": "batch" }, 409);
  start = hits();
  const repeated = await Promise.all(Array.from({ length: 8 }, () => call()));
  assert.equal(hits() - start, 1);
  assert.equal(repeated.filter((r) => r.hit === "HIT").length, 7);
  const stats = await request("/api/cache/stats");
  assert.equal(stats.hits, 7);
  assert.equal(stats.misses, 1);
  assert.equal(stats.maxSize, 2);
  assert.equal(stats.size, 1);
  assert.ok(stats.bytes > 0 && stats.bytes <= stats.maxBytes);
  const info = await request("/api/cache");
  assert.equal(info.idempotency.activeKeys, 1);
  assert.equal(info.idempotency.windowMs, 5000);
  assert.equal(typeof info.promptCache.byProvider, "object");
  assert.equal(info.semanticCache.hits, 7);
  assert.equal(info.semanticCache.tokensSaved, 91);
  assert.equal(info.semanticCache.dbEntries, 1);
  const db = new DatabaseSync(join(data, "storage.sqlite"), { readOnly: true });
  try {
    const entry = db.prepare("SELECT response,hit_count FROM semantic_cache").get();
    assert.match(entry.response, /^enc:v1:/);
    assert.equal(entry.hit_count, 7);
  } finally {
    db.close();
  }
  assert.equal((await call({}, { "x-omniroute-no-cache": "true" })).hit, null);
  assert.equal((await call({ max_tokens: 10 })).hit, null);
  assert.equal((await call({ temperature: 0.7 })).hit, null);
  assert.equal((await call({ stream: true })).hit, null);
  const buffered = await call();
  assert.equal(buffered.hit, "HIT");
  assert.equal(buffered.usage.prompt_tokens, 2010);
  await request("/api/settings", { usageTokenBuffer: 0 }, true, "PATCH");
  const unbuffered = await call();
  assert.equal(unbuffered.hit, "HIT");
  assert.equal(unbuffered.usage.prompt_tokens, 10);
  await request("/api/settings", { usageTokenBuffer: 2000 }, true, "PATCH");
  const key = await request("/api/keys", { name: "cache isolation", allowedModels: ["test/*"] });
  const scoped = { authorization: "Bearer " + key.key };
  assert.equal((await call({}, scoped)).hit, null);
  assert.equal((await call({}, scoped)).hit, "HIT");
  assert.equal((await request("/api/cache/stats")).size, 2);
  assert.ok((await request("/api/cache/stats")).evictions > 0);
  await request("/api/keys/" + key.id, undefined, true, "DELETE");
  await call({}, scoped, 401);
  const priv = await request("/api/keys", {
    name: "no-log",
    noLog: true,
    allowedModels: ["test/*"],
  });
  start = hits();
  for (let i = 0; i < 2; i++)
    await call({}, { authorization: "Bearer " + priv.key, "x-request-id": "private" });
  assert.equal(hits() - start, 2);
  await request("/api/keys/" + priv.id, undefined, true, "DELETE");
  await clear();
  await update({ semanticCacheTTL: 50, idempotencyWindowMs: 50 });
  await call({}, { "x-request-id": "expires" });
  await delay(100);
  const expired = await call({}, { "x-request-id": "expires" });
  assert.equal(expired.hit, null);
  assert.equal(expired.replay, null);
  await update({ semanticCacheEnabled: false });
  assert.equal((await call()).hit, null);
  await update(original);
  await clear();
  console.log("Chat cache, isolation, expiry, idempotency and concurrent billing passed");
}
