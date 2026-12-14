import { comparedResponses } from "../../tests/integration/rust-evidence.mjs";
import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";

export async function checkTeams({ dbs, base, api, cookie }) {
  const apiKeyId = randomUUID();
  const ids = new Map();
  const list = await import("../../src/app/api/teams/route.ts");
  const detail = await import("../../src/app/api/teams/[id]/route.ts");
  const members = await import("../../src/app/api/teams/[id]/members/route.ts");
  const usage = await import("../../src/app/api/teams/[id]/usage/route.ts");
  let checks = 0;
  async function both(method, path, body, status = 200) {
    const [, id, kind] = path.split("?")[0].split("/");
    const handlers = !id ? list : kind === "usage" ? usage : kind === "members" ? members : detail;
    const options = {
      headers: { cookie, "content-type": "application/json" },
      method,
      body: JSON.stringify(body),
    };
    const ts = await handlers[method](new Request(base + "/api/" + path, options), {
      params: Promise.resolve({ id }),
    });
    const rust = await api(id ? path.replace(id, ids.get(id) ?? id) : path, {
      ...options,
      body: JSON.stringify(body, (_, v) => ids.get(v) ?? v),
    });
    const a = await ts.json(),
      b = await rust.json();
    comparedResponses(ts, rust);
    for (const [v, res] of [
      [a, ts],
      [b, rust],
    ])
      assert.equal(res.status, status, method + " " + path + " " + JSON.stringify(v).slice(0, 170));
    if ((a.team && method === "POST") || a.assignment) {
      const left = (a.team ?? a.assignment).id,
        right = (b.team ?? b.assignment).id;
      assert.match(right, /^[0-9a-f-]{36}$/);
      if (ids.has(left)) assert.equal(right, ids.get(left));
      ids.set(left, right);
    }
    function transform(v, w) {
      if (typeof v === "string") {
        if (ids.has(v)) return ids.get(v);
        if (/^\d{4}-\d\d-\d\dT/.test(v) && !kind?.startsWith("usage")) {
          assert(Math.abs(Date.parse(v) - Date.parse(w)) < 10000, v + " " + w);
          return w;
        }
        return v;
      }
      if (Array.isArray(v)) return v.map((item, i) => transform(item, w?.[i]));
      if (v && typeof v === "object")
        return Object.fromEntries(
          Object.entries(v).map(([k, value]) => [k, transform(value, w?.[k])])
        );
      return v;
    }
    assert.deepEqual(b, transform(a, b));
    checks++;
    return [a, b];
  }
  assert.equal((await api("teams")).status, 401);
  for (const db of dbs)
    db.prepare(
      "INSERT INTO api_keys(id,name,key,created_at) VALUES(?,'Team test','local-test-team',datetime('now'))"
    ).run(apiKeyId);
  try {
    await both("GET", "teams?includeKeyOptions=true");
    for (const v of [
      null,
      {},
      { name: " " },
      { name: "x", maxBudgetUsd: 4 },
      { name: "x", budgetDuration: "4d" },
    ])
      await both("POST", "teams", v, 400);
    await both("GET", "teams/missing", undefined, 404);
    const [a, b] = await both(
      "POST",
      "teams",
      { name: "  One ", description: " Main ", maxBudgetUsd: "5", budgetDuration: "7d" },
      201
    );
    const [second] = await both("POST", "teams", { name: "Two" }, 201);
    const t = "teams/" + a.team.id,
      other = "teams/" + second.team.id;
    assert.equal(Date.parse(b.team.budgetResetAt) - Date.parse(b.team.createdAt), 7 * 86400000);
    await both("POST", "teams", { name: "one" }, 409);
    await both("GET", t);
    await both("PATCH", t, { maxBudgetUsd: null }, 400);
    await both("PATCH", t, {}, 400);
    const [, edited] = await both("PATCH", t, { description: "updated", budgetDuration: "1d" });
    assert.equal(
      Date.parse(b.team.budgetResetAt) - Date.parse(edited.team.budgetResetAt),
      6 * 86400000
    );
    const [, raised] = await both("PATCH", t, { maxBudgetUsd: 8 });
    assert.equal(raised.team.budgetResetAt, edited.team.budgetResetAt);
    await both("PATCH", t, { maxBudgetUsd: null, budgetDuration: null });
    await both("PATCH", t, { maxBudgetUsd: 2, budgetDuration: "1d" });
    await both("PUT", t + "/members", { apiKeyId: "wrong" }, 400);
    await both("PUT", t + "/members", { apiKeyId: randomUUID() }, 404);
    await both("PUT", t + "/members", { apiKeyId, expectedTeamId: null });
    await both("PUT", t + "/members", { apiKeyId });
    await both("GET", t + "/members");
    await both("GET", "teams?includeKeyOptions=true");
    await both("GET", t + "/usage");
    await both("GET", t + "/usage?startDate=bad", undefined, 400);
    await both("GET", t + "/usage?startDate=2026-04-03&endDate=2026-03-02", undefined, 400);
    await both("PUT", other + "/members", { apiKeyId, expectedTeamId: null }, 409);
    for (const [i, db] of dbs.entries()) {
      const id = i ? a.team.id : b.team.id;
      const add = db.prepare(
        "INSERT INTO usage_history(api_key_id,api_key_name,billing_team_id,provider,model,success,tokens_input,tokens_output,provider_cost_usd,timestamp) VALUES(?,'Team test',?,'unlisted-team','unlisted',?,10,4,?,?)"
      );
      add.run(apiKeyId, id, 1, 2.5, new Date().toISOString());
      add.run(apiKeyId, id, 0, 5, new Date().toISOString());
    }
    const [, detailWithUsage] = await both("GET", t);
    assert.equal(detailWithUsage.budgetStatus.blockReason, "cap_exceeded");
    assert.equal(detailWithUsage.budgetStatus.accountedCostUsd, 2.5);
    const aTeamId = a.team.id;
    const { buildTeamUsageLimitPolicyRejection } =
      await import("../../src/lib/usage/teamUsageLimits.ts");
    for (const endpoint of ["/v1/chat/completions", "/v1/messages"]) {
      const req = new Request(base + endpoint, {
        method: "POST",
        headers: { "content-type": "application/json", authorization: "Bearer local-test-team" },
        body: JSON.stringify({ model: "demo", messages: [] }),
      });
      const expected = await buildTeamUsageLimitPolicyRejection(req, apiKeyId);
      const actual = await fetch(req);
      assert.equal(expected.status, 400);
      assert.equal(actual.status, 400);
      comparedResponses(expected, actual);
      const a = await expected.json(),
        b = await actual.json();
      const nativeReset = detailWithUsage.budgetStatus.resetAtIso;
      assert.ok(b.error.message.includes(nativeReset));
      const tsReset = dbs[1]
        .prepare("SELECT budget_reset_at as reset FROM teams WHERE id=?")
        .get(aTeamId).reset;
      a.error.message = a.error.message.replace(tsReset, nativeReset);
      assert.deepEqual(b, a);
    }
    const [, report] = await both("GET", t + "/usage");
    assert.equal(report.report.summary.accountedCostUsd, 7.5);
    await both("GET", t + "/usage?startDate=2020-01-01&endDate=2020-01-31");
    await both("PUT", other + "/members", { apiKeyId, expectedTeamId: a.team.id });
    await both("GET", t + "/usage");
    await both("GET", other + "/usage");
    await both("DELETE", t + "/members?apiKeyId=" + apiKeyId, undefined, 404);
    await both("DELETE", other + "/members?apiKeyId=" + apiKeyId);
    await both("PUT", other + "/members", { apiKeyId });
    await both("DELETE", other);
    await both("DELETE", other);
    await both("GET", other + "/members");
    await both("PUT", other + "/members", { apiKeyId }, 409);
    await both("PATCH", other, { name: "x" }, 409);
    await both("GET", "teams");
    await both("GET", "teams?includeArchived=true&includeKeyOptions=true");
    console.log(checks + " team responses match TypeScript, budget and immutable ownership passed");
  } finally {
    for (const db of dbs) {
      db.prepare("DELETE FROM usage_history WHERE api_key_id=?").run(apiKeyId);
      db.prepare("DELETE FROM api_key_billing_team_history WHERE api_key_id=?").run(apiKeyId);
      db.prepare("DELETE FROM api_keys WHERE id=?").run(apiKeyId);
      db.exec("DELETE FROM teams WHERE name IN ('One','Two')");
    }
  }
}

