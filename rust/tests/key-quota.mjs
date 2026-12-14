import { comparedResponses } from "../../tests/integration/rust-evidence.mjs";
import assert from "node:assert/strict";
import { SignJWT } from "jose";
export async function checkKeyQuota({ api, base, cookie, dbs }) {
  const token = await new SignJWT({ authenticated: true })
    .setProtectedHeader({ alg: "HS256" })
    .setExpirationTime("1h")
    .sign(new TextEncoder().encode(process.env.JWT_SECRET));
  const route = await import("../../src/app/api/usage/key-quota/route.ts");
  const path = "usage/key-quota",
    id = "quota-test";
  let count = 0;
  async function pair(method, body, status = 200, query = "?apiKeyId=" + id) {
    const options = { method, body: typeof body === "string" ? body : JSON.stringify(body) };
    const ts = await route[method](
      new Request(base + "/api/" + path + query, {
        ...options,
        headers: { cookie: "auth_token=" + token, "content-type": "application/json" },
      })
    );
    const rs = await api(path + query, {
      ...options,
      headers: { cookie, "content-type": "application/json" },
    });
    const a = await ts.json(),
      b = await rs.json();
    assert.equal(ts.status, status, JSON.stringify(a));
    assert.equal(rs.status, status, JSON.stringify(b));
    comparedResponses(ts, rs);
    if (method === "GET" && status === 200) {
      assert.equal(Date.parse(b.windowResetAtIso) % 60000, 0);
      if (a.windowResetAtIso !== b.windowResetAtIso) return pair(method, body, status, query);
      for (const key of ["tpmUsed", "rpmUsed"]) {
        assert(Math.abs(a.counters[key] - b.counters[key]) < 0.1);
        b.counters[key] = a.counters[key];
      }
    }
    assert.deepEqual(b, a);
    count++;
    return a;
  }
  assert.equal((await api(path)).status, 401);
  await pair("GET", undefined, 400, "");
  await pair("DELETE", undefined, 400, "");
  await pair("GET");
  for (const body of [
    "{",
    null,
    {},
    { apiKeyId: 2, tpmLimit: "bad" },
    { apiKeyId: "  ", monthlyAmountUsd: -1, rpmLimit: -2 },
  ])
    await pair("POST", body, 400);
  await pair("POST", {
    apiKeyId: " " + id + " ",
    tpmLimit: "7",
    rpmLimit: 3,
    monthlyAmountUsd: 0.25,
  });
  await pair("POST", { apiKeyId: id, tpmLimit: true, monthlyAmountUsd: null });
  await pair("POST", { apiKeyId: id, tpmLimit: 0, ignored: true });
  await pair("POST", { apiKeyId: id, tpmLimit: 5, monthlyAmountUsd: 0.1 });
  const now = Date.now();
  try {
    for (const db of dbs) {
      for (const [type, n] of [
        ["tpm", 10],
        ["rpm", 1],
      ])
        for (const age of [0, 1, 4])
          db.prepare(
            "INSERT INTO api_key_quota_counters(api_key_id,dimension_key,bucket_index,consumed,updated_at) VALUES(?,?,?,?,?)"
          ).run(id, "key-quota:" + type, Math.floor(now / 60000) - age, n, now);
      for (const [success, date] of [
        [1, new Date(now).toISOString()],
        [0, new Date(now).toISOString()],
        [1, "2020-01-01T00:00:00Z"],
      ])
        db.prepare(
          "INSERT INTO request_cost_ledger(api_key_id,provider,model,timestamp,success,amount_usd) VALUES(?,'p','m',?,?,0.1)"
        ).run(id, date, success);
    }
    const state = await pair("GET");
    assert.equal(state.monthlyExceeded, true);
    assert.equal(state.rpmExceeded, false);
    assert.equal(state.tpmExceeded, true);
    assert.equal(state.counters.monthlyAmountUsd, 0.1);
    await pair("POST", { apiKeyId: id, tpmLimit: null, rpmLimit: 0 });
    await pair("GET");
    await pair("DELETE");
    assert.deepEqual((await pair("GET")).counters, {
      tpmUsed: 0,
      rpmUsed: 0,
      monthlyAmountUsd: 0.1,
    });
    await pair("DELETE");
    console.log(
      count + " paired key quota responses, sliding windows and retained monthly spend passed"
    );
  } finally {
    for (const db of dbs) db.prepare("DELETE FROM request_cost_ledger WHERE api_key_id=?").run(id);
  }
}
