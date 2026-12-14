import { comparedResponses } from "../../tests/integration/rust-evidence.mjs";
import assert from "node:assert/strict";
import { SignJWT } from "jose";

export async function checkUsageReceipts({ api, base, cookie, dbs }) {
  const token = await new SignJWT({ authenticated: true })
    .setProtectedHeader({ alg: "HS256" })
    .setExpirationTime("1h")
    .sign(new TextEncoder().encode(process.env.JWT_SECRET));
  let n = 0;
  const now = Date.now(),
    iso = (ms) => new Date(now + ms).toISOString();
  const evidence = JSON.stringify({
    input: { source: "estimated", method: "local" },
    output: { source: "reported" },
    cacheRead: { source: "unknown" },
    cacheCreation: { source: "reported" },
    private: "ignored",
  });
  async function pair(path, status = 200) {
    const route = await import("../../src/app/api/usage/" + path.split("?")[0] + "/route.ts");
    const ts = await route.GET(
      new Request(base + "/api/usage/" + path, { headers: { cookie: "auth_token=" + token } })
    );
    const rs = await api("usage/" + path, { headers: { cookie } });
    const a = await ts.json(),
      b = await rs.json();
    assert.equal(ts.status, status, JSON.stringify(a).slice(0, 120));
    assert.equal(rs.status, status, JSON.stringify(b).slice(0, 120));
    comparedResponses(ts, rs);
    for (const k of ["to", "since"])
      if (a[k]) {
        assert(Math.abs(Date.parse(a[k]) - Date.parse(b[k])) < 5000);
        delete a[k];
        delete b[k];
      }
    if (path.startsWith("local-summary") && status === 200)
      assert.equal(rs.headers.get("cache-control"), "no-store");
    assert.deepEqual(b, a, path);
    n++;
    return b;
  }
  for (const name of ["by-run", "local-summary", "cache-health"])
    assert.equal((await api("usage/" + name)).status, 401);
  for (const path of [
    "by-run",
    "by-run?run_id=%20%20",
    "by-run?run_id=" + "x".repeat(257),
    "local-summary",
    "local-summary?connectionId=x%2Fy",
    "local-summary?connectionId=" + "c".repeat(129),
    "cache-health?range=",
    "cache-health?range=4h",
    "cache-health?model=" + "x".repeat(201),
  ])
    await pair(path, 400);
  await pair("local-summary?connectionId=absent", 404);
  await pair("by-run?run_id=unknown");
  await pair("cache-health");
  try {
    for (const db of dbs) {
      for (const p of ["chatgpt", "openai"])
        db.prepare(
          "INSERT INTO provider_connections(id,provider,auth_type,is_active,created_at,updated_at) VALUES(?,?,'oauth',1,?,?)"
        ).run("rc-" + p, p, iso(-1000), iso(-1000));
      const usage = db.prepare(
        "INSERT INTO usage_history(provider,model,connection_id,timestamp,tokens_input,tokens_output) VALUES(?,'test-receipt',?,?,12,23)"
      );
      for (const day of [-31, -20, -1, 0, 2])
        usage.run("chatgpt", "rc-chatgpt", iso(day * 86400000 - 1000));
      usage.run("openai", "rc-chatgpt", iso(-1000));
      usage.run("chatgpt", "rc-openai", iso(-1000));
      const logs = db.prepare(
        "INSERT INTO call_logs(id,correlation_id,timestamp,provider,model,requested_model,session_tag,status,request_type,tokens_cache_read,tokens_cache_creation,tokens_cache_creation_5m,tokens_cache_creation_1h,cache_creation_tier_status,cache_write_cost_usd,cache_write_priced_tokens) VALUES(?,?,?,'p',?,?,?,?,?,?,?,?,?,?,?,?)"
      );
      const ledger = db.prepare(
        "INSERT INTO request_cost_ledger(request_id,api_key_id,timestamp,provider,model,tokens_input,tokens_output,amount_usd,usage_evidence) VALUES(?,'rc-key',?,'p','m',10,4,0.004,?)"
      );
      const counters = [
        [100, 50, 15, 35, "reported", 0.009, 50],
        [0, 42, 12, null, "partial", 0.005, 10],
        [37, 100, 100, 20, "inconsistent", 1, 100],
        [10, null, 2, null, null, null, null],
        [0, 0, null, null, null, null, null],
        [null, null, 12, 12, null, null, null],
        [1, 40000, null, null, "unknown", null, null],
        [null, null, null, null, "invalid", null, null],
        [1000, 45, 4, 7, null, null, null],
        [0, 21, null, null, "unknown", null, null],
        [100, 123, null, null, "unknown", null, null],
      ];
      for (const [i, fields] of counters.entries()) {
        const id = "rc-" + i,
          t = iso(i === 9 ? -172800000 : -1000 - i);
        logs.run(
          id,
          id,
          t,
          i < 6 ? "m" : "extra",
          i < 2 ? "alias" : null,
          i < 3 ? "lane/42" : "lane/421",
          i === 10 ? 500 : 200,
          i === 2 ? "upstream_http_attempt" : null,
          ...fields
        );
        if (i < 4) ledger.run(id, t, i === 0 ? evidence : null);
      }
    }
    const local = await pair("local-summary?connectionId=rc-chatgpt");
    assert.equal(local.requests, 3);
    assert.equal(local.tokens, 105);
    await pair("local-summary?connectionId=rc-openai", 404);
    const result = await pair("by-run?run_id=%20lane%2F42%20");
    assert.equal(result.rows.length, 2);
    assert.equal(result.rows[0].estimated, true);
    assert.equal(result.rows[1].usageEvidence, null);
    for (const tag of ["lane", "lane%2F421", "lane%2F%25", "lane%2F4_"])
      await pair("by-run?run_id=" + tag);
    for (const q of [
      "",
      "?model=m",
      "?model=alias",
      "?model=extra&range=1h",
      "?model=missing",
      "?range=24h",
      "?range=7d",
      "?range=30d",
    ])
      await pair("cache-health" + q);
    for (const db of dbs)
      db.prepare(
        "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM c WHERE n<5001) INSERT INTO call_logs(id,timestamp,model,status,tokens_cache_read) SELECT 'rc-bulk-'||n,?,'bulk',200,20 FROM c"
      ).run(iso(-2000));
    const capped = await pair("cache-health?model=bulk");
    assert.equal(capped.truncated, true);
    assert.equal(capped.totalCalls, 5000);
    console.log(n + " paired run costs, local connection usage and cache health responses passed");
  } finally {
    for (const db of dbs)
      db.exec(
        "DELETE FROM request_cost_ledger WHERE api_key_id='rc-key';DELETE FROM call_logs WHERE id LIKE 'rc-%';DELETE FROM usage_history WHERE model='test-receipt';DELETE FROM provider_connections WHERE id LIKE 'rc-%';"
      );
    const { invalidateDbCache } = await import("../../src/lib/db/readCache.ts");
    invalidateDbCache("connections");
  }
}