export async function teamAdmission({ api, base, headers, create, received }) {
  const change = async (path, body, method = "PUT") => {
    const r = await api(path, { method, headers, body: JSON.stringify(body) });
    assert.ok(r.ok, path + " " + r.status);
    return r.json();
  };
  await change("pricing", { rules: { model: { input: 100000, output: 100000 } } }, "PATCH");
  for (const noLog of [false, true]) {
    const { id, key } = await create("keys", { name: "Budget " + noLog, noLog });
    const { team } = await create("teams", {
      name: "Admission " + noLog,
      maxBudgetUsd: 0.5,
      budgetDuration: "1d",
    });
    const path = "teams/" + team.id;
    await change(path + "/members", { apiKeyId: id });
    async function ask(message) {
      const r = await fetch(base + "/v1/chat/completions", {
        method: "POST",
        headers: { "content-type": "application/json", authorization: "Bearer " + key },
        body: JSON.stringify({
          model: "rules/model",
          messages: [{ role: "user", content: message }],
        }),
      });
      await r.text();
      return r.status;
    }
    assert.equal(await ask("team-first-" + noLog), 200);
    const read = async () => (await (await api(path, { headers })).json()).budgetStatus;
    const budget = await read();
    assert.equal(budget.accountedCostUsd, 0.7);
    assert.equal(budget.blockReason, "cap_exceeded");
    const before = received.length;
    assert.equal(await ask("team-blocked-" + noLog), 400);
    assert.equal(received.length, before);
    const { report } = await (await api(path + "/usage", { headers })).json();
    assert.equal(report.byApiKey.length, noLog ? 0 : 1);
    assert.equal(report.summary.accountedCostUsd, 0.7);
    await change(path, { maxBudgetUsd: 1.5 }, "PATCH");
    assert.equal(await ask("team-raised-" + noLog), 200);
    assert.equal((await read()).accountedCostUsd, 1.4);
  }
  console.log("Team budget admission and private charge accounting passed");
}
