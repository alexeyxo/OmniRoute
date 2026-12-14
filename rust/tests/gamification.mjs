import { comparedResponses, paired } from "../../tests/integration/rust-evidence.mjs";
import assert from "node:assert/strict";
export async function checkGamification({ base, api, cookie, dbs }) {
  const headers = { cookie, "content-type": "application/json" };
  const ids = new Map();
  let checks = 0;
  let federationToken;
  const translate = (s) => {
    for (const [a, b] of ids) s = s?.replaceAll(a, b);
    return s;
  };
  async function both(path, status = 200, input, method = input === undefined ? "GET" : "POST") {
    const file = path.split("?")[0];
    const route = await import("../../src/app/api/gamification/" + file + "/route.ts");
    const opts = {
      method,
      headers: file.startsWith("federation/")
        ? federationToken
          ? { authorization: "Bearer " + federationToken }
          : {}
        : headers,
      body:
        input === undefined ? undefined : typeof input === "string" ? input : JSON.stringify(input),
    };
    const url = "gamification/" + path;
    const controller = new AbortController();
    const ts = await route[method](
      new Request(base + "/api/" + url, { ...opts, signal: controller.signal })
    );
    const rs = await api(translate(url), { ...opts, body: translate(opts.body) });
    try {
      for (const h of [
        "access-control-allow-methods",
        "access-control-allow-headers",
        "content-type",
      ])
        assert.equal(rs.headers.get(h), ts.headers.get(h), h + " " + path);
      // Rust's dashboard middleware applies a stricter cache policy than the isolated TS handler.
      if (status !== 204)
        assert.equal(
          rs.headers.get("cache-control"),
          file === "stream" ? "no-cache, no-store, no-transform" : "no-store"
        );
      const [a, b] = await Promise.all(
        [ts, rs].map(async (res) => {
          assert.equal(res.status, status, path + " " + res.status);
          if (status === 204) return null;
          if (file !== "stream") return res.json();
          const reader = res.body.getReader();
          try {
            const chunk = new TextDecoder().decode((await reader.read()).value);
            assert.match(chunk, /^data: .*\n\n$/);
            return JSON.parse(chunk.slice(6));
          } finally {
            controller.abort();
            await reader.cancel();
          }
        })
      );
      if (a?.server) {
        assert.match(b.server.id, /^[a-f0-9-]{36}$/);
        ids.set(a.server.id, b.server.id);
        a.server.id = b.server.id;
      }
      if (a?.code && a.token) {
        assert.match(b.code, /^[a-zA-Z0-9]{8}$/);
        assert.match(b.token, /^[a-zA-Z0-9_-]{43}$/);
        ids.set(a.code, b.code);
        a.code = b.code;
        a.token = b.token;
      }
      for (const field of ["servers", "invites"])
        for (const [i, row] of (a?.[field] ?? []).entries()) {
          const other = b[field][i];
          if (field === "invites") {
            assert.equal(other.code, ids.get(row.code));
            row.code = other.code;
            assert.match(other.id, /^[a-f0-9-]{36}$/);
            if (!ids.has(row.id)) ids.set(row.id, other.id);
          }
          row.id = ids.get(row.id);
          for (const k of ["createdAt", "revokedAt", "connectedAt"])
            if (row[k]) {
              assert(Math.abs(Date.parse(row[k]) - Date.parse(other[k])) < 5000);
              row[k] = other[k];
            }
        }
      if (a?.idempotencyKey) {
        assert.match(b.idempotencyKey, /^[a-f0-9-]{36}$/);
        ids.set(a.idempotencyKey, b.idempotencyKey);
      }
      for (const row of [a, ...(a?.history ?? [])])
        if (row?.idempotencyKey && ids.has(row.idempotencyKey))
          row.idempotencyKey = ids.get(row.idempotencyKey);
      for (const k of ["badges", "history"])
        for (const [i, row] of (a?.[k] ?? []).entries())
          if (row.createdAt) {
            const other = b[k][i]?.createdAt;
            assert(Math.abs(Date.parse(row.createdAt) - Date.parse(other)) < 5000);
            row.createdAt = other;
          }
      assert.deepEqual(b, a);
      comparedResponses(ts, rs);
      checks++;
      return b;
    } catch (e) {
      console.error("gamification", path, input);
      throw e;
    } finally {
      controller.abort();
    }
  }
  const paths = [
    "level",
    "leaderboard",
    "badges",
    "badges/earned",
    "anomalies",
    "rotate",
    "transfer",
    "invite",
    "invite/redeem",
    "servers",
    "federation/leaderboard",
    "federation/score",
  ];
  for (const p of paths) await both(p, 204, undefined, "OPTIONS");
  for (const p of [
    "level",
    "leaderboard",
    "badges/earned",
    "anomalies",
    "level?apiKeyId=unknown",
    "leaderboard?apiKeyId=missing",
  ])
    await both(p);
  for (const q of ["0", "-1", "200.5", "201", "foo", ""]) await both("leaderboard?limit=" + q, 400);
  const catalog = await both("badges");
  assert.equal(catalog.badges.length, 23);
  await both("badges?category=usage");
  await both("badges?category=unknown");
  await both("badges");
  for (const db of dbs) {
    db.exec(`
      INSERT INTO api_keys(id,name,key,created_at) VALUES('xp-a','Alice','xp-local',datetime('now'));
      INSERT INTO user_levels VALUES ('xp-a',282,2,'2026-01-02'),('xp-b',10000,9,'2026-01-03');
      INSERT INTO key_value(namespace,key,value) VALUES ('gamification:streaks','xp-a','{"currentStreak":5,"longestStreak":6}'),('gamification:streaks','xp-b','{"currentStreak":2,"longestStreak":9}');
      INSERT INTO user_badges VALUES ('xp-a','first-token','2026-01-02'),('xp-b','first-token','2026-01-01');
      INSERT INTO xp_audit_log(api_key_id,action,xp_earned) VALUES ('xp-a','request',1320),('xp-b','request',400),('xp-c','request',1000);
      INSERT INTO xp_audit_log(api_key_id,action,xp_earned,created_at) VALUES ('xp-d','request',1500,'2000-01-01');
      INSERT INTO leaderboard VALUES ('xp-a','global',4,'2026-01-02'),('xp-b','global',30,'2026-01-01'),('xp-c','global',2,'2026-01-01'),('xp-d','global',4,'2026-01-01'),('xp-a','monthly',5,'2026-01-01'),('xp-b','weekly',2,'2026-01-01');
      INSERT INTO token_ledger(from_api_key_id,to_api_key_id,amount,created_at) VALUES ('seed','xp-a',100,'2026-01-01');
    `);
  }
  for (const p of [
    "level",
    "level?apiKeyId=xp-a",
    "level?apiKeyId=xp-b",
    "anomalies",
    "badges/earned",
    "badges/earned?apiKeyId=xp-a",
    "leaderboard",
    "leaderboard?limit=2&apiKeyId=xp-a",
    "leaderboard?scope=monthly",
    "leaderboard?scope=unknown",
    "stream?scope=weekly",
    "stream?scope=unknown",
  ])
    await both(p);
  await both("rotate", 400, "{");
  await both("rotate", 400, { scope: "global" });
  for (const scope of ["weekly", "monthly"]) {
    await both("rotate", 200, { scope });
    await both("rotate", 200, { scope });
    await both("leaderboard?scope=" + scope);
    await both(
      "leaderboard?scope=" +
        (scope === "weekly"
          ? "week_" + new Date().toISOString().slice(0, 10)
          : "month_" + new Date().toISOString().slice(0, 7))
    );
  }
  await both("invite", 400);
  await both("notifications", 400);
  for (const p of ["servers", "invite", "invite/redeem"]) {
    await both(p, 400, {});
    await both(p, 400, "{");
    if (p !== "invite/redeem") await both(p, 400, undefined, "DELETE");
  }
  await both("invite", 400, { apiKeyId: "test", maxUses: 1.5 });
  await both("invite", 400, { apiKeyId: "test", maxUses: 0 });
  await both("invite/redeem", 400, { code: "bad", apiKeyId: "guest" });
  for (const withUrl of [false, true]) {
    const owner = "xp-owner-" + withUrl;
    const list = "invite?apiKeyId=" + owner;
    const { code } = await both("invite", 201, {
      apiKeyId: owner,
      ...(withUrl ? { serverUrl: "https://local.invalid", maxUses: 2 } : {}),
    });
    const { invites } = await both(list);
    const original = [...ids.entries()].find(([, r]) => r === code)[0];
    await both("invite/redeem", 400, { code: original, apiKeyId: owner });
    await both("invite/redeem", 200, { code: original, apiKeyId: "guest" });
    await both("invite/redeem", withUrl ? 200 : 400, { code: original, apiKeyId: "other" });
    const old = [...ids.entries()].find(([, r]) => r === invites[0].id)[0];
    await both("invite?id=" + old, 200, undefined, "DELETE");
    await both("invite/redeem", 400, { code: original, apiKeyId: "third" });
    await both(list);
  }
  await both("servers");
  const remote = { name: "Local", url: "https://server.invalid", apiKey: "local-example-token" };
  await both("servers", 400, { ...remote, url: "wrong" });
  await both("federation/leaderboard", 401);
  federationToken = remote.apiKey;
  await both("federation/leaderboard", 403);
  const { server } = await both("servers", 201, remote);
  await both("servers");
  await both("federation/leaderboard?limit=201", 400);
  await both("federation/leaderboard?limit=2");
  await both("federation/score", 400, {});
  await both("federation/score", 400, "{");
  for (const score of [2.5, 3])
    await both("federation/score", 200, { apiKeyId: "xp-remote", score, scope: "monthly" });
  await both("federation/leaderboard?scope=monthly");
  const id = [...ids.entries()].find(([, r]) => r === server.id)[0];
  await both("servers?id=" + id, 200, undefined, "DELETE");
  await both("servers");
  await both("federation/leaderboard", 403);
  await both("federation/score", 403, { apiKeyId: "xp-remote", score: 1 });
  for (const db of dbs) db.exec("DELETE FROM community_servers; DELETE FROM invite_tokens");
  const payment = { fromApiKeyId: "xp-a", toApiKeyId: "xp-b", amount: 65 };
  await both("transfer", 400);
  for (const v of [
    "{",
    {},
    null,
    { amount: -1, fromApiKeyId: "", toApiKeyId: null, reason: 5 },
    { ...payment, amount: 101 },
    { ...payment, toApiKeyId: "xp-a" },
  ])
    await both("transfer", 400, v);
  await both("transfer", 200, payment);
  await both("transfer", 400, payment);
  for (const id of ["xp-a", "xp-b", "missing"]) await both("transfer?apiKeyId=" + id);
  const responses = await Promise.all(
    [1, 2].map(() =>
      api("gamification/transfer", {
        headers,
        method: "POST",
        body: JSON.stringify({ ...payment, amount: 35 }),
      })
    )
  );
  assert.deepEqual(responses.map((r) => r.status).sort(), [200, 400]);
  await Promise.all(responses.map((r) => r.text()));
  const balance = await (await api("gamification/transfer?apiKeyId=xp-a", { headers })).json();
  assert.equal(balance.balance, 0);
  for (const db of dbs)
    db.exec(
      `DELETE FROM token_ledger; DELETE FROM leaderboard; DELETE FROM user_badges; DELETE FROM xp_audit_log; DELETE FROM user_levels; DELETE FROM key_value WHERE namespace='gamification:streaks'; DELETE FROM api_keys WHERE id='xp-a';`
    );
  console.log(
    checks + " paired gamification responses including SSE and concurrent balance checks passed"
  );
}

