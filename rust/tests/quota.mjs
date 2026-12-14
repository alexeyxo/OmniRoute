import { comparedResponses } from "../../tests/integration/rust-evidence.mjs";
import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
export async function checkQuota({ api, base, cookie, dbs }) {
  const ids = new Map();
  const key = randomUUID();
  let checks = 0;
  function mapped(s) {
    for (const [a, b] of ids) s = s.replaceAll(a, b);
    return s;
  }
  function normalize(a, b) {
    if (typeof a === "string") {
      if (/^\d{4}-\d\d-\d\d[T ]\d\d:/.test(a)) {
        assert(
          Math.abs(
            Date.parse(a.replace(" ", "T") + (a.includes(" ") ? "Z" : "")) -
              Date.parse(b.replace(" ", "T") + (b.includes(" ") ? "Z" : ""))
          ) < 30000
        );
        return b;
      }
      return mapped(a);
    }
    if (Array.isArray(a)) return a.map((v, i) => normalize(v, b?.[i]));
    if (a && typeof a === "object")
      return Object.fromEntries(Object.entries(a).map(([k, v]) => [k, normalize(v, b?.[k])]));
    return a;
  }
  async function both(method, path, body, status = 200) {
    const [section, id, sub] = path.split("?")[0].split("/");
    const folder =
      section +
      (id ? (section === "plans" ? "/[connectionId]" : "/[id]") : "") +
      (sub ? "/" + sub : "");
    const route = await import("../../src/app/api/quota/" + folder + "/route.ts");
    const opts = {
      headers: { cookie, "content-type": "application/json" },
      method,
      body: JSON.stringify(body),
    };
    const ts = await route[method](new Request(base + "/api/quota/" + path, opts), {
      params: Promise.resolve({ id, connectionId: id }),
    });
    const rust = await api("quota/" + mapped(path), {
      ...opts,
      body: opts.body && mapped(opts.body),
    });
    const [a, b] = await Promise.all(
      [ts, rust].map(async (res) => {
        const raw = await res.text();
        assert.equal(res.status, status, method + " " + path + " " + raw.slice(0, 250));
        return raw ? JSON.parse(raw) : null;
      })
    );
    if (method === "POST" && status === 201) {
      const left = (a.pool ?? a.group).id,
        right = (b.pool ?? b.group).id;
      assert.match(right, /^[0-9a-f-]{36}$/);
      ids.set(left, right);
    }
    if (sub === "schedules" && method === "PUT" && status === 200) {
      a.schedules.forEach((s, i) => {
        if (s.id.startsWith("sched-")) {
          assert.match(b.schedules[i].id, /^sched-[a-z0-9]+-[a-z0-9]{8}$/);
          ids.set(s.id, b.schedules[i].id);
        }
      });
    }
    if (a?.usage?.burnRate) {
      for (const k of ["tokensPerSecond", "timeToExhaustionMs"]) {
        const x = a.usage.burnRate[k],
          y = b.usage.burnRate[k];
        assert(Math.abs(x - y) <= Math.max(0.001, Math.abs(x) * 0.01), k);
        a.usage.burnRate[k] = y;
      }
    }
    if (a?.decision?.retryAfterSeconds) {
      assert(Math.abs(a.decision.retryAfterSeconds - b.decision.retryAfterSeconds) <= 1);
      a.decision.retryAfterSeconds = b.decision.retryAfterSeconds;
    }
    assert.deepEqual(b, normalize(a, b), method + " " + path);
    comparedResponses(ts, rust);
    checks++;
    return a;
  }
  for (const db of dbs) {
    db.prepare(
      "INSERT INTO api_keys(id,name,key,created_at) VALUES(?,'Quota key','test-quota-local',datetime('now'))"
    ).run(key);
    db.exec(
      "INSERT INTO provider_connections(id,provider,auth_type,name,is_active,created_at,updated_at) VALUES ('q-a','q-local','apikey','Local A',1,datetime('now'),datetime('now')),('q-b','q-local','apikey','Local B',1,datetime('now'),datetime('now')),('q-c','codex','apikey','Local C',1,datetime('now'),datetime('now'))"
    );
    db.prepare(
      "INSERT INTO key_value(namespace,key,value) VALUES ('customModels','q-local',?)"
    ).run(JSON.stringify([{ id: "demo-1", name: "Demo" }]));
  }
  assert.equal((await api("quota/plans")).status, 401);
  await both("GET", "groups");
  await both("POST", "groups", { name: "" }, 400);
  await both("DELETE", "groups/group-demo", undefined, 409);
  await both("PATCH", "groups/invalid", { name: "x" }, 404);
  const group = (await both("POST", "groups", { name: "Quota QA" }, 201)).group;
  const groupPath = "groups/" + group.id;
  await both("GET", "plans");
  await both("GET", "plans/q-c");
  await both("GET", "plans/nonexistent");
  await both("PUT", "plans/q-c", { dimensions: [] }, 400);
  await both(
    "PUT",
    "plans/q-c",
    { dimensions: [{ unit: "invalid", window: "hourly", limit: 0 }] },
    400
  );
  const dimensions = [
    { unit: "tokens", window: "hourly", limit: 1000, ignore: true },
    { unit: "requests", window: "daily", limit: 20 },
  ];
  await both("PUT", "plans/q-c", { dimensions });
  await both("PUT", "plans/q-a", { dimensions });
  await both("GET", "plans");
  await both("DELETE", "plans/q-c", undefined, 204);
  await both("GET", "plans/q-c");
  await both("GET", "pools");
  await both("GET", "pools/invalid", undefined, 404);
  await both("GET", "keys/invalid/models", undefined, 404);
  await both("GET", "keys/" + key + "/models");
  const allocations = [
    { apiKeyId: key, weight: 50, capUnit: "tokens", capValue: 400, policy: "hard" },
  ];
  const input = {
    name: "Shared",
    connectionId: "q-a",
    connectionIds: ["q-b", "q-a"],
    groupId: group.id,
    allocations,
  };
  await both("POST", "pools", { ...input, connectionId: "q-x" }, 400);
  await both("POST", "pools", { ...input, connectionIds: ["q-a", "q-c"] }, 500);
  await both("POST", "pools", { ...input, allocations: [{ weight: 150 }] }, 400);
  const pool = (await both("POST", "pools?ensure=true", input, 201)).pool;
  const path = "pools/" + pool.id;
  await both("POST", "pools?ensure=true", input);
  await both("POST", "pools?ensure=true", { ...input, borrowMode: "consent" });
  await both("GET", "pools?limit=1&offset=1");
  await both("GET", "pools");
  await both("DELETE", groupPath, undefined, 409);
  await both("PATCH", path, { memberBreakdown: true, exclusive: true, allocations });
  await both("GET", path);
  assert.deepEqual((await both("GET", "keys/" + key + "/models")).models, [
    "qtSd/quotaqa/q-local/demo-1",
  ]);
  await both("PATCH", groupPath, { name: "QA two" });
  await both("GET", "keys/" + key + "/models");
  const schedule = { id: "first", days: [6, 1, 1, 3], startMinute: 1380, endMinute: 60 };
  await both("GET", path + "/schedules");
  for (const bad of [
    { timezone: "Bad/Timezone" },
    { budgetUnit: "usd" },
    { days: [] },
    { startMinute: 1.5 },
  ]) {
    await both("PUT", path + "/schedules", { schedules: [{ ...schedule, ...bad }] }, 400);
  }
  await both("PUT", path + "/schedules", {
    schedules: [
      schedule,
      {
        ...schedule,
        id: undefined,
        timezone: "Europe/Moscow",
        mode: "block",
        label: "night",
        reserves: [{ window: "any", percent: 20 }],
        budgetUnit: "tokens",
        budgetValue: 1,
        priority: 2,
        enabled: false,
      },
    ],
  });
  await both("PUT", path + "/schedules", { schedules: [schedule, schedule] }, 500);
  await both("GET", path + "/schedules");
  await both("GET", path + "/usage");
  await both("PATCH", path, { connectionIds: ["q-a", "q-b"] });
  assert.equal((await both("GET", path + "/schedules")).schedules.length, 2);
  for (const [i, db] of dbs.entries()) {
    const id = i === 0 ? ids.get(pool.id) : pool.id;
    db.prepare(
      "INSERT INTO quota_consumption(api_key_id,dimension_key,bucket_index,consumed,updated_at) VALUES(?,?,?,100,42)"
    ).run(key, id + ":tokens:hourly", Math.floor(Date.now() / 3600000));
  }
  await both("GET", path + "/log?limit=1");
  const preview = "preview?apiKeyId=" + key + "&poolId=" + pool.id;
  await both("GET", "preview", undefined, 400);
  await both("GET", "preview?apiKeyId=bad&poolId=bad", undefined, 404);
  await both("GET", preview + "&estimatedTokens=-1", undefined, 400);
  await both("GET", path + "/usage");
  await both("PUT", path + "/schedules", {
    schedules: [
      { ...schedule, startMinute: 0, endMinute: 1440, days: [0, 1, 2, 3, 4, 5, 6], mode: "block" },
    ],
  });
  assert.equal((await both("GET", preview)).decision.kind, "block");
  await both("PUT", path + "/schedules", { schedules: [] });
  await both("GET", preview + "&estimatedUsd=0.5&estimatedRequests=1");
  await both("PATCH", path, { allocations: [{ ...allocations[0], capValue: 99 }] });
  assert.equal((await both("GET", preview)).decision.kind, "block");
  await both("PATCH", path, { allocations: [{ ...allocations[0], weight: 1, policy: "soft" }] });
  assert.equal((await both("GET", preview)).decision.deprioritize, true);
  await both("PATCH", path, { allocations: [{ ...allocations[0], weight: 1 }] });
  assert.equal((await both("GET", preview)).decision.kind, "block");
  await both("PUT", "plans/q-a", {
    dimensions: [{ unit: "percent", window: "weekly", limit: 100 }],
  });
  await both("GET", path + "/usage");
  await both("PUT", "plans/q-a", { dimensions });
  await both("PATCH", path, { connectionIds: ["q-a"] });
  assert.equal((await both("GET", path + "/schedules")).schedules.length, 0);
  await both("DELETE", path, undefined, 204);
  await both("GET", "keys/" + key + "/models");
  await both("DELETE", path, undefined, 404);
  await both("DELETE", groupPath, undefined, 204);
  await both("DELETE", groupPath, undefined, 404);
  await both("DELETE", "plans/q-a", undefined, 204);
  const audit = await (
    await api("compliance/audit-log?action=quota.pool.updated", { headers: { cookie } })
  ).json();
  assert(
    audit.some((row) => row.metadata.memberBreakdown === true && row.target === ids.get(pool.id))
  );
  for (const db of dbs) {
    assert.deepEqual(
      db.prepare("SELECT name FROM combos WHERE name LIKE 'qtSd/%/q-local/%'").all(),
      []
    );
    db.prepare("DELETE FROM quota_consumption WHERE api_key_id=?").run(key);
    db.prepare("DELETE FROM api_keys WHERE id=?").run(key);
    db.exec(
      "DELETE FROM provider_connections WHERE id IN ('q-a','q-b','q-c'); DELETE FROM key_value WHERE namespace='customModels' AND key='q-local'"
    );
  }
  console.log(checks + " paired quota requests");
}

