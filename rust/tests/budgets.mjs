import { comparedResponses } from "../../tests/integration/rust-evidence.mjs";
import assert from "node:assert/strict";

export async function checkBudgets({ base, cookie, api, dbs }) {
  const single = await import("../../src/app/api/usage/budget/route.ts");
  const bulk = await import("../../src/app/api/usage/budget/bulk/route.ts");
  const path = "usage/budget";
  const id = "test-budget";
  const query = "?apiKeyId=" + id;
  let compared = 0;
  function normalize(value) {
    return JSON.parse(
      JSON.stringify(value, (key, n) => {
        if (key !== "warningEmittedAt" || n === null) return n;
        assert.ok(Number.isSafeInteger(n) && Math.abs(Date.now() - n) < 60000);
        return "recent";
      })
    );
  }
  async function check(suffix = query, body, status = 200) {
    const route = suffix === "/bulk" ? bulk : single;
    const method = body === undefined ? "GET" : "POST";
    const options = {
      method,
      headers: { cookie, "content-type": "application/json" },
      body: typeof body === "string" ? body : JSON.stringify(body),
    };
    const ts = await route[method](new Request(base + "/api/" + path + suffix, options));
    const rs = await api(path + suffix, options);
    const expected = await ts.json(),
      actual = await rs.json();
    assert.equal(ts.status, status, JSON.stringify(expected));
    assert.equal(rs.status, status, JSON.stringify(actual));
    comparedResponses(ts, rs);
    assert.deepEqual(normalize(actual), normalize(expected));
    assert.ok(!JSON.stringify(actual).includes("fixture-private"));
    compared++;
    return actual;
  }
  for (const suffix of [query, "/bulk"]) assert.equal((await api(path + suffix)).status, 401);
  for (const db of dbs)
    db.prepare(
      "INSERT INTO api_keys(id,name,key,created_at) VALUES(?,'Budget test','fixture-private',datetime('now'))"
    ).run(id);
  function spend(amount) {
    const time = Date.now();
    for (const db of dbs)
      db.prepare("INSERT INTO domain_cost_history(api_key_id,cost,timestamp) VALUES(?,?,?)").run(
        id,
        amount,
        time
      );
  }
  try {
    await check("", undefined, 400);
    for (const body of [
      "{",
      null,
      {},
      { apiKeyId: "  " },
      {
        apiKeyId: id,
        dailyLimitUsd: -1,
        weeklyLimitUsd: -1,
        monthlyLimitUsd: -1,
        warningThreshold: 2,
        resetInterval: "bad",
        resetTime: "7:30",
      },
      { apiKeyId: 1, dailyLimitUsd: "abc", warningThreshold: -1, resetTime: null },
    ])
      await check("", body, 400);
    await check();
    assert.ok((await check("/bulk")).budgets[id]);
    const config = {
      apiKeyId: id,
      dailyLimitUsd: "4",
      weeklyLimitUsd: 5,
      monthlyLimitUsd: 6,
      warningThreshold: 0.5,
      resetInterval: "weekly",
      resetTime: "07:30",
    };
    await check("", config);
    await check();
    spend(4);
    assert.equal((await check()).budgetCheck.allowed, true);
    await check("/bulk");
    spend(1);
    assert.equal((await check()).budgetCheck.reason.split(" ")[0], "Daily");
    spend(2);
    const blocked = (await check()).budgetCheck;
    assert.equal(blocked.allowed, false);
    assert.equal(blocked.blockedUntil, Math.max(...blocked.limits.map((l) => l.resetAt)));
    await check("/bulk");
    await check("", {
      apiKeyId: id,
      resetTime: "99:99",
      dailyLimitUsd: 10,
      resetInterval: "monthly",
    });
    await check();
    for (const db of dbs)
      db.prepare(
        "INSERT OR REPLACE INTO key_value(namespace,key,value) VALUES('budgetUnpricedUsage',?,?)"
      ).run(id, String(Date.now()));
    assert.equal((await check()).budgetCheck.allowed, false);
    await check("", { apiKeyId: id, weeklyLimitUsd: 10 });
    assert.equal((await check()).budgetCheck.allowed, true);
    for (const db of dbs)
      db.prepare(
        "UPDATE domain_budgets SET last_budget_reset_at=last_budget_reset_at-86400000 WHERE api_key_id=?"
      ).run(id);
    (await import("../../src/domain/costRules.ts")).clearBudgetCache();
    await check();
    const logs = dbs.map((db) =>
      db.prepare("SELECT * FROM domain_budget_reset_logs WHERE api_key_id=?").all(id)
    );
    assert.equal(logs[0].length, 1);
    assert.deepEqual(
      logs[0].map((row) => ({ ...row })),
      logs[1].map((row) => ({ ...row }))
    );
    console.log(compared + " paired budget responses and rollover records passed");
  } finally {
    for (const db of dbs) {
      for (const table of ["domain_cost_history", "domain_budget_reset_logs", "domain_budgets"])
        db.prepare("DELETE FROM " + table + " WHERE api_key_id=?").run(id);
      db.prepare("DELETE FROM api_keys WHERE id=?").run(id);
    }
  }
}

