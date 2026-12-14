import { comparedResponses } from "../../tests/integration/rust-evidence.mjs";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
export async function checkAvailability({ api, base, cookie, dbs }) {
  const { registerQuotaFetchers } = await import("../../src/instrumentation-node.ts");
  await registerQuotaFetchers();
  const { getRegisteredQuotaFetchers } = await import("../../open-sse/services/quotaPreflight.ts");
  const { canEvaluateCachedCutoff } = await import("../../src/lib/usage/cachedQuotaConversion.ts");
  const spec = JSON.parse(readFileSync(new URL("../schema/quota-providers.json", import.meta.url)));
  assert.deepEqual(
    [...getRegisteredQuotaFetchers().keys()].filter((id) => !canEvaluateCachedCutoff(id)).sort(),
    spec.unavailable.toSorted()
  );
  const { invalidateDbCache } = await import("../../src/lib/db/readCache.ts");
  const headers = { cookie, "content-type": "application/json" };
  const windows = "providers/quota-windows",
    availability = "usage/availability";
  let checks = 0;
  async function compare(path) {
    const { GET } = await import("../../src/app/api/" + path + "/route.ts");
    invalidateDbCache();
    const want = await GET(new Request(base + "/api/" + path, { headers }));
    const actual = await api(path, { headers });
    assert.equal(actual.status, 200);
    const [a, b] = await Promise.all([want.json(), actual.json()]);
    if (path === availability) {
      assert.match(actual.headers.get("cache-control"), /no-store/);
      assert(Math.abs(Date.parse(a.generatedAt) - Date.parse(b.generatedAt)) < 5000);
      b.generatedAt = a.generatedAt;
    }
    assert.deepEqual(b, a);
    comparedResponses(want, actual);
    checks++;
    return b;
  }
  for (const path of [windows, availability]) {
    assert.equal((await api(path)).status, 401);
    await compare(path);
  }
  const fetchedAt = new Date(Date.now() - 30000).toISOString(),
    resetAt = new Date(Date.now() + 3600000).toISOString();
  const cache = (left) => ({
    session: { remainingPercentage: left, total: 100, used: 100 - left, resetAt },
  });
  const data = [
    ["q-empty", "q-local", null, {}],
    ["q-low", "q-local", cache(1), {}],
    ["q-codex", "codex", cache(1), {}],
    ["q-claude", "claude", cache(0), { blockExtraUsage: false }],
    ["q-router", "openrouter", cache(2), { quotaPreflightEnabled: true }],
    ["q-expired", "q-local", { weekly: { ...cache(0).session, resetAt: fetchedAt } }, {}],
    ["q-new", "q-local", cache(3), {}],
    ["q-spark", "codex", { ...cache(50), gpt_5_3_codex_spark_weekly: cache(90).session }, {}],
    [
      "q-off",
      "codex",
      cache(30),
      { quotaPreflightEnabled: false, limitPolicy: { enabled: false } },
    ],
  ];
  try {
    for (const db of dbs) {
      for (const [i, [id, provider, quotas, opts]] of data.entries()) {
        db.prepare(
          "INSERT INTO provider_connections(id,provider,auth_type,name,is_active,created_at,updated_at,priority,provider_specific_data) VALUES(?,?,'apikey',?,1,?,?,?,?)"
        ).run(id, provider, id, fetchedAt, fetchedAt, i + 1, JSON.stringify(opts));
        if (quotas)
          db.prepare(
            "INSERT INTO key_value(namespace,key,value) VALUES('providerLimitsCache',?,?)"
          ).run(id, JSON.stringify({ quotas, fetchedAt }));
      }
      db.prepare(
        "INSERT INTO quota_snapshots(provider,connection_id,window_key,remaining_percentage,is_exhausted,next_reset_at,created_at) VALUES('q-local','q-new','session',0,1,?,?)"
      ).run(resetAt, new Date(Date.parse(fetchedAt) + 1000).toISOString());
    }
    await compare(availability);
    for (const [patch, expected] of [
      [
        { session: 10, weekly: "3" },
        { session: 10, weekly: 3 },
      ],
      [{ weekly: null }, { session: 10 }],
      [{}, { session: 10 }],
      [null, null],
    ]) {
      const res = await api("providers/q-low", {
        headers,
        method: "PUT",
        body: JSON.stringify({ quotaWindowThresholds: patch }),
      });
      const actual = await res.json();
      assert.equal(res.status, 200, JSON.stringify(actual).slice(0, 180));
      assert.deepEqual(actual.connection.quotaWindowThresholds ?? null, expected);
      dbs[1]
        .prepare("UPDATE provider_connections SET quota_window_thresholds_json=? WHERE id='q-low'")
        .run(expected ? JSON.stringify(expected) : null);
      await compare(availability);
    }
    assert.equal(
      (
        await api("providers/q-low", {
          headers,
          method: "PUT",
          body: JSON.stringify({ quotaWindowThresholds: { session: 101 } }),
        })
      ).status,
      400
    );
    console.log(checks + " paired quota window and availability checks passed");
  } finally {
    for (const db of dbs) {
      for (const [id] of data) {
        db.prepare("DELETE FROM quota_snapshots WHERE connection_id=?").run(id);
        db.prepare("DELETE FROM key_value WHERE namespace='providerLimitsCache' AND key=?").run(id);
        db.prepare("DELETE FROM provider_connections WHERE id=?").run(id);
      }
    }
    invalidateDbCache();
  }
}