export async function checkQuotaAdmission({ api, base, headers, create, received, connectionId }) {
  const { id: apiKeyId, key } = await create("keys", { name: "Quota admissions" });
  const { pool } = await create("quota/pools", {
    connectionId,
    name: "Quota admissions",
    allocations: [{ apiKeyId, weight: 100, policy: "hard" }],
  });
  const plan = "quota/plans/" + connectionId;
  const put = async (limit) => {
    const result = await api(plan, {
      headers,
      method: "PUT",
      body: JSON.stringify({
        dimensions: [
          { unit: "requests", window: "daily", limit },
          { unit: "tokens", window: "5h", limit: 100 },
        ],
      }),
    });
    assert.equal(result.status, 200);
  };
  const send = async () =>
    fetch(base + "/v1/chat/completions", {
      method: "POST",
      headers: { authorization: "Bearer " + key, "content-type": "application/json" },
      body: JSON.stringify({
        model: "rules/model",
        messages: [{ role: "user", content: "check-quota" }],
      }),
    });
  try {
    await put(1);
    const before = received.length;
    const first = await send();
    assert.equal(first.status, 200);
    await first.text();
    const usage = await (await api("quota/pools/" + pool.id + "/usage", { headers })).json();
    assert.deepEqual(
      usage.usage.dimensions.map((d) => d.consumedTotal),
      [1, 7]
    );
    const second = await send();
    assert.equal(second.status, 429);
    assert(Number(second.headers.get("retry-after")) > 0);
    assert.equal(received.length, before + 1);
    await put(2);
    const allowed = await send();
    assert.equal(allowed.status, 200);
    await allowed.text();
    assert.equal(received.length, before + 2);
    console.log("Quota charging, 429 before dispatch and raised limit passed");
  } finally {
    for (const path of ["quota/pools/" + pool.id, plan]) {
      assert.equal((await api(path, { headers, method: "DELETE" })).status, 204);
    }
  }
}

