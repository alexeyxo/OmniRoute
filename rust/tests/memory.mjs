import { comparedResponses } from "../../tests/integration/rust-evidence.mjs";
import assert from "node:assert/strict";
import { setTimeout as delay } from "node:timers/promises";
export async function checkMemory({ api, cookie, base, dbs }) {
  await checkProviders({ api, base, cookie, dbs });
  const all = await import("../../src/app/api/memory/route.ts");
  const one = await import("../../src/app/api/memory/[id]/route.ts");
  const health = await import("../../src/app/api/memory/health/route.ts");
  const ids = new Map();
  let checks = 0;
  function normalize(ts, rs, key) {
    if (Array.isArray(ts)) return ts.map((v, i) => normalize(v, rs?.[i]));
    if (ts && typeof ts === "object")
      return Object.fromEntries(Object.entries(ts).map(([k, v]) => [k, normalize(v, rs?.[k], k)]));
    if (key === "latencyMs") {
      assert(ts >= 0 && rs >= 0);
      return rs;
    }
    if (["createdAt", "updatedAt"].includes(key)) {
      assert(Math.abs(Date.parse(ts) - Date.parse(rs)) < 10000);
      return rs;
    }
    return ids.get(ts) ?? ts;
  }
  async function both(method, suffix = "", input) {
    const item = suffix.startsWith("/") && suffix !== "/health";
    const id = suffix.slice(1);
    const opts = {
      method,
      headers: { cookie, "content-type": "application/json" },
      body: JSON.stringify(input),
    };
    const handler = item ? one : suffix === "/health" ? health : all;
    const ts = await handler[method](new Request(base + "/api/memory" + suffix, opts), {
      params: Promise.resolve({ id }),
    });
    const rs = await api("memory" + (ids.has(id) ? "/" + ids.get(id) : suffix), opts);
    const a = await ts.json(),
      b = await rs.json();
    if (method === "POST" && a.id?.id && b.id?.id) {
      if (ids.has(a.id.id)) assert.equal(ids.get(a.id.id), b.id.id);
      ids.set(a.id.id, b.id.id);
    }
    try {
      assert.equal(rs.status, ts.status, JSON.stringify({ a, b }).slice(0, 380));
      comparedResponses(ts, rs);
      assert.deepEqual(b, normalize(a, b));
    } catch (e) {
      console.error("memory", checks, method, suffix);
      throw e;
    }
    checks++;
    return a;
  }
  const count = () => dbs.map((db) => db.prepare("SELECT count(*) AS n FROM memories").get().n);
  const before = count();
  for (const db of dbs)
    db.exec(
      "INSERT INTO memories (id,api_key_id,type,key,content) VALUES('memory-probe-existing','health-check','factual','__extraction_test__','preserve me')"
    );
  try {
    assert.equal((await both("GET", "/health")).working, true);
    for (const db of dbs)
      assert.equal(
        db.prepare("SELECT content FROM memories WHERE id='memory-probe-existing'").get()?.content,
        "preserve me"
      );
  } finally {
    for (const db of dbs) db.exec("DELETE FROM memories WHERE id='memory-probe-existing'");
  }
  assert.deepEqual(count(), before);
  for (const method of ["GET", "PUT", "DELETE"])
    await both(method, "/missing", method === "PUT" ? {} : undefined);
  for (const body of [
    null,
    {},
    { content: "", key: false, type: "other" },
    { content: "x", key: "k", metadata: null },
    { key: "k", content: "yes", expiresAt: "invalid" },
  ])
    await both("POST", "", body);
  const common = {
    apiKeyId: "tenant-a",
    sessionId: "session",
    key: "test",
    content: "Привет 🍵",
    metadata: { category: "tools", source: "sample" },
  };
  const first = (await both("POST", "", common)).id.id;
  await delay(5);
  const second = (
    await both("POST", "", {
      ...common,
      key: "new",
      content: "check",
      type: "semantic",
      expiresAt: "2039-03-05T01:00:00+01:00",
    })
  ).id.id;
  await delay(5);
  const third = (await both("POST", "", { ...common, apiKeyId: "tenant-b", type: "procedural" })).id
    .id;
  assert.notEqual(first, third);
  assert.equal(
    (await both("POST", "", { ...common, content: "updated", metadata: { source: "changed" } })).id
      .id,
    first
  );
  for (const query of [
    "?apiKeyId=tenant-a",
    "?apiKeyId=tenant-a&limit=1&page=2",
    "?apiKeyId=tenant-a&offset=1&limit=1",
    "?q=DATED",
    "?sessionId=session&category=tools&limit=1",
    "?type=semantic",
    "?apiKeyId=tenant-b",
    "?category=none",
  ])
    await both("GET", query);
  const path = "/" + first;
  for (const patch of [
    null,
    { apiKeyId: "tenant-b" },
    { type: "invalid", key: "", content: 4, metadata: [] },
    {},
    { content: "new content", key: "updated", type: "episodic", metadata: { category: "other" } },
  ])
    await both("PUT", path, patch);
  const changed = (await both("GET", path)).memory;
  assert.equal(changed.apiKeyId, "tenant-a");
  assert.deepEqual(changed.metadata, { category: "other" });
  for (const id of [first, second, third]) await both("DELETE", "/" + id);
  await both("GET", path);
  assert.deepEqual(count(), before);
  console.log(
    checks +
      " paired memory responses, health rollback, scoped upsert, edits, filters and pagination passed"
  );
}

