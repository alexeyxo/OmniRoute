import { comparedResponses } from "../../tests/integration/rust-evidence.mjs";
import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { join } from "node:path";

export async function checkCooldowns({ api, base, cookie, data, refDb }) {
  const handlers = await import("../../src/app/api/resilience/cooldowns/route.ts");
  const native = new DatabaseSync(join(data, "storage.sqlite"));
  const path = "resilience/cooldowns";
  let checks = 0;
  async function compare(q = "", body, status = 200) {
    const method = body === undefined ? "GET" : "POST";
    const options = {
      method,
      headers: { cookie, "Content-Type": "application/json" },
      body: typeof body === "string" ? body : JSON.stringify(body),
    };
    const start = Date.now();
    const ref = await handlers[method](new Request(base + "/api/" + path + q, options));
    const got = await api(path + q, options);
    assert.equal(ref.status, status, "TS " + method + q);
    assert.equal(got.status, status, "Rust " + method + q);
    comparedResponses(ref, got);
    const expected = await ref.json(),
      actual = await got.json();
    for (const result of [expected, actual]) {
      if (!result.connections) continue;
      const timestamp = Date.parse(result.generatedAt);
      assert(timestamp >= start && timestamp <= Date.now());
      delete result.generatedAt;
      for (const item of result.connections) {
        if (item.status === "cooling_down") {
          const until = Date.parse(item.rateLimitedUntil);
          assert(
            item.cooldownRemainingMs <= until - start &&
              item.cooldownRemainingMs >= until - Date.now()
          );
          item.cooldownRemainingMs = "running";
        }
        assert(!("lastError" in item));
      }
    }
    assert.deepEqual(actual, expected);
    checks++;
    return actual;
  }
  try {
    for (const db of [native, refDb]) {
      db.exec(`INSERT INTO provider_connections (id,provider,name,auth_type,priority,is_active,test_status,error_code,last_error,backoff_level,rate_limited_until,created_at,updated_at) VALUES
 ('limited','fixture','Waiting','apikey',7,1,'unavailable','429','temporary',3,'2099-01-01T00:00:00Z',datetime('now'),datetime('now')),
 ('banned','fixture','Banned','apikey',8,0,'banned','403','blocked',2,NULL,datetime('now'),datetime('now')),
 ('healthy','fixture','Ready','apikey',9,1,'active',NULL,NULL,0,NULL,datetime('now'),datetime('now')),
 ('expired','fixture','Expired','apikey',10,1,'expired',NULL,NULL,0,NULL,datetime('now'),datetime('now')),
 ('empty','fixture','Empty','apikey',11,1,'credits_exhausted',NULL,NULL,0,NULL,datetime('now'),datetime('now')),
 ('unavailable','fixture','Error','apikey',12,1,'unavailable',NULL,NULL,0,NULL,datetime('now'),datetime('now'))`);
    }
    const q = "?provider=fixture";
    const { connections } = await compare(q);
    assert.deepEqual(
      connections.map((c) => c.status),
      ["cooling_down", "terminal", "healthy", "terminal", "terminal", "unavailable"]
    );
    await compare("?provider=%20", undefined, 400);
    for (const body of [
      "{",
      {},
      null,
      { all: "true" },
      { all: true, foo: true },
      { connectionIds: [""] },
      { connectionIds: [] },
      { provider: " ", all: true },
    ])
      await compare("", body, 400);
    await compare("", { connectionIds: ["limited"], provider: "other" });
    await compare("", { connectionIds: [" limited ", "limited", "healthy", "missing", "banned"] });
    assert.equal((await compare(q)).connections[0].status, "healthy");
    const result = await compare("", { provider: "fixture", all: true });
    assert.deepEqual(result, {
      ok: true,
      cleared: 1,
      unchanged: 2,
      skippedTerminal: 3,
      lockoutsCleared: 0,
    });
    await compare(q);
    await compare("", { provider: "fixture", all: true });
    console.log(checks, "cooldown responses match TypeScript");
  } finally {
    native.close();
  }
}