export async function checkBudgetAdmission({ base, api, headers, create, received }) {
  const { getDbInstance } = await import("../../src/lib/db/core.ts");
  const { setBudget, clearBudgetCache } = await import("../../src/domain/costRules.ts");
  const { rejectIfMeteredBudgetExceeded } =
    await import("../../src/lib/usage/meteredBudgetPolicy.ts");
  const db = getDbInstance();
  const { id, key } = await create("keys", { name: "Calendar budget" });
  const config = { weeklyLimitUsd: 0.5, monthlyLimitUsd: 10 };
  const send = async (content) =>
    fetch(base + "/v1/chat/completions", {
      method: "POST",
      headers: { authorization: "Bearer " + key, "content-type": "application/json" },
      body: JSON.stringify({ model: "rules/model", messages: [{ role: "user", content }] }),
    });
  try {
    await create("usage/budget", { apiKeyId: id, ...config });
    setBudget(id, config);
    const reply = await send("weekly-spend");
    assert.equal(reply.status, 200);
    await reply.text();
    const summary = await (await api("usage/budget?apiKeyId=" + id, { headers })).json();
    assert.equal(summary.budgetCheck.allowed, false);
    assert.equal(summary.budgetCheck.limits[0].usedUsd, 0.7);
    db.prepare("INSERT INTO domain_cost_history(api_key_id,cost,timestamp) VALUES(?,?,?)").run(
      id,
      0.7,
      Date.now()
    );
    assert.equal(rejectIfMeteredBudgetExceeded(id, "claude", "claude/test"), null);
    const expected = rejectIfMeteredBudgetExceeded(id, "rules", "rules/model");
    const before = received.length;
    const response = await send("weekly-denied");
    assert.equal(response.status, 429);
    assert.equal(response.status, expected.status);
    const actual = await response.json(),
      reference = await expected.json();
    assert.equal(response.headers.get("retry-after"), String(actual.error.retry_after));
    assert.ok(Math.abs(actual.error.retry_after - reference.error.retry_after) <= 1);
    actual.error.retry_after = reference.error.retry_after;
    assert.deepEqual(actual, reference);
    assert.equal(received.length, before);
    await create("usage/budget", { apiKeyId: id, weeklyLimitUsd: 2 });
    const allowed = await send("weekly-raised");
    assert.equal(allowed.status, 200);
    await allowed.text();
    assert.equal(received.length, before + 1);
    console.log("Paired metered budget 429, no upstream dispatch, and recovery passed");
  } finally {
    db.prepare("DELETE FROM domain_cost_history WHERE api_key_id=?").run(id);
    db.prepare("DELETE FROM domain_budgets WHERE api_key_id=?").run(id);
    clearBudgetCache();
  }
}