async function checkProviders({ api, base, cookie, dbs }) {
  const { invalidateDbCache } = await import("../../src/lib/db/readCache.ts");
  const headers = { cookie };
  const id = "openai-compatible-embeddings-offline-memory";
  const models = [
    { id: "vector", name: "Vector" },
    { id: "rank", name: "Rank", supportedEndpoints: ["rerank"] },
    { id: "chat", supportedEndpoints: ["chat"] },
  ];
  async function compare(kind) {
    const path = "memory/" + kind + "-providers";
    const ref = await import("../../src/app/api/" + path + "/route.ts");
    const ts = await ref.GET(new Request(base + "/api/" + path, { headers }));
    const rs = await api(path, { headers });
    assert.equal(ts.status, 200);
    assert.equal(rs.status, ts.status);
    comparedResponses(ts, rs);
    const text = await rs.text();
    assert(!text.includes("offline-memory-secret"));
    const actual = JSON.parse(text).providers;
    const expected = (await ts.json()).providers;
    assert.deepEqual(
      actual.map((v) => v.provider),
      expected.map((v) => v.provider)
    );
    expected.forEach((v, i) =>
      assert.deepEqual(
        actual[i],
        v,
        v.provider + " hasKey " + actual[i].hasKey + " expected " + v.hasKey
      )
    );
    return actual;
  }
  try {
    for (const db of dbs) {
      db.prepare(
        "INSERT INTO provider_nodes(id,name,type,api_type,prefix,base_url,created_at,updated_at) VALUES(?, 'Offline','openai-compatible','embeddings','offline-memory','http://127.0.0.1:1',datetime('now'),datetime('now'))"
      ).run(id);
      db.prepare("INSERT INTO key_value(namespace,key,value) VALUES('customModels',?,?)").run(
        id,
        JSON.stringify(models)
      );
      db.prepare(
        "INSERT INTO provider_connections(id,provider,auth_type,api_key,is_active,created_at,updated_at) VALUES('offline-memory-conn','cohere','apikey','offline-memory-secret',1,datetime('now'),datetime('now'))"
      ).run();
    }
    invalidateDbCache();
    for (const kind of ["embedding", "rerank"]) {
      const rows = await compare(kind);
      assert.equal(rows.find((p) => p.provider === "cohere").hasKey, true);
      assert.deepEqual(
        rows.find((p) => p.provider === "offline-memory").models.map((m) => m.name),
        kind === "embedding" ? ["Vector"] : ["Rank"]
      );
    }
    for (const db of dbs)
      db.prepare(
        "UPDATE provider_connections SET is_active=0 WHERE id='offline-memory-conn'"
      ).run();
    invalidateDbCache();
    for (const kind of ["embedding", "rerank"]) await compare(kind);
    console.log("4 paired memory provider selectors, active state and endpoint overrides passed");
  } finally {
    for (const db of dbs) {
      db.prepare("DELETE FROM provider_nodes WHERE id=?").run(id);
      db.prepare("DELETE FROM key_value WHERE namespace='customModels' AND key=?").run(id);
      db.prepare("DELETE FROM provider_connections WHERE id='offline-memory-conn'").run();
    }
    invalidateDbCache();
  }
}