export async function checkResetHistory({ base, api, cookie, dbs }) {
  const file = "settings/banked-reset-auto/history";
  const { GET } = await import("../../src/app/api/settings/banked-reset-auto/history/route.ts");
  const headers = { cookie };
  let checks = 0;
  async function compare(suffix = "", status = 200) {
    const ref = await GET(new Request(base + "/api/" + file + suffix, { headers }));
    const rs = await api(file + suffix, { headers });
    assert.equal(ref.status, status);
    assert.equal(rs.status, status);
    comparedResponses(ref, rs);
    const a = await ref.json();
    assert.deepEqual(await rs.json(), a);
    checks++;
    return a;
  }
  await compare();
  for (const limit of ["", 0, -1, 201, 2.5, "not-a-number"]) await compare("?limit=" + limit, 400);
  const now = Date.now();
  for (const db of dbs) {
    const insert = db.prepare(
      "INSERT INTO audit_log(id,timestamp,action,target,status,details) VALUES(?,?,?,?,?,?)"
    );
    for (const [i, status] of [
      "success",
      "failed",
      "dry-run",
      "unknown",
      "success",
      "failed",
    ].entries()) {
      insert.run(
        991000 + i,
        new Date(now - (i === 4 ? 90000000 : 1000)).toISOString(),
        i === 5 ? "other.bankedReset.redeem" : "bankedReset.redeem",
        i === 1 ? null : "local-reset",
        status,
        i === 2
          ? "malformed"
          : JSON.stringify({
              provider: "local",
              trigger: "manual",
              creditType: "daily",
              reason: 12,
              mode: "live",
              ignored: "private",
            })
      );
    }
  }
  try {
    const all = await compare();
    assert.equal(all.entries.length, 5);
    assert.deepEqual(all.counts24h, { success: 1, failed: 1, dryRun: 1 });
    for (const limit of ["1", "2", "3.0", "2e2"]) {
      const page = await compare("?limit=" + limit);
      assert.deepEqual(page.counts24h, all.counts24h);
    }
  } finally {
    for (const db of dbs) db.exec("DELETE FROM audit_log WHERE id BETWEEN 991000 AND 991005");
  }
  console.log(checks + " paired banked reset history responses passed");
}
