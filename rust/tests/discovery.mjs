import assert from "node:assert/strict";
export async function checkDiscovery({ base, cookie, dbs }) {
  let n = 0;
  for (const name of ["agent", "agent-card"]) {
    const { GET } = await import("../../src/app/.well-known/" + name + ".json/route.ts");
    const ts = await GET({ nextUrl: new URL(base) });
    const native = await fetch(base + "/.well-known/" + name + ".json");
    assert.equal(native.status, 200);
    assert.equal(native.headers.get("cache-control"), ts.headers.get("cache-control"));
    assert.deepEqual(await native.json(), await ts.json());
    n++;
  }
  async function call(skill, query, metadata = {}, method = "message/send") {
    const response = await fetch(base + "/a2a", {
      method: "POST",
      headers: { cookie, "content-type": "application/json" },
      body: JSON.stringify({
        method,
        id: 21,
        jsonrpc: "2.0",
        params: { skill, message: { contextId: "a2a-local", parts: [{ text: query }] }, metadata },
      }),
    });
    const reply = await response.json();
    assert.equal(reply.id, 21);
    assert(!reply.error, JSON.stringify(reply.error));
    return reply.result;
  }
  const { executeListCapabilities } = await import("../../src/lib/a2a/skills/listCapabilities.ts");
  const { executeProviderDiscovery } =
    await import("../../src/lib/a2a/skills/providerDiscovery.ts");
  const catalog = await call("list-capabilities", "skills");
  const expected = await executeListCapabilities({});
  assert.deepEqual(catalog.artifacts, expected.artifacts);
  assert(
    Math.abs(Date.parse(catalog.metadata.generatedAt) - Date.parse(expected.metadata.generatedAt)) <
      5000
  );
  catalog.metadata.generatedAt = expected.metadata.generatedAt;
  assert.deepEqual(catalog.metadata, expected.metadata);
  n++;
  for (const db of dbs)
    db.exec(
      "INSERT INTO provider_connections(id,provider,auth_type,name,is_active,created_at,updated_at) VALUES('discovery-ref','openai','apikey','Fixture',1,datetime('now'),datetime('now'))"
    );
  try {
    for (const [query, metadata = {}] of [
      ["chat"],
      ["images"],
      ["video"],
      ["speech"],
      ["embeddings"],
      ["rerank"],
      ["web"],
      ["local"],
      ["unknown", { capability: "VISION" }],
      ["none", { capability: "absent" }],
    ]) {
      const ts = await executeProviderDiscovery({
        input: { messages: [{ content: query }], metadata },
      });
      const native = await call("provider-discovery", query, metadata);
      assert.deepEqual(native.artifacts, ts.artifacts);
      assert.deepEqual(native.metadata, ts.metadata);
      n++;
    }
  } finally {
    for (const db of dbs) db.exec("DELETE FROM provider_connections WHERE id='discovery-ref'");
  }
  const v1 = await call("list-capabilities", "skills", {}, "SendMessage");
  assert.equal(v1.task.status.state, "TASK_STATE_COMPLETED");
  assert.equal(v1.task.contextId, "a2a-local");
  assert.equal(v1.task.status.message.parts[0].text, expected.artifacts[0].content);
  assert.deepEqual(v1.task.artifacts, [v1.task.status.message]);
  assert.equal((await call("health-report", "status")).metadata.status, "healthy");
  const cost = await call("cost-analysis", "last week");
  assert.equal(cost.metadata.range, "7d");
  assert.equal(cost.metadata.totalRequests, 0);
  console.log(n + " A2A comparisons plus v1 task, health and cost checks passed");
}
