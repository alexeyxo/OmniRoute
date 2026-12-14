import { comparedResponses } from "../../tests/integration/rust-evidence.mjs";
import assert from "node:assert/strict";

export async function checkConnectionHealth({ api, base, cookie, dbs }) {
  const { GET } = await import("../../src/app/api/resilience/connections/route.ts");
  const { resetAllCircuitBreakers } = await import("../../src/shared/utils/circuitBreaker.ts");
  const path = "resilience/connections";
  assert.equal((await api(path)).status, 401);
  let compared = 0;
  async function compare(query = "", status = 200) {
    const url = path + query;
    const opts = { headers: { cookie } };
    const expected = await GET(new Request(base + "/api/" + url, opts));
    const actual = await api(url, opts);
    const [a, b] = await Promise.all([expected.json(), actual.json()]);
    assert.equal(expected.status, status);
    assert.equal(actual.status, status);
    comparedResponses(expected, actual);
    assert.ok(!JSON.stringify(b).includes("private-fixture"));
    if (status === 200) {
      for (const obj of [a, b]) {
        const w = obj.window;
        assert.equal(w.now, w.untilMs);
        assert(Math.abs(w.now - Date.now()) < 10000);
        obj.window = w.sinceMs ? w.now - w.sinceMs : 0;
        for (const row of obj.connections) {
          if (row.cooldownRemainingMs > 0) {
            const t = Number(row.rateLimitedUntil) || Date.parse(row.rateLimitedUntil);
            assert.equal(w.now + row.cooldownRemainingMs, t);
            row.cooldownRemainingMs = t;
          }
          if (row.breaker?.retryAfterMs > 0) row.breaker.retryAfterMs += w.now;
        }
        for (const breaker of obj.breakers) {
          if (breaker.retryAfterMs > 0) breaker.retryAfterMs += w.now;
          for (const transition of breaker.transitionHistory) {
            assert(Math.abs(transition.timestamp - w.now) < 15000);
            transition.timestamp = "recent";
          }
        }
      }
      for (const [i, row] of b.connections.entries()) {
        if (row.breaker?.retryAfterMs > 0) {
          assert.ok(
            Math.abs(row.breaker.retryAfterMs - a.connections[i].breaker.retryAfterMs) < 200
          );
          row.breaker.retryAfterMs = a.connections[i].breaker.retryAfterMs;
        }
      }
      for (const [i, breaker] of b.breakers.entries()) {
        if (breaker.retryAfterMs > 0) {
          assert.ok(Math.abs(breaker.retryAfterMs - a.breakers[i].retryAfterMs) < 200);
          breaker.retryAfterMs = a.breakers[i].retryAfterMs;
        }
      }
    }
    assert.deepEqual(b, a);
    compared++;
    return b;
  }
  for (const q of [
    "windowMs=-1",
    "windowMs=86400001",
    "windowMs=1.2",
    "windowMs=no",
    "provider=%20",
    "provider=" + "x".repeat(65),
  ])
    await compare("?" + q, 400);
  await compare("?provider=nonexistent");
  const now = Date.now(),
    time = (n) => new Date(now + n).toISOString();
  try {
    for (const db of dbs) {
      const insert =
        db.prepare(`INSERT INTO provider_connections(id,provider,name,auth_type,is_active,test_status,error_code,last_error_type,last_error_at,rate_limited_until,priority,api_key,last_error,access_token,provider_specific_data,created_at,updated_at)
      VALUES(?,?,'Example','apikey',?,?,?,?,?,?,?,'private-fixture','private-fixture','private-fixture','{"value":"private-fixture"}',datetime('now'),datetime('now'))`);
      for (const [i, [active, test, code, lastType, at, until]] of [
        [1, null, null, null, null, null],
        [1, " TEMPORARY ", "429", "quota", time(-2000), time(120000)],
        [1, " expired ", "bad_key", null, time(-3000), null],
        [1, "Banned", "403", null, time(-120000000), null],
        [1, "banned", "unclassified", null, time(-4000), null],
        [1, "credits_exhausted", "quota", "limit", time(-6000), String(now + 80000)],
        [0, "disabled", "404", null, null, null],
        [1, null, "503", "network", time(-12000), time(-1000)],
        [1, "expired", null, null, null, null],
        [1, null, null, null, null, null],
      ].entries()) {
        insert.run(
          "hc-" + i,
          i === 9 ? "hc-breaker" : "hc-demo",
          active,
          test,
          code,
          lastType,
          at,
          until,
          i
        );
      }
    }
    const data = await compare("?provider=hc-demo");
    assert.equal(data.meta.totalConnections, 9);
    assert.equal(data.meta.coolingDownCount, 2);
    for (const value of ["0", "%20", "1", "60000", "86400000"])
      await compare("?provider=%20hc-demo%20&windowMs=" + value);
    for (const db of dbs) {
      db.prepare(
        "INSERT INTO domain_circuit_breakers(name,state,failure_count,last_failure_time,options) VALUES('hc-breaker','OPEN',6,?,?)"
      ).run(Date.now(), JSON.stringify({ lastFailureKind: "transient" }));
    }
    const circuit = await compare("?provider=hc-breaker");
    assert.equal(circuit.meta.unhealthyBreakerCount, 1);
    assert.equal(circuit.connections[0].connectionStatus, "circuit_open");
    for (const db of dbs)
      db.exec(`WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n<1001)
      INSERT INTO provider_connections(id,provider,auth_type,priority,created_at,updated_at)
      SELECT 'hc-page-'||n,'hc-page','oauth',n,datetime('now'),datetime('now') FROM seq;`);
    const capped = await compare("?provider=hc-page");
    assert.equal(capped.connections.length, 1000);
    assert.equal(capped.meta.countsCapped, true);
    assert.equal(capped.meta.totalConnections, 1001);
    for (const db of dbs)
      db.prepare(
        "INSERT INTO domain_circuit_breakers(name,state,failure_count,last_failure_time) VALUES('hc-elapsed','OPEN',5,?)"
      ).run(now - 100000);
    for (let i = 0; i < 2; i++) {
      const report = await compare("?provider=hc-elapsed&windowMs=0");
      const breaker = report.breakers.find((b) => b.name === "hc-elapsed");
      assert.equal(breaker.state, "HALF_OPEN");
      assert.equal(breaker.transitionHistory.length, 1);
      assert.equal(breaker.transitionHistory[0].reason, "timeout-elapsed");
    }
    console.log(
      compared +
        " paired connection health checks including status freshness, breaker and 1000-row cap passed"
    );
  } finally {
    resetAllCircuitBreakers();
    for (const db of dbs)
      db.exec(
        "DELETE FROM provider_connections WHERE provider IN ('hc-demo','hc-breaker','hc-page');DELETE FROM domain_circuit_breakers WHERE name IN ('hc-breaker','hc-elapsed');"
      );
  }
}
