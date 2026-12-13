import { comboAnalytics } from "./rust-combo-analytics.mjs";
import assert from "node:assert/strict";

export async function checkComboForecast({ base, api, dbs, cookie, jwt }) {
  const { GET } = await import("../../src/app/api/usage/combo-forecast/route.ts");
  const { invalidateDbCache } = await import("../../src/lib/db/readCache.ts");
  const populated = await comboAnalytics({ base, api, cookie, jwt, dbs });
  const path = "usage/combo-forecast";
  let n = 0;
  async function compare(query, status = 200) {
    const ref = await GET(
      new Request(base + "/api/" + path + query, { headers: { cookie: "auth_token=" + jwt } })
    );
    const rust = await api(path + query, { headers: { cookie } });
    const rows = [];
    for (const response of [ref, rust]) {
      const data = await response.json();
      assert.equal(response.status, status, query + " " + JSON.stringify(data.error));
      if (response.ok) {
        assert(Math.abs(Date.now() - Date.parse(data.asOf)) < 30000);
        delete data.asOf;
      }
      rows.push(data);
    }
    assert.deepEqual(rows[1], rows[0], "forecast #" + ++n + " " + query);
    return rows[1];
  }
  const leaf = {
    id: "58d22653-8625-43d1-83cd-3d137ac3dd17",
    name: "forecast-leaf",
    strategy: "weighted",
    models: [
      {
        kind: "model",
        model: "fixture/zeta",
        id: "leaf-a",
        connectionId: "forecast-pin",
        label: "Main",
      },
      { kind: "model", model: "other/custom", id: "leaf-b" },
    ],
  };
  const root = {
    id: "185df1c5-dd9b-4335-a09e-fe3fa16c132b",
    name: "forecast-root",
    strategy: "priority",
    models: [
      { id: "ref", kind: "combo-ref", comboName: leaf.name },
      { id: "backup", model: "fixture/alpha" },
      { id: "credit", model: "kiro/credits" },
    ],
  };
  const clock = Date.now();
  const time = (mins) => new Date(clock - 60000 * mins).toISOString();
  assert.equal((await api(path)).status, 401);
  await compare("");
  for (const q of ["?range=no", "?horizon=1h", "?comboId=oops", "?range=no&horizon=no"])
    await compare(q, 400);
  await compare("?comboId=" + root.id, 404);
  try {
    for (const db of dbs) {
      for (const [i, c] of [leaf, root].entries())
        db.prepare(
          "INSERT INTO combos(id,name,data,sort_order,created_at,updated_at) VALUES(?,?,?,?,?,?)"
        ).run(c.id, c.name, JSON.stringify(c), i + 1, time(10), time(5));
      db.prepare(
        "INSERT OR REPLACE INTO key_value(namespace,key,value) VALUES('pricing','fixture',?)"
      ).run(
        JSON.stringify({
          zeta: {
            input: 3,
            output: 10,
            cached: 0.5,
            reasoning: 14,
            cache_creation: 3.75,
            long_context: { threshold: 1500, input: 6 },
          },
          alpha: { input: 1, output: 4 },
        })
      );
    }
    invalidateDbCache();
    await compare("?range=&horizon=&comboId=");
    await compare("?comboId=" + leaf.id);
    for (const db of dbs) {
      const insert = db.prepare(
        "INSERT INTO call_logs(id,timestamp,combo_name,combo_step_id,combo_execution_key,provider,model,connection_id,status,tokens_in,tokens_out,tokens_cache_read,tokens_cache_creation,tokens_reasoning,request_type) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)"
      );
      let seq = 0;
      const call = (name, step, key, provider, model, age = 10, type = null, reasoning = 10) =>
        insert.run(
          "forecast-" + ++seq,
          time(age),
          name,
          step,
          key,
          provider,
          model,
          "forecast-pin",
          seq % 3 === 0 ? 503 : 200,
          1000,
          100,
          100,
          30,
          reasoning,
          type
        );
      for (let i = 0; i < 100; i++)
        call(root.name, "leaf-a", "ref>leaf-a", "fixture", "fixture/zeta", i < 20 ? 2 : 120);
      call(root.name, "leaf-b", null, "other", "custom");
      call(root.name, "backup", "backup", "fixture", "alpha", 30, null, 500);
      call(root.name, "backup", "backup", "fixture", "alpha", 4, "upstream_http_attempt");
      call(root.name, "credit", "credit", "kiro", "credits");
      call(root.name, "old", "old", "unknown", "gone", 100);
      call(leaf.name, "leaf-a", null, "fixture", "zeta", 60 * 24 * 8);
      call(leaf.name, "leaf-b", null, "other", "other/custom", 60 * 24 * 31);
      const quota = db.prepare(
        "INSERT INTO quota_snapshots(provider,connection_id,window_key,remaining_percentage,is_exhausted,raw_data,created_at) VALUES(?,?,'main',?,?,?,?)"
      );
      for (const [p, id, remain, age, meta = {}, exhausted = 0] of [
        ["fixture", "forecast-pin", 79, 800],
        ["fixture", "forecast-pin", 66, 15],
        ["fixture", "forecast-pin", 0, 5, { retired: true }, 1],
        ["fixture", "other-pin", 40, 4],
        ["other", "other-pin", null, 2, {}, 1],
        ["kiro", "key", 10, 6, { fractionReported: false }],
      ])
        quota.run(p, id, remain, exhausted, JSON.stringify(meta), time(age));
    }
    invalidateDbCache();
    for (const range of ["1h", "24h", "7d", "30d"])
      for (const horizon of ["24h", "7d", "30d"])
        await compare("?range=" + range + "&horizon=" + horizon);
    const { combos } = await compare("?comboId=" + root.id);
    assert.equal(combos[0].history.requests, 104);
    assert.equal(combos[0].targets[0].history.requests, 100);
    assert.equal(combos[0].targets[0].quota.scope, "connection");
    assert.equal(combos[0].confidence, "high");
    await populated(root, leaf);
    console.log(
      n +
        " paired combo forecasts passed, including nested targets, price tiers, quota windows and upstream retry exclusion"
    );
  } finally {
    for (const db of dbs) {
      db.exec(
        "DELETE FROM call_logs WHERE id LIKE 'forecast-%'; DELETE FROM quota_snapshots WHERE connection_id IN ('forecast-pin','other-pin','key') AND provider IN ('fixture','other','kiro'); DELETE FROM combos WHERE name IN ('forecast-leaf','forecast-root'); DELETE FROM key_value WHERE namespace='pricing' AND key='fixture'"
      );
    }
    invalidateDbCache();
  }
}
