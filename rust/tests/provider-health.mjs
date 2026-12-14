import { comparedResponses } from "../../tests/integration/rust-evidence.mjs";
import assert from "node:assert/strict";
import { SignJWT } from "jose";

export async function checkProviderHealth({ api, cookie, base, dbs }) {
  const matrix = await import("../../src/app/api/providers/health-matrix/route.ts");
  const token = await new SignJWT({ authenticated: true })
    .setProtectedHeader({ alg: "HS256" })
    .setExpirationTime("1h")
    .sign(new TextEncoder().encode(process.env.JWT_SECRET));
  const root = "providers/health-matrix";
  const headers = { cookie, "content-type": "application/json" };
  const now = Date.now();
  const iso = (delta) => new Date(now + delta).toISOString();
  let count = 0;
  const durations = new Set([
    "cooldownRemainingMs",
    "remainingMs",
    "lockoutRemainingMs",
    "retryAfterMs",
  ]);
  function compare(a, b, key = "") {
    if (key === "checkedAt" || key === "cutoff" || key === "timestamp") {
      assert(Math.abs(Date.parse(a) - Date.parse(b)) < 5000, key);
    } else if (durations.has(key) && typeof a === "number" && a > 0) {
      assert(b > 0 && Math.abs(a - b) < 5000, key);
    } else if (a && typeof a === "object") {
      assert(b && typeof b === "object", key + " missing native object");
      assert.deepEqual(Object.keys(b).sort(), Object.keys(a).sort(), key);
      for (const name in a) compare(a[name], b[name], name);
    } else assert.deepEqual(b, a, key);
  }
  async function pair(query = "", status = 200, route = matrix, path = root, body) {
    const url = path + query;
    const opts = {
      method: body === undefined ? "GET" : "POST",
      body: typeof body === "string" ? body : JSON.stringify(body),
    };
    const ts = await route[opts.method](
      new Request(base + "/api/" + url, {
        ...opts,
        headers: { ...headers, cookie: "auth_token=" + token },
      })
    );
    const rs = await api(url, { ...opts, headers });
    const a = await ts.json(),
      b = await rs.json();
    assert.equal(ts.status, status, "TS " + url);
    assert.equal(rs.status, status, "Rust " + url);
    comparedResponses(ts, rs);
    assert(!JSON.stringify(b).includes("secret-marker"));
    try {
      compare(a, b);
    } catch (e) {
      console.error("Health mismatch", url);
      throw e;
    }
    count++;
    return [a, b];
  }
  assert.equal((await api(root)).status, 401);
  for (const q of [
    "?range=23h",
    "?provider=%20",
    "?includeIdleModels=yes",
    "?includeHealthy=False",
  ])
    await pair(q, 400);
  const accounts = [
    ["h-a", "openai", "alice@example.org", 1, "active", null, null, "gpt-4o"],
    ["h-b", "openai", "Backoff", 1, "unavailable", iso(120000), "rate_limit", null],
    ["h-c", "anthropic", "Disabled", 0, "error", null, "expired", null],
    ["h-d", "ollama-local", "Offline", 0, "active", null, null, "idle"],
    ["h-e", "ollama-local", "Stale", 1, "error", iso(-60000), "transient", null],
    ["h-f", "gemini", "Ready", 1, "active", null, null, null],
  ];
  const logs = [
    ["openai", "h-a", "m", 200, 50, -5000, null],
    ["openai", "h-a", "m", 502, 91, -4000, null],
    ["openai", "h-a", "m", 200, 45, -3000, null],
    ["openai", "h-a", "m", 500, 90, -1000, "upstream_http_attempt"],
    ["openai", "h-b", "m", 429, 124, -2000, null],
    ["openai", null, "unknown", 200, 111, -9000000, null],
    ["ollama", "h-e", "local", 301, 22, -2300, null],
    ["historic", "deleted", "stale", 504, 500, -3 * 86400000, null],
    ["-", null, "skipped", 500, 300, -1500, null],
  ];
  for (const db of dbs) {
    const insert = db.prepare(
      "INSERT INTO provider_connections(id,provider,name,is_active,test_status,rate_limited_until,last_error_type,default_model,auth_type,api_key,created_at,updated_at,priority) VALUES(?,?,?,?,?,?,?,?,'apikey','secret-marker',?,?,?)"
    );
    accounts.forEach((row, i) => insert.run(...row, iso(-50000), iso(-45000), i + 1));
    const log = db.prepare(
      "INSERT INTO call_logs(id,provider,connection_id,model,status,duration,timestamp,request_type) VALUES(?,?,?,?,?,?,?,?)"
    );
    logs.forEach(([p, c, m, status, ms, t, type], i) =>
      log.run("health-" + i, p, c, m, status, ms, iso(t), type)
    );
    db.prepare(
      "INSERT OR REPLACE INTO key_value(namespace,key,value) VALUES('syncedAvailableModels',?,?)"
    ).run(
      "openai:h-a",
      JSON.stringify([
        { id: "m", name: "Active" },
        { id: "sleeping", name: "Idle" },
        { name: "fallback-name" },
        { model: "fallback-model" },
        { id: "hidden", virtualModel: "antigravity-client-effort" },
        "ignore-me",
        null,
      ])
    );
    for (const [provider, connection] of [
      ["openai", "h-b"],
      ["anthropic", "h-c"],
      ["ollama-local", "h-d"],
      ["ollama-local", "h-e"],
    ]) {
      db.prepare(
        "INSERT OR REPLACE INTO key_value(namespace,key,value) VALUES('syncedAvailableModels',?,?)"
      ).run(provider + ":" + connection, JSON.stringify([{ id: "z" }, { id: "a" }, { id: "z" }]));
    }
  }
  try {
    const [, first] = await pair();
    for (const db of dbs) {
      db.prepare(
        "INSERT INTO call_logs(id,provider,connection_id,model,status,duration,timestamp) VALUES('health-new','openai','h-a','added',200,20,?)"
      ).run(iso(-500));
    }
    const [, cached] = await pair("?provider=openai&includeIdleModels=1");
    assert.equal(first.cutoff, cached.cutoff);
    assert(!JSON.stringify(cached).includes('"added"'));
    const [, fresh] = await pair("?provider=openai&range=1h");
    assert(JSON.stringify(fresh).includes('"added"'));
    for (const query of [
      "?includeHealthy=0",
      "?includeIdleModels=true",
      "?range=1h",
      "?range=7d",
      "?range=30d&includeIdleModels=1",
      "?provider=openai",
      "?provider=ollama",
      "?provider=missing",
      "?provider=gemini&includeHealthy=false",
    ])
      await pair(query);
    console.log(
      count +
        " paired provider health matrices across four ranges, aliases, synthetic accounts and idle models passed"
    );
    const modelRoute = await import("../../src/app/api/monitoring/model-health/route.ts");
    const modelPath = "monitoring/model-health";
    assert.equal((await api(modelPath)).status, 401);
    const prior = count;
    for (const q of [
      "",
      "?unhealthy=1",
      "?state=HEALTHY",
      "?state=AUTH_FAILED",
      "?state=CONNECTION_BLOCKED",
      "?state=RATE_LIMITED",
      "?state=invalid",
      "?state=UNKNOWN",
      "?provider=openai&state=RATE_LIMITED",
      "?provider=gemini&state=AUTH_FAILED",
      "?provider=missing",
    ])
      await pair(q, 200, modelRoute, modelPath);
    console.log(count - prior + " paired model health reports and filters passed");
    const report = await import("../../src/app/api/providers/health-autopilot/route.ts");
    const actions = await import("../../src/app/api/providers/health-autopilot/actions/route.ts");
    const path = "providers/health-autopilot";
    const list = (q = "") => pair(q, 200, report, path);
    const post = (input, status = 200) => pair("", status, actions, path + "/actions", input);
    const matrixCount = count;
    const [summary] = await list();
    for (const q of [
      "?includeHealthy=true",
      "?provider=ollama",
      "?includeActions=0",
      "?provider=gemini&includeHealthy=1",
      "?provider=missing&includeHealthy=TRUE",
      "?provider=anthropic",
    ])
      await list(q);
    const all = summary.providers.flatMap((p) => p.issues.flatMap((i) => i.actions));
    assert.equal(all.length, 4);
    for (const action of all) {
      await post(action, 400);
      await post({ ...action, dryRun: true });
      await post({ ...action, confirm: true, preconditionsHash: "wrong-hash" }, 409);
    }
    for (const bad of [
      "{",
      {},
      null,
      { type: "x", target: { provider: "" }, preconditionsHash: "x" },
    ])
      await post(bad, 400);
    const find = (type) => all.find((a) => a.type === type);
    const clear = find("clear_connection_cooldown");
    await post({ ...clear, confirm: true, target: { ...clear.target, connectionId: "h-c" } }, 404);
    await post({ ...clear, confirm: true });
    await post({ ...clear, confirm: true }, 404);
    for (const type of ["clear_stale_connection_error", "reactivate_connection"]) {
      await post({ ...find(type), confirm: true });
      await post({ ...find(type), confirm: true }, 404);
    }
    for (const d of dbs) {
      assert.equal(
        d.prepare("SELECT is_active FROM provider_connections WHERE id='h-d'").get().is_active,
        1
      );
      for (const id of ["h-b", "h-e"]) {
        const row = d
          .prepare(
            "SELECT rate_limited_until,last_error_type,test_status FROM provider_connections WHERE id=?"
          )
          .get(id);
        assert.equal(row.test_status, "active");
        assert.equal(row.rate_limited_until, null);
        assert.equal(row.last_error_type, null);
      }
    }
    await list("?includeHealthy=1");
    // Clearing the cooldown changes live state even while call history is cached.
    const [, updated] = await pair("?provider=openai");
    assert.equal(updated.providers[0].connections.cooldown, 0);
    for (const d of dbs)
      d.prepare(
        "UPDATE provider_connections SET rate_limited_until=?,test_status='unavailable',updated_at=? WHERE id='h-b'"
      ).run(iso(120000), iso(-500));
    const { invalidateDbCache } = await import("../../src/lib/db/readCache.ts");
    invalidateDbCache("connections");
    const [next] = await list("?provider=openai");
    const disable = next.providers[0].issues
      .flatMap((i) => i.actions)
      .find((a) => a.type === "deactivate_connection");
    assert(disable);
    await post({ ...disable, confirm: true });
    for (const d of dbs)
      assert.equal(
        d.prepare("SELECT is_active FROM provider_connections WHERE id='h-b'").get().is_active,
        0
      );
    console.log(
      count - matrixCount - 1 + " paired provider health recommendations and actions passed"
    );
    const db = dbs[0];
    db.prepare(
      "INSERT INTO domain_circuit_breakers(name,state,failure_count,last_failure_time) VALUES('openai','OPEN',4,?)"
    ).run(Date.now());
    const nativeActions = async () => {
      const r = await api(path + "?provider=openai", { headers });
      assert.equal(r.status, 200);
      return (await r.json()).providers.flatMap((p) => p.issues.flatMap((i) => i.actions));
    };
    const submit = (action) =>
      api(path + "/actions", {
        headers,
        method: "POST",
        body: JSON.stringify({ ...action, confirm: true }),
      });
    const reset = (await nativeActions()).find((a) => a.type === "clear_provider_breaker");
    assert(reset);
    const race = await Promise.all([submit(reset), submit(reset)]);
    assert.deepEqual(race.map((r) => r.status).sort(), [200, 404]);
    assert.equal(
      db.prepare("SELECT state FROM domain_circuit_breakers WHERE name='openai'").get(),
      undefined
    );
    db.prepare(
      "INSERT INTO key_value(namespace,key,value) VALUES('feature_flags','CREDENTIAL_HEALTH_RETEST_AUTO_DISABLED','true')"
    ).run();
    db.prepare(
      "UPDATE provider_connections SET is_active=1,provider_specific_data=? WHERE id='h-b'"
    ).run(JSON.stringify({ other: 1, autoDisabledAt: iso(-10000) }));
    const toggle = async (type) => {
      const action = (await nativeActions()).find((a) => a.type === type);
      assert(action, type);
      assert.equal((await submit(action)).status, 200);
      return JSON.parse(
        db.prepare("SELECT provider_specific_data FROM provider_connections WHERE id='h-b'").get()
          .provider_specific_data
      );
    };
    const marked = await toggle("deactivate_connection");
    assert(marked.operatorDisabledAt);
    assert.equal(marked.autoDisabledAt, undefined);
    assert.deepEqual(await toggle("reactivate_connection"), { other: 1 });
    console.log("Native provider breaker concurrent reset and operator disable markers passed");
  } finally {
    dbs[0]
      .prepare(
        "DELETE FROM key_value WHERE namespace='feature_flags' AND key='CREDENTIAL_HEALTH_RETEST_AUTO_DISABLED'"
      )
      .run();
    for (const db of dbs) {
      db.prepare("DELETE FROM call_logs WHERE id LIKE 'health-%'").run();
      db.prepare("DELETE FROM provider_connections WHERE id LIKE 'h-%'").run();
      db.prepare(
        "DELETE FROM key_value WHERE namespace='syncedAvailableModels' AND key LIKE '%:h-%'"
      ).run();
    }
  }
}
