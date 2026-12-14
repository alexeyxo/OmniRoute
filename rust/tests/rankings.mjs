import { comparedResponses } from "../../tests/integration/rust-evidence.mjs";
import assert from "node:assert/strict";

export async function checkRankings({ base, api, cookie, dbs }) {
  const route = await import("../../src/app/api/free-provider-rankings/route.ts");
  const { invalidateDbCache } = await import("../../src/lib/db/readCache.ts");
  const path = "free-provider-rankings";
  const headers = { cookie };
  let count = 0;
  async function pair(query = "", status = 200, method = "GET") {
    const ts = await route[method](new Request(base + "/api/" + path + query, { method, headers }));
    const rs = await api(path + query, { method, headers });
    assert.equal(ts.status, status);
    assert.equal(rs.status, status, query);
    comparedResponses(ts, rs);
    for (const k of ["access-control-allow-methods", "access-control-allow-headers"])
      assert.equal(rs.headers.get(k), ts.headers.get(k));
    if (status === 204) {
      assert.equal(await rs.text(), "");
      count++;
      return;
    }
    const a = await ts.json(),
      b = await rs.json();
    assert.deepEqual(b, a, query || "default");
    count++;
    return b.rankings;
  }
  const providers = ["gemini", "groq", "alibaba", "alibaba-cn", "openrouter", "nvidia"];
  const now = Date.now();
  const iso = (offset) => new Date(now + offset).toISOString();
  assert.equal((await api(path)).status, 401);
  await pair("", 204, "OPTIONS");
  await pair("?category=" + "z".repeat(51) + "&sortBy=other&usageRange=2h", 400);
  await pair("?usageRange=2h", 400);
  assert.deepEqual(await pair(), []);
  try {
    for (const db of dbs) {
      const insert = db.prepare(
        "INSERT INTO model_intelligence(model,source,category,score,elo_raw,confidence) VALUES(?,?,?,?,?,?)"
      );
      for (const [model, score, category = "coding", source = "arena_elo"] of [
        ["gpt-5.4-mini", 0.4],
        ["rank-model-1", 0.7],
        ["rank-model-1", 0.8, "analysis"],
        ["rank-model", 0.91],
        ["rank", 0.79],
        ["rank-custom-exact", 0.92],
        ["rank-old", 1, "coding", "user_override"],
        ["rank-groq", 0.75],
        ["rank-extra", 0.71],
        ["rank-ghost", 0.6],
        ["gemini-3.8-flash", 0.41],
      ])
        insert.run(model, source, category, score, Math.round(score * 1000), "high");
      const account = db.prepare(
        "INSERT INTO provider_connections(id,provider,auth_type,is_active,test_status,rate_limited_until,priority,created_at,updated_at) VALUES(?,?,'apikey',?,?,?,?,?,?)"
      );
      const config = db.prepare(
        "INSERT INTO key_value(namespace,key,value) VALUES('customModels',?,?)"
      );
      for (const [i, p] of providers.entries()) {
        const model = [
          "RANK-Custom-EXACT",
          "rank-model-1.2.3",
          "rank-foo",
          "rank-ghost",
          "rank-groq",
          "rank-extra",
        ][i];
        config.run(
          p,
          JSON.stringify([
            { id: model, name: p + " model" },
            { id: model, name: "duplicate" },
            { id: "rank-old" },
            { id: "gpt-5.4-mini", name: "extra" },
          ])
        );
        account.run(
          "rank-" + i,
          p,
          i === 4 ? 0 : 1,
          i === 5 ? "expired" : "active",
          i === 1 ? iso(90000) : null,
          i,
          iso(-5000),
          iso(-4000)
        );
      }
      account.run("rank-other", "gemini", 1, "banned", null, 12, iso(-5000), iso(-2000));
      const log = db.prepare(
        "INSERT INTO call_logs(id,provider,model,status,duration,timestamp,request_type) VALUES(?,?,'rank-model',?,?,?,?)"
      );
      for (const [i, n] of [5, 4, 3, 3, 6, 5].entries()) {
        for (let j = 0; j < n; j++)
          log.run(
            "rank-" + i + "-" + j,
            providers[i],
            i === 0 && j < 2 ? 429 : 200,
            100 * i + j,
            iso(-5000 - j),
            null
          );
      }
      log.run("rank-retry", "groq", 500, 50, iso(-3000), "upstream_http_attempt");
      log.run("rank-old", "groq", 500, 10, iso(-2 * 86400000), null);
    }
    invalidateDbCache("connections");
    for (const q of [
      "",
      "?category=analysis",
      "?category=empty",
      "?category=coding",
      "?limit=1.5",
      "?limit=-1",
      "?limit=1000",
      "?limit=bad",
      "?configuredOnly=yes",
      "?availableOnly=true",
      "?configuredOnly=1&availableOnly=1",
      "?withUsage=TRUE",
      "?usageRange=7d",
      "?withUsage=yes&usageRange=1h",
      "?sortBy=reliability",
      "?usageRange=30d&sortBy=reliability&availableOnly=1&limit=3",
    ])
      await pair(q);
    const ranked = await pair("?withUsage=1&sortBy=elo");
    const get = (id) => ranked.find((p) => p.id === id);
    assert.equal(get("groq").topModel.score, 0.8);
    assert.equal(get("groq").reliability.usage.successRate, null);
    assert.equal(get("gemini").reliability.usage.successRate, 0.6);
    assert.equal(get("alibaba").reliability.usage.requests, 6);
    assert.deepEqual(get("alibaba").reliability.usage, get("alibaba-cn").reliability.usage);
    assert.equal(get("openrouter").reliability, undefined);
    const weekly = await pair("?usageRange=7d&sortBy=reliability");
    assert.equal(weekly.find((p) => p.id === "groq").reliability.usage.successRate, 0.8);
    console.log(
      count +
        " paired free provider rankings, family usage, model matching and reliability filters passed"
    );
  } finally {
    for (const db of dbs) {
      db.prepare("DELETE FROM call_logs WHERE id LIKE 'rank-%'").run();
      db.prepare("DELETE FROM provider_connections WHERE id LIKE 'rank-%'").run();
      db.prepare(
        "DELETE FROM model_intelligence WHERE model LIKE 'rank%' OR model IN ('gpt-5.4-mini','gemini-3.8-flash')"
      ).run();
      for (const p of providers)
        db.prepare("DELETE FROM key_value WHERE namespace='customModels' AND key=?").run(p);
    }
    invalidateDbCache("connections");
  }
}
