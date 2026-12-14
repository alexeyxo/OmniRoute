import { comparedResponses } from "../../tests/integration/rust-evidence.mjs";
import assert from "node:assert/strict";
export async function checkModelDiscovery({ api, base, cookie, dbs }) {
  const byProvider = await import("../../src/app/api/v1/providers/[provider]/models/route.ts");
  const byId = await import("../../src/app/api/v1/models/modelById.ts");
  const query = await import("../../src/app/api/v1/models/query/route.ts");
  const filters = await import("../../src/app/api/v1/models/catalogFilters.ts");
  const discovery = await import("../../src/app/api/v1/models/catalogDiscovery.ts");
  const headers = { cookie, "content-type": "application/json" };
  const id = "openai-compatible-chat-fixture";
  const services = [
    { id: "voice", subtype: "speech", type: "audio", available: true },
    { id: "off", available: false },
    { id: "chat" },
  ];
  const models = [
    { id: "chat", inputTokenLimit: 32768, outputTokenLimit: 2048, supportsVision: true },
    { id: "a/b" },
    { id: "secret", isHidden: true },
  ];
  const original = byProvider.unifiedModels.load;
  const root = "v1/models";
  const url = base + "/api/";
  let count = 0;
  async function compare(expected, rust) {
    const expectedData = await expected.json(),
      actual = await rust.json();
    function normalize(v) {
      if (v && typeof v === "object") {
        if ("created" in v) {
          assert(Math.abs(v.created - Date.now() / 1000) < 60);
          v.created = 0;
        }
        for (const value of Object.values(v)) normalize(value);
      }
    }
    normalize(expectedData);
    normalize(actual);
    assert.equal(rust.status, expected.status, JSON.stringify(actual).slice(0, 180));
    comparedResponses(expected, rust);
    assert.deepEqual(actual, expectedData);
    count++;
    return actual;
  }
  async function provider(name, suffix = "") {
    const path = "v1/providers/" + name + "/models" + suffix;
    return compare(
      await byProvider.GET(new Request(url + path, { headers }), {
        params: Promise.resolve({ provider: name }),
      }),
      await api(path, { headers })
    );
  }
  async function post(data) {
    const body = typeof data === "string" ? data : JSON.stringify(data),
      path = root + "/query";
    const opts = { method: "POST", headers, body };
    const request = new Request(url + path, opts);
    const parsed = filters.catalogQueryBodySchema.safeParse(data);
    let expected;
    if (!parsed.success) expected = await query.POST(request);
    else {
      const normalized = filters.normalizeCatalogQueryBody(parsed.data);
      expected = await discovery.queryCatalogResponse(
        request,
        normalized.filters,
        normalized.limit,
        byProvider.unifiedModels.load
      );
    }
    return compare(expected, await api(path, opts));
  }
  try {
    for (const db of dbs) {
      db.prepare(
        "INSERT INTO provider_nodes(id,type,name,prefix,base_url,created_at,updated_at) VALUES(?,'openai-compatible','Fixture','test-catalog','http://127.0.0.1:1/v1',datetime('now'),datetime('now'))"
      ).run(id);
      db.prepare(
        "INSERT INTO provider_connections(id,provider,auth_type,api_key,name,is_active,created_at,updated_at) VALUES('md-provider',?,'apikey','fixture-private','Example',1,datetime('now'),datetime('now'))"
      ).run(id);
      const write = db.prepare(
        "INSERT OR REPLACE INTO key_value(namespace,key,value) VALUES(?,?,?)"
      );
      write.run("customModels", id, JSON.stringify(models));
      write.run("serviceModels", "9router", JSON.stringify(services));
    }
    const cache = await import("../../src/lib/db/readCache.ts");
    cache.invalidateDbCache();
    await provider("9router");
    await provider("9router", "?subtype=speech");
    await provider("cliproxyapi");
    await provider(id);
    const realSingle = await import("../../src/app/api/v1/models/[...model]/route.ts");
    const { checkOverrides } = await import("./capability-overrides.mjs");
    await checkOverrides({ api, base, dbs, id, headers, realSingle, compare });
    for (const name of ["test-catalog/chat", "test-catalog/a/b", "claude/test-catalog/a/b"]) {
      const request = new Request(url + root + "/" + name, { headers });
      const response = await realSingle.GET(request, {
        params: Promise.resolve({ model: name.split("/") }),
      });
      assert.equal(response.status, 200);
      await compare(response, await api(root + "/" + name, { headers }));
    }
    const options = {
      method: "POST",
      headers,
      body: JSON.stringify({ owned_by: "test-catalog", kind: "chat" }),
    };
    await compare(
      await query.POST(new Request(url + root + "/query", options)),
      await api(root + "/query", options)
    );
    await provider("unknown-fixture");
    await provider("custom-compatible-chat-fixture");
    const list = await (await api(root, { headers })).json();
    assert.ok(
      list.data.some((m) => m.id === "test-catalog/a/b"),
      JSON.stringify(list).slice(0, 250)
    );
    assert.ok(!list.data.find((m) => m.id === "test-catalog/secret"));
    // Give both projections the same source rows. This isolates filtering and
    // paging from the differences in the full upstream provider registry.
    const load = async () => Response.json(list);
    byProvider.unifiedModels.load = load;
    const scoped = await provider(id);
    assert.deepEqual(scoped.data.map((m) => m.id).sort(), ["a/b", "b", "chat"]);
    for (const name of [
      "openai",
      "cx",
      "codex",
      "anthropic-compatible-cc-other",
      "openai-compatible-responses-other",
    ])
      await provider(name);
    for (const name of ["test-catalog/a/b", "Test-Catalog/CHAT", "missing", "query"]) {
      const req = new Request(url + root + "/" + name, { headers });
      await compare(
        await byId.handleGetModelById(req, name, load),
        await api(root + "/" + name, { headers })
      );
      const head = await api(root + "/" + name, { headers, method: "HEAD" });
      assert.equal(head.status, 200);
      assert.equal(await head.text(), "");
    }
    for (const body of [
      "{",
      null,
      [],
      { q: " " },
      { q: 3 },
      { extra: true },
      { capabilities: ["fake"] },
      { min_context: "1" },
      { limit: -1 },
      { kind: "abc" },
      { max_output: 1.2 },
      { exclude: [1] },
      { owned_by: "" },
      {},
      { q: "CHAT" },
      { capabilities: "vision,reasoning" },
      { kind: "chat", max_output: 0, limit: 2 },
      { owned_by: id, exclude: "test-catalog/chat" },
      { min_context: 8000, limit: 101 },
    ]) {
      await post(body);
    }
    for (const suffix of [
      "?q=chat",
      "?q=",
      "?q=B&limit=1",
      "?min_context=",
      "?kind=video",
      "?min_context=0&after=test-catalog%2Fa%2Fb",
      "?kind=chat&limit=2",
      "?capability=vision&capability=thinking",
      "?kind=invalid",
    ]) {
      const path = root + suffix;
      await compare(
        await discovery.getFilteredCatalogResponse(new Request(url + path, { headers }), load),
        await api(path, { headers })
      );
    }
    const issue = await api("keys", {
      method: "POST",
      headers,
      body: JSON.stringify({ name: "Catalog scope", allowedModels: ["test-catalog/chat"] }),
    });
    const { key, id: keyId } = await issue.json();
    const auth = { authorization: "Bearer " + key, "content-type": "application/json" };
    try {
      assert.equal((await api(root + "/test-catalog/a/b", { headers: auth })).status, 404);
      assert.equal((await api(root + "/test-catalog/chat", { headers: auth })).status, 200);
      const single = await (await api("v1/providers/" + id + "/models", { headers: auth })).json();
      assert.deepEqual(
        single.data.map((m) => m.id),
        ["chat"]
      );
      const shortlist = await (
        await api(root + "/query", { headers: auth, method: "POST", body: "{}" })
      ).json();
      assert.deepEqual(
        shortlist.data.map((m) => m.id),
        ["test-catalog/chat"]
      );
    } finally {
      await api("keys/" + keyId, { headers, method: "DELETE" });
    }
    console.log(count + " model catalog comparisons plus HEAD and key scoping passed");
  } finally {
    byProvider.unifiedModels.load = original;
    (await import("../../src/lib/db/readCache.ts")).invalidateDbCache();
    for (const db of dbs) {
      db.prepare("DELETE FROM provider_connections WHERE id='md-provider'").run();
      db.prepare("DELETE FROM provider_nodes WHERE id=?").run(id);
      db.prepare("DELETE FROM key_value WHERE namespace='customModels' AND key=?").run(id);
      db.prepare("DELETE FROM key_value WHERE namespace='serviceModels' AND key='9router'").run();
    }
  }
}
