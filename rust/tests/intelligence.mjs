import { comparedResponses } from "../../tests/integration/rust-evidence.mjs";
import assert from "node:assert/strict";
import { once } from "node:events";
import { createServer } from "node:http";
import { SignJWT } from "jose";
import { setTimeout as delay } from "node:timers/promises";
import { spawn } from "node:child_process";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";

export async function arenaFixture() {
  let mode = "primary",
    calls = 0;
  const server = createServer(async (req, res) => {
    calls++;
    const url = new URL(req.url, "http://localhost");
    if (mode === "slow") await delay(120);
    if (mode === "failure" || (mode === "fallback" && url.pathname === "/arena")) {
      res.writeHead(403).end();
      return;
    }
    if (url.pathname === "/arena") {
      const text = url.searchParams.get("name") === "text";
      const models = text
        ? [
            { model: "OpenAI/gpt-5.4-mini (harness)", score: 1200, votes: 1000 },
            { model: "Google/Gemini-3.8-flash", score: 1300, votes: 5200 },
            { model: "gpt-5.4-mini-high", score: 1250, votes: 999 },
          ]
        : [{ model: "OpenAI/gpt-5.4-mini", score: 1500, votes: 3000 }];
      res.end(JSON.stringify({ models, meta: { model_count: models.length } }));
      return;
    }
    const category = url.searchParams.get("where");
    assert(["\"category\"='overall'", "\"category\"='coding'"].includes(category));
    const model =
      url.searchParams.get("offset") === "0" ? "Rank Local (High)" : "Rank Other (test harness)";
    res.end(
      JSON.stringify({
        num_rows_total: 2,
        rows: [
          {
            row: {
              model_name: model,
              rating: 1200,
              vote_count: 120,
              leaderboard_publish_date: "2026-06-22",
            },
          },
        ],
      })
    );
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  const origin = "http://127.0.0.1:" + server.address().port;
  async function compare({ dbs, api, base, cookie }) {
    const sync = await import("../../src/app/api/intelligence/sync/route.ts");
    const overrides = await import("../../src/app/api/intelligence/overrides/route.ts");
    const token = await new SignJWT({ authenticated: true })
      .setProtectedHeader({ alg: "HS256" })
      .setExpirationTime("1h")
      .sign(new TextEncoder().encode(process.env.JWT_SECRET));
    const fetchReal = globalThis.fetch;
    const headers = { cookie, "content-type": "application/json" };
    let count = 0;
    globalThis.fetch = (url, init) => {
      const u = new URL(url instanceof Request ? url.url : url);
      if (u.hostname === "api.wulong.dev") return fetchReal(origin + "/arena" + u.search, init);
      if (u.hostname === "datasets-server.huggingface.co")
        return fetchReal(origin + "/hf" + u.search, init);
      assert.equal(u.hostname, "127.0.0.1");
      return fetchReal(url, init);
    };
    const dates = new Set(["lastSync", "lastFailedAt", "oldestExpiresAt", "expires_at"]);
    function compareFields(a, b, k = "") {
      if (a && dates.has(k)) {
        const ms = (s) => Date.parse(s.includes("T") ? s : s.replace(" ", "T") + "Z");
        assert(Math.abs(ms(a) - ms(b)) < 5000, k + " " + a + " vs " + b);
      } else if (a && typeof a === "object") {
        assert.deepEqual(Object.keys(a).sort(), Object.keys(b).sort(), k);
        for (const key of Object.keys(a)) compareFields(a[key], b[key], key);
      } else assert.deepEqual(b, a, k);
    }
    async function pair(path, method, input, status = 200) {
      const options = { method, body: typeof input === "string" ? input : JSON.stringify(input) };
      const handler = path.startsWith("overrides") ? overrides : sync;
      const ts = await handler[method](
        new Request(base + "/api/intelligence/" + path, {
          ...options,
          headers: { ...headers, cookie: "auth_token=" + token },
        })
      );
      const rs = await api("intelligence/" + path, { ...options, headers });
      const a = await ts.json(),
        b = await rs.json();
      assert.equal(ts.status, status, JSON.stringify(a));
      assert.equal(rs.status, status, JSON.stringify(b));
      comparedResponses(ts, rs);
      try {
        compareFields(a, b);
      } catch (e) {
        console.error("Mismatch", path, method, input, a, b);
        throw e;
      }
      count++;
      return b;
    }
    const post = (body, status) => pair("sync", "POST", body, status);
    const get = () => pair("sync", "GET");
    const clear = () => pair("sync", "DELETE");
    const rows = () => {
      const [native, reference] = dbs.map((db) =>
        db
          .prepare(
            "SELECT model,source,category,score,elo_raw,confidence,expires_at FROM model_intelligence ORDER BY model,source,category"
          )
          .all()
      );
      compareFields(reference, native);
      return native;
    };
    try {
      assert.equal((await api("intelligence/sync")).status, 401);
      assert.equal((await api("intelligence/overrides", { method: "POST" })).status, 401);
      assert.equal((await get()).enabled, false);
      for (const body of [
        "{",
        null,
        [],
        {},
        { model: "  ", category: "typo", score: -1 },
        { model: 1, category: "default", score: 2 },
        { model: "a", category: "coding", score: "x" },
        { model: "a", category: "review", score: 0.5, extra: 1 },
      ])
        await pair("overrides", "POST", body, 400);
      for (const body of [
        "{",
        null,
        { dryRun: "false" },
        { bad: true },
        { rebuildTier: 1, syncArenaElo: null },
      ])
        await post(body, 400);
      for (const score of [0, 0.7, 1])
        await pair("overrides", "POST", { model: " GPT-5.4-Mini ", category: "coding", score });
      assert.equal(rows().length, 1);
      await pair("overrides", "DELETE", {}, 400);
      await pair("overrides?model=missing&category=review", "DELETE");
      for (const db of dbs) {
        const put = db.prepare(
          "INSERT INTO model_capabilities(provider,model_id,tool_call,reasoning,limit_context) VALUES(?,?,?,?,?)"
        );
        for (const row of [
          ["p", "Tier-A", 1, 0, 3000],
          ["q", "tier-a", 0, 0, 128000],
          ["p", "tier-b", 0, 1, null],
          ["p", "tier-c", 1, 0, null],
          ["p", "tier-d", null, null, null],
        ])
          put.run(...row);
        db.prepare(
          "INSERT INTO model_intelligence(model,source,category,score) VALUES('old','models_dev_tier','coding',0.7)"
        ).run();
      }
      assert.deepEqual((await post({ dryRun: true, rebuildTier: true })).tier, {
        upserted: 28,
        pruned: 0,
      });
      assert.equal(rows().length, 2);
      assert.deepEqual((await post({ rebuildTier: true })).tier, { upserted: 28, pruned: 1 });
      assert.equal(rows().length, 29);
      await get();
      const dry = await post({ dryRun: true });
      assert(dry.modelCount >= 13);
      assert.equal(rows().length, 29);
      await post({ syncArenaElo: true, rebuildTier: true });
      assert(
        rows().some(
          (r) => r.model === "gpt-5.4-mini" && r.category === "default" && r.score === 0.69
        )
      );
      assert.equal((await get()).activeSource, "wulong");
      const before = calls;
      await post({});
      assert.equal(calls, before);
      const ranking = await (await api("free-provider-rankings", { headers })).json();
      assert(ranking.rankings.some((p) => p.id === "gemini"));
      await clear();
      assert.equal(rows().length, 29);
      mode = "fallback";
      await post({});
      const report = await get();
      assert.equal(report.activeSource, "huggingface");
      assert.equal(report.datasetDate, "2026-06-22");
      assert(rows().some((r) => r.model === "rank-local-high"));
      await clear();
      mode = "failure";
      await post({}, 502);
      const failed = calls;
      await post({}, 502);
      assert.equal(calls, failed);
      await get();
      await pair("overrides", "DELETE", { model: "GPT-5.4-MINI", category: "CODING" });
      assert.equal(rows().length, 28);
      mode = "slow";
      const concurrent = () =>
        api("intelligence/sync", { method: "POST", headers, body: '{"dryRun":true}' });
      const results = await Promise.all([concurrent(), concurrent()]);
      assert.deepEqual(results.map((r) => r.status).sort(), [200, 502]);
      assert.equal(
        (await results.find((r) => r.status === 502).json()).error,
        "Sync already in progress"
      );
      console.log(
        count +
          " paired intelligence sync, source failover, dry run, score, override and backoff responses passed"
      );
    } finally {
      mode = "primary";
      globalThis.fetch = fetchReal;
      for (const db of dbs) {
        db.prepare("DELETE FROM model_capabilities WHERE model_id LIKE 'tier-%'").run();
        db.prepare("DELETE FROM model_intelligence").run();
        db.prepare("DELETE FROM key_value WHERE namespace='arena_elo'").run();
      }
    }
  }
  async function timer(env, home) {
    const dir = join(home, "arena-timer");
    const child = spawn("target/debug/omniroute", ["--server"], {
      env: { ...env, DATA_DIR: dir, ARENA_ELO_SYNC_ENABLED: "true", ARENA_ELO_SYNC_INTERVAL: "1" },
      stdio: ["ignore", "pipe", "inherit"],
    });
    const exit = once(child, "exit");
    try {
      await Promise.race([
        once(child.stdout, "data"),
        exit.then(() => {
          throw Error("startup failed");
        }),
      ]);
      const db = new DatabaseSync(join(dir, "storage.sqlite"));
      try {
        const n = () =>
          db.prepare("SELECT count(*) n FROM model_intelligence WHERE source='arena_elo'").get().n;
        for (let i = 0; i < 2; i++) {
          for (let j = 0; j < 100 && !n(); j++) await delay(50);
          assert(n() > 0);
          db.prepare("DELETE FROM model_intelligence").run();
        }
        console.log("Arena startup and periodic refresh passed");
      } finally {
        db.close();
      }
    } finally {
      child.kill("SIGTERM");
      await exit;
    }
  }
  return {
    env: { OMNIROUTE_ARENA_URL: origin + "/arena", OMNIROUTE_ARENA_HF_URL: origin + "/hf" },
    compare,
    timer,
    close: () => server.close(),
  };
}
