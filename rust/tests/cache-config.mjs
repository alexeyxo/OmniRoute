import { comparedResponses } from "../../tests/integration/rust-evidence.mjs";
import assert from "node:assert/strict";
import { once } from "node:events";
import { createServer } from "node:http";
import { randomUUID } from "node:crypto";
import { SignJWT } from "jose";

export async function checkCacheConfig({ api, base, cookie, dbs }) {
  const settings = await import("../../src/app/api/settings/cache-config/route.ts");
  const test = await import("../../src/app/api/settings/cache-config/test-embedding/route.ts");
  const jwt = await new SignJWT({ authenticated: true })
    .setProtectedHeader({ alg: "HS256" })
    .setExpirationTime("1h")
    .sign(new TextEncoder().encode(process.env.JWT_SECRET));
  const path = "settings/cache-config";
  const secret = "fixture-" + randomUUID();
  const requests = [];
  const server = createServer(async (req, res) => {
    let data = "";
    for await (const chunk of req) data += chunk;
    const valid = req.headers.authorization === "Bearer " + secret;
    requests.push({
      url: req.url,
      body: JSON.parse(data),
      key: valid ? "bound" : req.headers.authorization ? "other" : "none",
    });
    if (req.url.startsWith("/redirect")) res.writeHead(307, { Location: "/unexpected" });
    else if (req.url.startsWith("/error")) res.writeHead(429);
    else res.writeHead(200, { "content-type": "application/json" });
    res.end(
      JSON.stringify({ data: [{ embedding: req.url.startsWith("/empty") ? [] : [1, 2, 3] }] })
    );
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  const origin = "http://127.0.0.1:" + server.address().port;
  let count = 0;
  async function pair(method, body, status = 200) {
    const probe = method === "POST";
    const url = path + (probe ? "/test-embedding" : "");
    const options = {
      method,
      body: typeof body === "string" ? body : JSON.stringify(body),
      headers: { cookie, "content-type": "application/json" },
    };
    const ref = await (probe ? test : settings)[method](
      new Request(base + "/api/" + url, {
        ...options,
        headers: { ...options.headers, cookie: "auth_token=" + jwt },
      })
    );
    const rust = await api(url, options);
    comparedResponses(ref, rust);
    const results = [];
    count++;
    for (const response of [ref, rust]) {
      const raw = await response.text();
      assert(!raw.includes(secret));
      assert.equal(response.status, status, method + " case " + count);
      const data = JSON.parse(raw);
      if (probe && data.ok) {
        assert(Number.isInteger(data.latencyMs) && data.latencyMs >= 0);
        delete data.latencyMs;
      }
      results.push(data);
    }
    assert.deepEqual(results[1], results[0], method + " case " + count);
    return results[1];
  }
  const provider = "fixture-vectors",
    model = "paired";
  const probe = async (options, expectedPath, auth = "none", ok = true) => {
    const n = requests.length;
    const result = await pair("POST", { provider, model, ...options });
    assert.equal(result.ok, ok);
    if (ok) assert.equal(result.dimensions, 3);
    const expected = {
      url: expectedPath,
      body: { model, input: "OmniRoute semantic cache live probe test" },
      key: auth,
    };
    assert.deepEqual(requests.slice(n), expectedPath ? [expected, expected] : []);
  };
  try {
    assert.equal((await api(path + "/test-embedding", { method: "POST" })).status, 401);
    await pair("GET");
    for (const body of ["{", {}, { provider: " ", model }, { model, provider, dimensions: 0 }])
      await pair("POST", body, 400);
    for (const body of [
      "{",
      { semanticCacheThreshold: 2 },
      { semanticCacheBackend: "file" },
      { semanticCacheEmbeddingBaseUrl: origin + "?x=1" },
    ])
      await pair("PUT", body, 400);
    await probe({}, null, "none", false);
    for (const suffix of ["", "/v1", "/v1/", "/v1/embeddings/"])
      await probe({ baseUrl: origin + suffix, apiKey: secret }, "/v1/embeddings", "bound");
    for (const suffix of ["empty", "error", "redirect"])
      await probe(
        { baseUrl: origin + "/" + suffix },
        "/" + suffix + "/v1/embeddings",
        "none",
        false
      );
    for (const db of dbs) {
      const insert = db.prepare(
        "INSERT INTO provider_connections(id,provider,auth_type,api_key,provider_specific_data,priority,is_active,created_at,updated_at) VALUES(?,?,'apikey',?,?,?, ?,datetime('now'),datetime('now'))"
      );
      for (const [name, priority, active] of [
        ["disabled", 1, 0],
        ["secondary", 10, 1],
        ["primary", 2, 1],
      ]) {
        insert.run(
          "embedding-probe-" + name,
          provider,
          secret,
          JSON.stringify({ baseUrl: origin + "/" + name }),
          priority,
          active
        );
      }
    }
    const { invalidateDbCache } = await import("../../src/lib/db/readCache.ts");
    invalidateDbCache();
    await probe({}, "/primary/v1/embeddings", "bound");
    await probe({ baseUrl: origin + "/primary/v1/embeddings" }, "/primary/v1/embeddings", "bound");
    await probe({ baseUrl: origin + "/different" }, "/different/v1/embeddings");
    await probe(
      { baseUrl: origin + "/different", apiKey: "explicit" },
      "/different/v1/embeddings",
      "other"
    );
    const config = {
      semanticCacheThreshold: 0.75,
      semanticCacheVectorEnabled: true,
      semanticCacheEmbeddingProvider: provider,
      semanticCacheEmbeddingModel: model,
      semanticCacheEmbeddingBaseUrl: origin + "/v1",
      semanticCacheEmbeddingApiKey: secret,
      semanticCacheRedisUrl: "redis://fixture:" + secret + "@localhost:6379",
      semanticCacheEmbeddingDimension: 3,
      modelCatalogCacheTtlMs: 2000,
      alwaysPreserveClientCache: "never",
      idempotencyWindowMs: 1901,
    };
    await pair("PUT", config);
    const view = await pair("GET");
    assert.equal(view.semanticCacheEmbeddingApiKey, "********");
    assert.equal(view.semanticCacheRedisUrl, "********");
    const summary = await api("settings", { headers: { cookie } });
    assert.equal(summary.status, 200);
    assert(!(await summary.text()).includes(secret));
    const persisted = dbs[0]
      .prepare(
        "SELECT value FROM key_value WHERE namespace='databaseSettings' AND key='cache.semanticCacheEmbeddingApiKey'"
      )
      .get();
    assert(JSON.parse(persisted.value).startsWith("enc:") && !persisted.value.includes(secret));
    await pair("PUT", { semanticCacheEmbeddingProvider: "other" }, 400);
    await pair(
      "PUT",
      {
        semanticCacheEmbeddingBaseUrl: origin + "/other",
        semanticCacheEmbeddingApiKey: "********",
      },
      400
    );
    await probe({ apiKey: "********" }, "/v1/embeddings", "bound");
    await probe({ apiKey: "********", baseUrl: origin + "/v1/" }, "/v1/embeddings", "bound");
    await probe({ apiKey: "********", baseUrl: origin + "/other" }, "/other/v1/embeddings");
    await pair("PUT", {
      semanticCacheEmbeddingApiKey: null,
      semanticCacheRedisUrl: "redis://localhost:6379",
      semanticCacheEmbeddingBaseUrl: origin + "/changed",
    });
    await pair("GET");
    await probe({ apiKey: "********" }, "/changed/v1/embeddings");
    console.log(
      count +
        " paired cache configuration and embedding cases, endpoint binding, encryption and redirect checks passed"
    );
  } finally {
    server.closeAllConnections();
    server.close();
  }
}
