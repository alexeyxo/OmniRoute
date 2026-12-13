import assert from "node:assert/strict";

export async function comboAnalytics({ base, api, cookie, jwt, dbs }) {
  const { invalidateDbCache } = await import("../../src/lib/db/readCache.ts");
  const paths = ["health", "health-autopilot", "scoring-inspector", "health-dashboard"];
  const routes = {};
  let n = 0;
  function clean(data) {
    return JSON.parse(
      JSON.stringify(data, (key, val) => {
        if (key === "checkedAt" || key === "asOf") {
          assert(Math.abs(Date.now() - Date.parse(val)) < 30000);
          return "<now>";
        }
        return val;
      })
    );
  }
  async function compare(name, query = "", status = 200) {
    const path = "usage/combo-" + name + query;
    const reference = await routes[name].GET(
      new Request(base + "/api/" + path, { headers: { cookie: "auth_token=" + jwt } })
    );
    const rust = await api(path, { headers: { cookie } });
    const results = [];
    for (const response of [reference, rust]) {
      const json = await response.json();
      assert.equal(response.status, status, path + " " + JSON.stringify(json.error));
      results.push(clean(json));
    }
    n++;
    try {
      assert.deepEqual(results[1], results[0]);
    } catch (e) {
      console.error("Combo analytics #" + n + " " + path + "\n" + e.message.slice(0, 2500));
      throw e;
    }
    return results[1];
  }
  const missing = "46f2f77a-6b07-45e2-b4d7-01be2e0f5d98";
  for (const name of paths) {
    routes[name] = await import("../../src/app/api/usage/combo-" + name + "/route.ts");
    assert.equal((await api("usage/combo-" + name)).status, 401);
    await compare(name, "", name === "health" ? 400 : 200);
    await compare(name, "?range=bad", 400);
    await compare(name, "?range=1h&comboId=x", 400);
    await compare(name, "?range=24h&comboId=" + missing, 404);
    if (name !== "health") await compare(name, "?horizon=1h", 400);
    if (name === "health-autopilot") {
      for (const field of ["includeHealthy", "includeActions"])
        await compare(name, "?" + field + "=0", 400);
    }
    if (name.startsWith("scoring") || name.endsWith("dashboard")) {
      for (const task of ["%20%20", "a".repeat(65)]) await compare(name, "?taskType=" + task, 400);
    }
  }
  return async function populated(root, leaf) {
    for (const name of paths) {
      for (const range of ["1h", "24h", "7d", "30d"])
        await compare(name, "?range=" + range + "&horizon=7d&taskType=%20coding%20");
      await compare(name, "?range=24h&comboId=" + root.id);
    }
    for (const includeHealthy of [false, true])
      for (const includeActions of [false, true])
        await compare(
          "health-autopilot",
          "?includeHealthy=" + includeHealthy + "&includeActions=" + includeActions
        );
    const extra = [
      { id: missing, name: "analytics-empty", strategy: "priority", models: [] },
      {
        id: "41e6de66-a240-4335-8cbf-00ce06a417fa",
        name: "analytics-auto",
        strategy: "auto",
        config: { auto: { modePack: "cost-saver" } },
        models: [
          { model: "fixture/zeta", id: "a" },
          { model: "other/fast-coder", id: "b" },
        ],
      },
      {
        id: "3a7177c7-d669-4d7e-98d5-0b4026f4bbf7",
        name: "analytics-off",
        strategy: "priority",
        isActive: false,
        config: { weights: { costInv: 3, quota: 5 } },
        models: [{ model: "ollama-local/model", id: "local" }],
      },
    ];
    const now = new Date().toISOString();
    try {
      for (const db of dbs) {
        for (const [i, c] of extra.entries())
          db.prepare(
            "INSERT INTO combos(id,name,data,sort_order,created_at,updated_at) VALUES(?,?,?,?,?,?)"
          ).run(c.id, c.name, JSON.stringify(c), i + 3, now, now);
        const add = db.prepare(
          "INSERT INTO provider_connections(id,provider,name,auth_type,api_key,priority,is_active,test_status,provider_specific_data,created_at,updated_at) VALUES(?,?,?,'apikey','fixture',?,1,?,?,?,?)"
        );
        for (const [id, p, priority, status, meta] of [
          ["forecast-pin", "fixture", 1, "active", {}],
          ["analytics-dead", "fixture", 2, "banned", {}],
          ["analytics-offline", "other", 3, "unavailable", {}],
          ["analytics-filter", "fixture", 4, "active", { excludedModels: ["ze*"] }],
          ["analytics-local", "ollama-local", 5, "active", {}],
        ])
          add.run(id, p, id, priority, status, JSON.stringify(meta), now, now);
        db.prepare(
          "INSERT INTO key_value(namespace,key,value) VALUES('syncedAvailableModels','ollama-local:analytics-local',?)"
        ).run(JSON.stringify([{ id: "unrelated" }]));
        db.prepare(
          "UPDATE call_logs SET duration=CASE WHEN status=503 THEN 475 ELSE 100 END WHERE combo_name=?"
        ).run(root.name);
      }
      invalidateDbCache();
      await compare("health", "?range=24h");
      await compare("health-autopilot", "?includeHealthy=true");
      await compare("health-autopilot", "?comboId=" + extra[2].id, 404);
      for (const c of [leaf, root, ...extra])
        await compare("scoring-inspector", "?taskType=coding&comboId=" + c.id);
      const report = await compare("health-dashboard", "?taskType=coding");
      assert.deepEqual(report.errors, {});
      assert.equal(
        report.scoring.combos.find((c) => c.comboId === extra[1].id).weightSource,
        "mode_pack"
      );
      assert.equal(report.autopilot.combos.find((c) => c.comboId === missing).state, "down");
      assert.deepEqual(
        report.health.combos.find((c) => c.comboId === extra[2].id).targetHealth[0]
          .eligibleConnectionIds,
        []
      );
      const { resetAutoLatencyStatsCache } = await import("../../open-sse/services/combo.ts");
      const { invalidateFitnessCache } =
        await import("../../open-sse/services/autoCombo/taskFitness.ts");
      for (const db of dbs) {
        const sample = db.prepare(
          "INSERT INTO usage_history(provider,model,success,latency_ms,timestamp) VALUES('fixture','zeta',?,?,?)"
        );
        for (let i = 0; i < 12; i++) sample.run(i < 9 ? 1 : 0, 250 + 50 * i, now);
        db.prepare(
          "INSERT INTO model_intelligence(model,category,source,score) VALUES('fast-coder','coding','user_override',0.93)"
        ).run();
        const constrained = {
          ...extra[1],
          models: [
            { ...extra[1].models[0], allowedConnectionIds: ["forecast-pin"] },
            extra[1].models[1],
            { id: "c", model: "other/deepseek-chat" },
          ],
        };
        db.prepare("UPDATE combos SET data=? WHERE id=?").run(
          JSON.stringify(constrained),
          constrained.id
        );
      }
      invalidateDbCache();
      resetAutoLatencyStatsCache();
      invalidateFitnessCache();
      const scoped = "?comboId=" + extra[1].id + "&taskType=coding";
      const scored = await compare("scoring-inspector", scoped);
      const targets = scored.combos[0].targets;
      const factor = (id, key) =>
        targets.find((t) => t.stepId === id).factors.find((f) => f.key === key).value;
      assert.equal(targets.length, 3);
      assert.equal(factor("a", "reliability"), 0.75);
      assert.equal(factor("a", "latencyInv"), 0.675);
      assert.equal(factor("b", "taskFit"), 0.93);
      await compare("health-dashboard", scoped);
      await compare("health-dashboard", "?comboId=00000000-0000-0000-0000-000000000000", 404);
      await compare("health-dashboard", "?comboId=11111111-2222-7333-8444-555555555555", 404);
      await compare("scoring-inspector", "?comboId=11111111-2222-7333-8444-555555555555", 400);
      resetAutoLatencyStatsCache();
      invalidateFitnessCache();
      await compare("health", "?range=1h&range=invalid");
      await compare(
        "health-dashboard",
        "?taskType=coding&taskType=planning&horizon=7d&horizon=bad"
      );
      for (const db of dbs) {
        db.prepare(
          "INSERT INTO key_value(namespace,key,value) VALUES('syncedAvailableModels','ollama-local:analytics-bad','{')"
        ).run();
      }
      invalidateDbCache();
      const unknown = await compare("health-dashboard", "?comboId=" + extra[2].id);
      assert.deepEqual(unknown.health.combos[0].targetHealth[0].eligibleConnectionIds, [
        "analytics-local",
      ]);
      // Simulate an older schema missing one forecast-only field on both temporary stores.
      const altered = [];
      try {
        for (const db of dbs) {
          db.exec("ALTER TABLE call_logs RENAME COLUMN tokens_cache_creation TO analytics_hidden");
          altered.push(db);
        }
        const partial = await compare("health-dashboard", "?comboId=" + root.id);
        assert.equal(partial.forecast, null);
        assert.equal(partial.health.combos[0].performance.totalRequests, 104);
        assert.deepEqual(Object.keys(partial.errors).sort(), ["autopilot", "forecast", "scoring"]);
      } finally {
        for (const db of altered)
          db.exec("ALTER TABLE call_logs RENAME COLUMN analytics_hidden TO tokens_cache_creation");
      }
      console.log(n + " paired combo analytics checks passed");
    } finally {
      for (const db of dbs)
        db.exec(
          "DELETE FROM usage_history WHERE provider='fixture' AND model='zeta';DELETE FROM model_intelligence WHERE model='fast-coder' AND category='coding' AND source='user_override';DELETE FROM provider_connections WHERE id LIKE 'analytics-%' OR id='forecast-pin';DELETE FROM combos WHERE name LIKE 'analytics-%';DELETE FROM key_value WHERE namespace='syncedAvailableModels' AND key IN ('ollama-local:analytics-local','ollama-local:analytics-bad')"
        );
      invalidateDbCache();
    }
  };
}