export async function checkGamificationDispatch({
  api,
  base,
  headers,
  create,
  received,
  provider,
}) {
  const { emitGamificationEvent } = await import("../../src/lib/gamification/events.ts");
  const { id, key } = await create("keys", { name: "Profile delivery" });
  const account = "?apiKeyId=" + id;
  const ref = async (file) => {
    const handler = await import("../../src/app/api/gamification/" + file + "/route.ts");
    return handler.GET(new Request(base + "/api/gamification/" + file + account, { headers }));
  };
  const get = (file) => api("gamification/" + file + account, { headers });
  const send = async () => {
    const res = await fetch(base + "/v1/chat/completions", {
      method: "POST",
      headers: { authorization: "Bearer " + key, "content-type": "application/json" },
      body: JSON.stringify({
        model: "rules/model",
        messages: [{ role: "user", content: "test-profile" }],
      }),
    });
    assert.equal(res.status, 200, await res.text());
    received.pop();
    await emitGamificationEvent({
      apiKeyId: id,
      action: "request",
      metadata: { model: "model", provider },
    });
  };
  await send();
  const controller = new AbortController();
  const { GET } = await import("../../src/app/api/gamification/notifications/route.ts");
  const event = async (response) => {
    assert.equal(response.status, 200);
    assert.match(response.headers.get("content-type"), /^text\/event-stream/);
    const reader = response.body.getReader();
    try {
      const text = new TextDecoder().decode((await reader.read()).value);
      assert.match(text, /^event: badge_unlock\ndata: .*\n\n$/);
      const msg = JSON.parse(text.split("\n")[1].slice(6));
      assert.equal(msg.badgeId, "first-token");
      assert(Math.abs(Date.parse(msg.unlockedAt) - Date.now()) < 30000);
      delete msg.unlockedAt;
      return msg;
    } finally {
      await reader.cancel();
    }
  };
  try {
    const [left, right] = await Promise.all([
      GET(
        new Request(base + "/api/gamification/notifications" + account, {
          headers,
          signal: controller.signal,
        })
      ).then(event),
      get("notifications").then(event),
    ]);
    assert.deepEqual(right, left);
    paired("GET", "/api/gamification/notifications", 200);
  } finally {
    controller.abort();
  }
  await send();
  const a = await (await ref("level")).json();
  const b = await (await get("level")).json();
  assert.equal(b.level.totalXp, 12);
  assert.equal(b.streak.current, 1);
  assert(Math.abs(Date.parse(a.level.updatedAt) - Date.parse(b.level.updatedAt)) < 5000);
  a.level.updatedAt = b.level.updatedAt;
  assert.deepEqual(a, b);
  const earned = await (await get("badges/earned")).json();
  assert.deepEqual(
    earned.badges.map((x) => x.badgeId),
    ["first-token"]
  );
  console.log("Two chat requests, one badge, 12 XP and badge SSE match TypeScript");
}
