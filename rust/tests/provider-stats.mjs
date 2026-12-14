import { comparedResponses } from "../../tests/integration/rust-evidence.mjs";
import assert from "node:assert/strict";

export async function checkProviderStats({ base, api, cookie, dbs }) {
  const stats = await import("../../src/app/api/provider-stats/route.ts");
  const settings = await import("../../src/app/api/settings/checkin/route.ts");
  const path = "settings/checkin";
  let compared = 0;
  async function check(body, status = 200) {
    const method = body === undefined ? "GET" : "PATCH";
    const options = {
      method,
      headers: { cookie, "content-type": "application/json" },
      body: JSON.stringify(body),
    };
    const left = await settings[method](new Request(base + "/api/" + path, options));
    const right = await api(path, options);
    assert.equal(left.status, status);
    assert.equal(right.status, status);
    comparedResponses(left, right);
    assert.deepEqual(await right.json(), await left.json());
    compared++;
  }
  assert.equal((await api(path)).status, 401);
  assert.equal((await api("provider-stats")).status, 401);
  await check();
  for (const body of [
    null,
    {},
    [],
    { provider: "fake", enabled: true },
    { provider: "qoder", enabled: 1 },
    { provider: "qoder", enabled: true, extra: 1 },
  ])
    await check(body, 400);
  for (const db of dbs) {
    db.exec(`INSERT INTO provider_nodes(id,type,name,prefix,created_at,updated_at) VALUES('ps-node','openai-compatible',' Local fixture ','ps',datetime('now'),datetime('now'));
   INSERT INTO provider_connections(id,provider,auth_type,name,is_active,created_at,updated_at) VALUES
   ('ps1','openai','apikey','Fixture',1,datetime('now'),datetime('now')),
   ('ps2','ps-node','apikey','Fixture',0,datetime('now'),datetime('now')),
   ('ps3','qoder','apikey','Fixture',1,datetime('now'),datetime('now')),
   ('ps4','qoder','apikey','Fixture',1,datetime('now'),datetime('now'));
   INSERT INTO daily_check_in_attempts(connection_id,provider,claim_day,outcome) VALUES
   ('ps3','qoder',date('now','+8 hours'),'pending'),
   ('ps4','qoder',date('now','+8 hours','-1 day'),'success');`);
    const insert = db.prepare(
      "INSERT INTO call_logs (id,provider,model,status,duration,tokens_in,tokens_out,timestamp,request_type) VALUES(?,?,?,?,?,3,4,?,?)"
    );
    for (const [i, [provider, model, status, days, type]] of [
      ["openai", "model1", 200, 0],
      ["openai", "model1", 503, 0],
      ["openai", "model2", 302, 3],
      ["openai", "model3", 404, 45],
      ["ps-node", "fixture", 200, 0],
      ["ps-node", null, 500, 20],
      ["ps-node", "fixture", 200, 0, "upstream_http_attempt"],
      ["removed", "ignored", 200, 0],
      ["openai", "outside", 200, 367],
    ].entries())
      insert.run(
        "ps-" + i,
        provider,
        model,
        status,
        10 + i,
        new Date(Date.now() - days * 86400000).toISOString(),
        type ?? null
      );
  }
  try {
    await check();
    for (const provider of ["qoder", "codebuddy-cn"])
      for (const enabled of [true, true, false]) await check({ provider, enabled });
    for (const query of [
      "",
      "?days=0",
      "?days=bad",
      "?days=-1",
      "?days=1.6",
      "?days=12",
      "?days=30",
      "?days=900",
      "?days=1&days=90",
    ]) {
      const suffix = "provider-stats" + query;
      const left = await stats.GET(new Request(base + "/api/" + suffix));
      const right = await api(suffix, { headers: { cookie } });
      assert.equal(left.status, 200);
      assert.equal(right.status, 200);
      comparedResponses(left, right);
      for (const header of ["cache-control", "x-analytics-cache"])
        assert.equal(right.headers.get(header), left.headers.get(header), header);
      const a = await left.json(),
        b = await right.json();
      assert(Math.abs(Date.parse(a.windowSince) - Date.parse(b.windowSince)) < 5000);
      b.windowSince = a.windowSince;
      assert.deepEqual(b, a, query);
      compared++;
    }
  } finally {
    for (const db of dbs)
      db.exec(
        "DELETE FROM daily_check_in_attempts WHERE connection_id IN ('ps3','ps4');DELETE FROM call_logs WHERE id LIKE 'ps-%';DELETE FROM provider_connections WHERE id IN ('ps1','ps2','ps3','ps4');DELETE FROM provider_nodes WHERE id='ps-node'"
      );
  }
  console.log(compared + " paired provider stats and daily check-in settings checks passed");
}
