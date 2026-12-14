import { comparedResponses } from "../../tests/integration/rust-evidence.mjs";
import assert from "node:assert/strict";

export async function checkTokenLimits({ api, base, cookie, dbs }) {
  const route = await import("../../src/app/api/usage/token-limits/route.ts");
  const key = "token-limits-fixture",
    path = "usage/token-limits";
  const ids = new Map();
  let count = 0;
  const mapped = (id) => ids.get(id) ?? id;
  const canonical = (limit, reference) => {
    const { id, createdAt, updatedAt, ...rest } = limit;
    assert.match(id, /^[0-9a-f-]{36}$/);
    for (const stamp of [createdAt, updatedAt])
      assert(Number.isFinite(Date.parse(stamp.replace(" ", "T") + "Z")));
    return { id: reference ? mapped(id) : id, ...rest };
  };
  async function pair(method, body, status = 200, query = "?apiKeyId=" + key) {
    const options = {
      method,
      headers: { "content-type": "application/json", cookie },
      body: typeof body === "string" ? body : JSON.stringify(body),
    };
    const ts = await route[method](new Request(base + "/api/" + path + query, options));
    if (body?.id) options.body = JSON.stringify({ ...body, id: mapped(body.id) });
    const rs = await api(
      path + query.replace(/^\?id=(.*)$/, (_, id) => "?id=" + mapped(id)),
      options
    );
    const a = await ts.json(),
      b = await rs.json();
    assert.equal(ts.status, status, JSON.stringify(a));
    assert.equal(rs.status, status, JSON.stringify(b));
    comparedResponses(ts, rs);
    if (a.limit) {
      if (!ids.has(a.limit.id)) ids.set(a.limit.id, b.limit.id);
      assert.deepEqual(canonical(b.limit, false), canonical(a.limit, true));
      assert.equal(a.success, b.success);
    } else if (a.limits) {
      assert.deepEqual(
        { ...b, limits: b.limits.map((l) => canonical(l, false)) },
        { ...a, limits: a.limits.map((l) => canonical(l, true)) }
      );
    } else assert.deepEqual(b, a);
    count++;
    return a;
  }
  const baseLimit = { apiKeyId: key, scopeType: "global", tokenLimit: 100 };
  const write = async (fields, status) =>
    (await pair("POST", { ...baseLimit, ...fields }, status)).limit;
  assert.equal((await api(path)).status, 401);
  await pair("GET", undefined, 400, "");
  await pair("DELETE", undefined, 400, "");
  await pair("DELETE", undefined, 404, "?id=missing");
  await pair("GET");
  for (const body of [
    "{",
    null,
    {},
    {
      apiKeyId: 4,
      scopeType: "one",
      scopeValue: 2,
      metric: "x",
      tokenLimit: false,
      resetInterval: "x",
      resetTime: "x",
      enabled: 4,
    },
  ])
    await pair("POST", body, 400);
  for (const tokenLimit of [0, -1, 1.2, "", "foo", true]) await write({ tokenLimit }, 400);
  await write({ apiKeyId: " ", scopeType: "provider", scopeValue: " ", resetTime: "1:00" }, 400);
  await write({ id: "missing" }, 404);
  try {
    const global = await write({ scopeValue: "ignored", tokenLimit: " 125 " });
    assert.equal((await write({ metric: "total", tokenLimit: 90 })).id, global.id);
    const input = await write({ metric: "input", tokenLimit: 0 });
    const output = await write({ metric: "output", tokenLimit: 4 });
    await write({ id: input.id, metric: "output" }, 409);
    await write({ id: output.id, apiKeyId: "other" }, 404);
    assert.equal((await write({ id: input.id })).metric, "input");
    await write({
      scopeType: "model",
      scopeValue: "  model-a ",
      resetInterval: "weekly",
      resetTime: "22:30",
    });
    await write({
      scopeType: "provider",
      scopeValue: "provider-b",
      resetInterval: "daily",
      resetTime: "99:99",
      enabled: false,
    });
    const daily = await write({ resetInterval: "daily" });
    const ts = new Date().toISOString();
    for (const db of dbs) {
      const insert = db.prepare(
        "INSERT INTO usage_history(api_key_id,provider,model,timestamp,tokens_input,tokens_output,tokens_reasoning,tokens_cache_read) VALUES(?,?,?,?,?,?,?,?)"
      );
      insert.run(key, "provider-a", "model-a", ts, 10, 6, 3, 4);
      insert.run(key, "provider-b", "model-b", ts, 13, 2, 8, 9);
      insert.run(key, "provider-a", "model-a", "2000-01-01T00:00:00.000Z", 30, 22, 0, 0);
    }
    const { limits } = await pair("GET");
    assert.deepEqual(
      limits.slice(0, 2).map((l) => l.tokensUsed),
      [16, 23]
    );
    const find = (id) => limits.find((l) => l.id === id);
    assert.equal(find(global.id).tokensUsed, 39);
    assert.equal(find(input.id).tokensUsed, 23);
    assert.equal(find(output.id).tokensUsed, 8);
    for (const [i, db] of dbs.entries()) {
      const id = i ? daily.id : mapped(daily.id);
      db.prepare(
        "INSERT INTO api_key_token_counters(limit_id,window_start,tokens_used) VALUES(?,?,?)"
      ).run(id, find(daily.id).windowStart, 80);
      db.prepare(
        "INSERT INTO api_key_token_limit_reset_logs(limit_id,window_start,prev_tokens) VALUES(?,?,?)"
      ).run(id, find(daily.id).windowStart, 23);
    }
    assert.equal((await pair("GET")).limits.find((l) => l.id === daily.id).tokensUsed, 80);
    await write({ id: daily.id, metric: "output", resetInterval: "daily" });
    assert.equal((await pair("GET")).limits.find((l) => l.id === daily.id).tokensUsed, 8);
    for (const id of ids.keys()) await pair("DELETE", undefined, 200, "?id=" + id);
    assert.deepEqual((await pair("GET")).limits, []);
    for (const [i, db] of dbs.entries())
      for (const table of ["api_key_token_counters", "api_key_token_limit_reset_logs"]) {
        assert.equal(
          db
            .prepare("SELECT COUNT(*) AS n FROM " + table + " WHERE limit_id=?")
            .get(i ? daily.id : mapped(daily.id)).n,
          0
        );
      }
  } finally {
    for (const db of dbs) db.prepare("DELETE FROM usage_history WHERE api_key_id=?").run(key);
  }
  console.log(count, "paired token limits, history and window responses passed");
}
