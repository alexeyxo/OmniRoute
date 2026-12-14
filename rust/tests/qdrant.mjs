import { comparedResponses } from "../../tests/integration/rust-evidence.mjs";
import assert from "node:assert/strict";
import { once } from "node:events";
import { createServer } from "node:http";
import { SignJWT } from "jose";

export async function checkQdrant({ api, base, cookie, dbs }) {
  const token = await new SignJWT({ authenticated: true })
    .setProtectedHeader({ alg: "HS256" })
    .setExpirationTime("1h")
    .sign(new TextEncoder().encode(process.env.JWT_SECRET));
  const { invalidateDbCache } = await import("../../src/lib/db/readCache.ts");
  const prefix = "settings/qdrant",
    id = "openai-compatible-qdrant-offline";
  const secret = "qdrant-fixture-1298";
  let count = 0,
    ready = 200,
    vector = "named",
    matches = 2,
    failDelete = false;
  const calls = [];
  const server = createServer(async (req, res) => {
    let raw = "";
    for await (const chunk of req) raw += chunk;
    const body = raw ? JSON.parse(raw) : null;
    const path = req.url;
    calls.push({ path, method: req.method, body, key: req.headers["api-key"] });
    function send(status, value) {
      res.writeHead(status, { "content-type": "application/json" });
      res.end(JSON.stringify(value));
    }
    if (path === "/v1/embeddings")
      return send(200, {
        object: "list",
        data: [{ object: "embedding", index: 0, embedding: [0.1, 0.2, 0.3] }],
        model: "local",
        usage: { total_tokens: 2, prompt_tokens: 2 },
      });
    if (path === "/readyz") {
      res.writeHead(ready);
      res.end("ready");
      return;
    }
    if (path === "/collections/sandbox%20one") {
      if (req.method === "PUT") return send(200, { result: true });
      if (vector === "outage") return send(503, { error: "service unavailable" });
      if (vector === "missing") return send(404, {});
      const vectors =
        vector === "named" ? { dense: { size: 3 } } : vector === "single" ? { size: 3 } : null;
      return send(200, { result: { config: { params: { vectors } } } });
    }
    if (path.endsWith("/points/count")) return send(200, { result: { count: matches } });
    if (path.endsWith("/points/delete?wait=true"))
      return send(failDelete ? 500 : 200, { result: true });
    if (path.endsWith("/points/search"))
      return send(200, {
        result: [{ id: 10, score: 0.87, payload: { kind: "omniroute_memory" } }, { id: "text" }],
      });
    send(400, { error: "unexpected request" });
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  const port = server.address().port;
  async function pair(suffix = "", body, status = 200) {
    const method = body === undefined ? "GET" : suffix ? "POST" : "PUT";
    const route = await import("../../src/app/api/settings/qdrant" + suffix + "/route.ts");
    const options = {
      method,
      headers: { "content-type": "application/json", cookie: "auth_token=" + token },
      body: typeof body === "string" ? body : JSON.stringify(body),
    };
    const ts = await route[method](new Request(base + "/api/" + prefix + suffix, options));
    const rs = await api(prefix + suffix, { ...options, headers: { ...options.headers, cookie } });
    const a = await ts.json(),
      b = await rs.json();
    assert.equal(ts.status, status, JSON.stringify(a));
    assert.equal(rs.status, status, JSON.stringify(b));
    comparedResponses(ts, rs);
    assert(!JSON.stringify(b).includes(secret));
    if (suffix === "/health") {
      assert(Number.isFinite(b.latencyMs) && b.latencyMs >= 0);
      if (a.error !== "not_configured") a.latencyMs = b.latencyMs;
    }
    assert.deepEqual(b, a);
    count++;
    return b;
  }
  const cachePath = "settings/cache-config/embedding-options";
  async function cacheOptions() {
    const { GET } =
      await import("../../src/app/api/settings/cache-config/embedding-options/route.ts");
    const response = await GET(
      new Request(base + "/api/" + cachePath, { headers: { cookie: "auth_token=" + token } })
    );
    const rust = await api(cachePath, { headers: { cookie } });
    assert.equal(response.status, 200);
    assert.equal(rust.status, 200);
    comparedResponses(response, rust);
    const a = await response.json(),
      b = await rust.json();
    assert.deepEqual(
      b.providers.map((p) => p.id),
      a.providers.map((p) => p.id)
    );
    for (const [i, provider] of a.providers.entries()) assert.deepEqual(b.providers[i], provider);
    return b.providers;
  }
  try {
    assert.equal((await api(cachePath)).status, 401);
    await cacheOptions();
    assert.equal((await api(prefix)).status, 401);
    await pair();
    await pair("/health");
    await pair("/cleanup", {});
    await pair("/search", { query: "test" });
    for (const body of [
      "{",
      null,
      { other: true },
      { port: 0 },
      { port: 65536 },
      { port: 1.3 },
      {
        host: 3,
        enabled: 4,
        apiKey: null,
        quantization: "int4",
        collection: "",
        embeddingModel: "",
      },
    ])
      await pair("", body, 400);
    for (const body of ["{", {}, { query: "", topK: 0 }, { query: "abc", topK: 51 }])
      await pair("/search", body, 400);
    assert.equal(calls.length, 0);
    for (const db of dbs) {
      db.prepare(
        "INSERT INTO provider_nodes(id,name,type,api_type,prefix,base_url,created_at,updated_at) VALUES(?, 'Fixture','openai-compatible','embeddings','local-vectors',?,datetime('now'),datetime('now'))"
      ).run(id, "http://127.0.0.1:" + port + "/v1");
      const insert = db.prepare(
        "INSERT INTO provider_connections(id,provider,auth_type,api_key,is_active,created_at,updated_at) VALUES(?,?,?,?,?,datetime('now'),datetime('now'))"
      );
      for (const [provider, kind, key, active] of [
        [id, "apikey", "fixture", 1],
        ["cohere", "apikey", "fixture", 1],
        ["ollama-local", "apikey", null, 1],
        ["bedrock", "oauth", null, 1],
        ["jina", "apikey", null, 1],
        ["openai", "apikey", "fixture", 0],
      ]) {
        insert.run("qdrant-offline-" + provider, provider, kind, key, active);
      }
    }
    invalidateDbCache();
    await cacheOptions();
    for (const db of dbs) {
      db.prepare(
        "UPDATE provider_connections SET name='Local Vectors',provider_specific_data=? WHERE id=?"
      ).run(
        JSON.stringify({ baseUrl: "http://127.0.0.1:" + port + "/v1" }),
        "qdrant-offline-" + id
      );
      const put = db.prepare("INSERT INTO key_value(namespace,key,value) VALUES(?,?,?)");
      put.run(
        "syncedAvailableModels",
        id + ":one",
        JSON.stringify([
          { id: "a", apiFormat: "embeddings", dimensions: 8, inputTokenLimit: 80 },
          { id: "chat", modelType: "chat" },
        ])
      );
      put.run(
        "customModels",
        id,
        JSON.stringify([
          { id: "a", name: "Preferred" },
          { id: "b", modelType: "embedding", supportedInputTypes: ["image"] },
        ])
      );
    }
    invalidateDbCache();
    const local = (await cacheOptions()).find((p) => p.id === id);
    assert.deepEqual(
      local.models.map((m) => m.rawId),
      ["a", "b"]
    );
    assert.equal(local.models[0].dimensions, 8);
    assert.equal(local.models[0].name, "Preferred");
    console.log(
      "3 paired cache embedding selectors including registry aliases, local catalog and overrides passed"
    );
    const catalog = await pair("/embedding-models");
    for (const provider of ["ollama-local", "cohere", "bedrock"])
      assert(
        catalog.models.some((m) => m.value.startsWith(provider + "/")),
        provider
      );
    assert(!catalog.models.some((m) => /^(openai|jina)\//.test(m.value)));
    const settings = await pair("", {
      host: " 127.0.0.1 ",
      port,
      collection: "sandbox one",
      quantization: "int8",
      embeddingModel: "invalid",
      apiKey: secret,
      enabled: false,
    });
    assert.equal(settings.apiKeyMasked, "***1298");
    assert.deepEqual(await pair(), settings);
    await pair("/cleanup", {});
    await pair("/search", { query: "test" });
    assert.equal(calls.length, 0);
    for (vector of ["named", "single", "missing", "none"]) await pair("/health");
    ready = 503;
    await pair("/health");
    ready = 200;
    await pair("", { enabled: true, embeddingModel: "local-vectors/local" });
    for (const db of dbs)
      assert.equal(
        JSON.parse(
          db
            .prepare(
              "SELECT value FROM key_value WHERE namespace='settings' AND key='memoryVectorStore'"
            )
            .get().value
        ),
        "qdrant"
      );
    matches = 0;
    const zero = await pair("/cleanup", {});
    assert.equal(zero.deletedCount, 0);
    assert(!calls.some((c) => c.path.includes("delete")));
    matches = 3;
    assert.equal((await pair("/cleanup", {})).deletedCount, 3);
    failDelete = true;
    assert.equal((await pair("/cleanup", {})).ok, false);
    for (const [i, c] of calls.entries())
      if (c.path.includes("delete")) {
        const filter = c.body.filter;
        assert.deepEqual(calls[i - 1].body, { filter, exact: true });
        assert.deepEqual(filter.must, [{ key: "kind", match: { value: "omniroute_memory" } }]);
        assert.equal(filter.should[0].range.lt - filter.should[1].range.lt, 30 * 86400);
      }
    vector = "named";
    const result = await pair("/search", { query: "test", topK: 38 });
    assert.equal(result.ok, true, JSON.stringify(result));
    assert.equal(result.results[0].id, "10");
    const searches = calls.filter((c) => c.path.endsWith("/search"));
    assert.equal(searches.length, 2);
    assert.deepEqual(searches[0].body, searches[1].body);
    assert.equal(searches[0].body.limit, 20);
    assert.equal(searches[0].body.vector.name, "dense");
    vector = "outage";
    const outage = await pair("/search", { query: "cannot inspect collection" });
    assert.equal(outage.ok, false);
    assert(!calls.some((c) => c.method === "PUT"));
    vector = "missing";
    await pair("", { quantization: "binary" });
    await pair("/search", { query: "create collection" });
    const creations = calls.filter((c) => c.method === "PUT");
    assert.equal(creations.length, 2);
    assert.deepEqual(creations[0].body, creations[1].body);
    for (const call of calls)
      assert.equal(call.key, call.path === "/v1/embeddings" ? undefined : secret);
    const cleared = await pair("", { apiKey: "", enabled: false, host: "", quantization: "none" });
    assert.equal(cleared.hasApiKey, false);
    await pair("/health");
    console.log(
      count,
      "paired Qdrant responses, scoped cleanup, named vectors and local embedding search passed"
    );
  } finally {
    const { waitForCallLogSaves } = await import("../../src/lib/usage/callLogs.ts");
    const drained = await waitForCallLogSaves(5000);
    server.close();
    assert(drained);
    for (const db of dbs) {
      db.prepare(
        "DELETE FROM key_value WHERE (namespace='syncedAvailableModels' AND key=?) OR (namespace='customModels' AND key=?)"
      ).run(id + ":one", id);
      db.prepare("DELETE FROM provider_connections WHERE id LIKE 'qdrant-offline-%'").run();
      db.prepare("DELETE FROM provider_nodes WHERE id=?").run(id);
      db.prepare("DELETE FROM usage_history WHERE provider=?").run(id);
    }
    invalidateDbCache();
  }
}
