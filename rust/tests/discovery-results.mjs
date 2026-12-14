import { comparedResponses } from "../../tests/integration/rust-evidence.mjs";
import assert from "node:assert/strict";
export async function checkFindings({ api, base, cookie, dbs }) {
  const root = "discovery/results";
  const list = await import("../../src/app/api/discovery/results/route.ts");
  const item = await import("../../src/app/api/discovery/results/[id]/route.ts");
  const headers = { cookie };
  let checks = 0;
  async function compare(suffix = "", method = "GET", expectedStatus = 200) {
    const path = root + suffix;
    const request = new Request(base + "/api/" + path, { method, headers });
    const ts = suffix.startsWith("/")
      ? await item[method](request, {
          params: Promise.resolve({ id: decodeURIComponent(suffix.slice(1)) }),
        })
      : await list.GET(request);
    const rs = await api(path, { method, headers });
    const actual = await rs.json();
    const expected = await ts.json();
    assert.equal(ts.status, expectedStatus, JSON.stringify(expected));
    assert.equal(rs.status, ts.status, JSON.stringify(actual));
    comparedResponses(ts, rs);
    for (const obj of [expected, actual]) {
      if (expectedStatus >= 400) {
        assert.match(obj.requestId, /^[0-9a-f-]{36}$/);
        delete obj.requestId;
      }
    }
    assert.deepEqual(actual, expected, method + " " + path);
    checks++;
    return actual;
  }
  assert.equal((await api(root)).status, 401);
  await compare();
  for (const db of dbs) {
    const insert = db.prepare(
      "INSERT INTO discovery_results(id,provider_id,method,endpoint,models,discovered_at) VALUES(?,?,'public_api',?,?,?)"
    );
    for (const [id, provider, models] of [
      [1, "a", null],
      [2, "b", "broken"],
      [3, "a", '["text",12,true,null,{},["a","b"]]'],
      [4, "a", "{}"],
      [5, "北 +", "[]"],
    ]) {
      insert.run(
        id,
        provider,
        "https://fixture.invalid/" + id,
        models,
        "2026-03-0" + (id < 3 ? 1 : 2)
      );
    }
    db.exec(
      "UPDATE discovery_results SET status='verified',verified_at='2026-04-01',auth_type='oauth',risk_level='low',feasibility=3,rate_limit='20/min',notes='local' WHERE id=3"
    );
  }
  try {
    for (const h of ["x-forwarded-for", "forwarded", "x-real-ip", "x-forwarded-host"]) {
      assert.equal(
        (await api(root + "/3", { method: "DELETE", headers: { cookie, [h]: "192.0.2.5" } }))
          .status,
        403
      );
    }
    assert.deepEqual(
      (await compare()).results.map((r) => r.id),
      [5, 4, 3, 2, 1]
    );
    for (const filter of ["a", "b", "", encodeURIComponent("北 +"), "absent", "a&providerId=b"])
      await compare("?providerId=" + filter);
    for (const id of ["1", "2", "3.0", "0x3", "0b11", "0o3", "%203%20", "3e0", "4", "5"])
      await compare("/" + id);
    for (const method of ["GET", "DELETE"]) {
      for (const id of ["0", "-2", "NaN", "x", "1.2", "Infinity"])
        await compare("/" + id, method, 400);
      await compare("/1234", method, 404);
    }
    await compare("/3", "DELETE");
    await compare("/3", "DELETE", 404);
    await compare("/3", "GET", 404);
    assert.deepEqual(
      (await compare("?providerId=a")).results.map((r) => r.id),
      [4, 1]
    );
    console.log(checks + " paired Discovery results, local-only access and deletion passed");
  } finally {
    for (const db of dbs) db.exec("DELETE FROM discovery_results WHERE id BETWEEN 1 AND 5");
  }
}
