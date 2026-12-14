import { comparedResponses } from "../../tests/integration/rust-evidence.mjs";
import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { join } from "node:path";

export async function checkInbox({ base, api, cookie, data, refDb }) {
  const local = new DatabaseSync(join(data, "storage.sqlite"));
  let count = 0;
  const inbox = "models/new",
    ack = inbox + "/acknowledge";
  async function both(route, body, status = 200) {
    const handlers = await import("../../src/app/api/" + route + "/route.ts");
    const method = route === ack ? "POST" : "GET";
    const options = {
      method,
      headers: { cookie, "content-type": "application/json" },
      body: typeof body === "string" ? body : JSON.stringify(body),
    };
    const expected = await handlers[method](new Request(base + "/api/" + route, options));
    const actual = await api(route, options);
    const pair = [await expected.json(), await actual.json()];
    comparedResponses(expected, actual);
    for (const [i, res] of [expected, actual].entries()) {
      assert.equal(res.status, status, route + " " + JSON.stringify(pair[i]).slice(0, 115));
      if (status === 400) {
        assert.match(pair[i].requestId, /^[a-f0-9-]{36}$/);
        delete pair[i].requestId;
      }
    }
    assert.deepEqual(pair[1], pair[0]);
    count++;
    return pair[1];
  }
  try {
    for (const path of [inbox, ack, "free-models"])
      assert.equal((await api(path, { method: path === ack ? "POST" : "GET" })).status, 401);
    const { models } = await both("free-models");
    await both(inbox);
    for (const db of [local, refDb]) {
      const write = db.prepare(
        "INSERT INTO seen_models(provider,model_id,is_free,first_seen_at) VALUES(?,?,?,?)"
      );
      for (let i = 0; i < 501; i++)
        write.run(i % 2 ? "openai" : "gemini", "demo-" + i, i % 2, "2026-05-10T10:00:00.000Z");
    }
    const got = await both(inbox);
    assert.equal(got.totalUnseen, 501);
    assert.equal(got.groups.flatMap((g) => g.models).length, 500);
    for (const input of [
      "{",
      null,
      { extra: 5 },
      { all: 1 },
      { models: "all" },
      { models: [{}] },
      { models: [{ provider: "", modelId: 4 }] },
      { models: [null] },
    ])
      await both(ack, input, 400);
    await both(ack, { models: [] });
    const item = { provider: "openai", modelId: "demo-1" };
    assert.equal((await both(ack, { models: [item, item] })).acknowledged, 1);
    assert.equal((await both(ack, { models: [item] })).acknowledged, 0);
    assert.equal((await both(inbox)).totalUnseen, 500);
    assert.equal((await both(ack, { all: true, models: [] })).acknowledged, 500);
    await both(ack, "");
    assert.equal((await both(inbox)).totalUnseen, 0);
    console.log(
      count +
        " model inbox responses match TypeScript including " +
        models.length +
        " free model records"
    );
  } finally {
    local.close();
  }
}
