import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { join } from "node:path";
export async function check({ request, provider, data }) {
  let id = 0;
  const rpc = (method, params) =>
    request("/api/mcp/stream", { jsonrpc: "2.0", id: ++id, method, params });
  const catalog = (await rpc("tools/list", {})).result.tools;
  assert.equal(catalog.length, 52);
  assert.equal((await request("/api/mcp/tools")).total, 45);
  const names = new Set(catalog.map((t) => t.name));
  async function call(short, args = {}, fails = false) {
    const name = "omniroute_" + short;
    const out = await rpc("tools/call", { name, arguments: args });
    assert.equal(out.result?.isError, fails, name + " " + JSON.stringify(out.error));
    names.delete(name);
    if (!fails) return JSON.parse(out.result.content[0].text);
  }
  const del = (path) => request(path, undefined, true, "DELETE");
  const combo = await call("create_combo", {
    name: "fixture-mcp",
    models: [{ provider: "test", model: "synced" }],
  });
  assert.ok(combo.id);
  const hits = await call("tool_search", { query: "agent_skills_list", limit: 1 });
  assert.equal(hits.tools[0].name, "omniroute_agent_skills_list");
  assert.match(hits.tools[0].signature, /category/);
  const list = await call("agent_skills_list", { category: "api" });
  assert.ok(list.count > 0 && list.skills.every((v) => v.category === "api"));
  const detail = await call("agent_skills_get", { id: list.skills[0].id });
  assert.ok(detail.markdown.body.length > 0);
  assert.equal(detail.markdown.id, list.skills[0].id);
  assert.equal((await call("agent_skills_coverage")).api.have, list.coverage.api.have);
  const radar = await call("radar_catalog");
  assert.ok(radar.models.length > 0);
  assert.ok(radar.models.every((v) => v.enabled && !("setup" in v)));
  const filtered = await call("radar_catalog", { provider: radar.models[0].provider });
  assert.deepEqual(
    filtered.models,
    radar.models.filter((v) => v.provider === radar.models[0].provider)
  );
  const health = await call("db_health_check");
  assert.equal(health.autoRepair, false);
  assert.equal(typeof health.isHealthy, "boolean");
  assert.ok(Array.isArray((await call("oneproxy_fetch")).items));
  assert.ok(Number.isInteger((await call("oneproxy_stats")).stats.total));
  await call("oneproxy_rotate", {}, true);
  const proxyDb = new DatabaseSync(join(data, "storage.sqlite"));
  try {
    for (const [n, score, status] of [
      [1, 40, "active"],
      [2, 70, "active"],
      [3, 100, "disabled"],
    ]) {
      const uid = "mcp-pool-" + n;
      proxyDb
        .prepare(
          "INSERT INTO proxy_registry(id,name,type,host,port,status) VALUES(?,?,'http','127.0.0.1',?,?)"
        )
        .run(uid, uid, 9000 + n, status);
      proxyDb
        .prepare(
          "INSERT INTO free_proxies(id,source,host,port,type,quality_score,in_pool,pool_proxy_id) VALUES(?,'1proxy','127.0.0.1',?,'http',?,1,?)"
        )
        .run(uid, 9000 + n, score, uid);
    }
    assert.deepEqual(await call("oneproxy_rotate", { strategy: "quality" }), {
      id: "mcp-pool-2",
      host: "127.0.0.1",
      port: 9002,
      type: "http",
      qualityScore: 70,
      countryCode: null,
      latencyMs: null,
    });
    for (const port of [9002, 9001, 9002])
      assert.equal((await call("oneproxy_rotate", { strategy: "sequential" })).port, port);
    assert.ok([9001, 9002].includes((await call("oneproxy_rotate", { strategy: "random" })).port));
  } finally {
    proxyDb.exec(
      "DELETE FROM free_proxies WHERE id LIKE 'mcp-pool-%';DELETE FROM proxy_registry WHERE id LIKE 'mcp-pool-%'"
    );
    proxyDb.close();
  }
  await call("web_fetch", { url: "http://127.0.0.1/" }, true);
  const status = await call("compression_status");
  assert.ok(Number.isInteger(status.analytics.totalRequests));
  const initial = await request("/api/settings/compression");
  try {
    const configured = await call("compression_configure", {
      enabled: true,
      strategy: "standard",
      maxTokens: 4096,
    });
    assert.equal(configured.updated.autoTriggerTokens, 4096);
    assert.equal((await request("/api/settings/compression")).autoTriggerTokens, 4096);
    const engine = await call("set_compression_engine", { engine: "rtk", rtkIntensity: "minimal" });
    assert.equal(engine.settings.engines.rtk.enabled, true);
    assert.equal((await call("compression_status")).strategy, "rtk");
    assert.ok(Array.isArray((await call("list_compression_combos")).combos));
    const stats = await call("compression_combo_stats", { comboId: "missing", since: "7d" });
    assert.equal(stats.combo.count, 0);
    assert.ok(stats.summary.byEngine);
  } finally {
    await request("/api/settings/compression", initial, true, "PUT");
  }

  const comboId = combo.id;
  const speed = await call("pick_fastest_model", {
    comboId,
    weights: { ttft: 0.5 },
    applyToCombo: true,
  });
  assert.equal(speed.ranked.length, 1);
  assert.equal(speed.fastest.model, "test/synced");
  assert.equal(speed.weights.ttft, 0.5);
  const { tsImport } = await import("tsx/esm/api");
  const { rankBySpeed } = await tsImport(
    "../../open-sse/services/autoCombo/speedRanking.ts",
    import.meta.url
  );
  const expected = rankBySpeed(
    speed.ranked.map((r) => ({ ...r.metrics, provider: r.provider, model: r.model })),
    speed.weights
  );
  assert.deepEqual(speed.ranked, JSON.parse(JSON.stringify(expected)));
  assert.equal(speed.appliedToCombo.autoRoutingStrategy, "latency");
  await call("x_search", { query: "fixture" }, true);
  assert.equal((await call("get_health")).status, "healthy");
  assert.ok((await call("list_combos")).combos.some((c) => c.id === comboId));
  for (const active of [false, true])
    assert.equal((await call("switch_combo", { comboId, active })).combo.enabled, active);
  assert.equal(
    (await call("set_routing_strategy", { comboId, strategy: "auto", autoRoutingStrategy: "fast" }))
      .combo.autoRoutingStrategy,
    "fast"
  );
  assert.equal((await call("set_resilience_profile", { profile: "balanced" })).applied, true);
  const resilience = await request("/api/resilience");
  assert.equal(resilience.legacy.defaults.requestsPerMinute, 100);
  assert.equal(resilience.requestQueue.requestsPerMinute, 100);
  assert.equal(resilience.requestQueue.minTimeBetweenRequestsMs, 200);
  assert.equal(resilience.connectionCooldown.oauth.baseCooldownMs, 60000);
  assert.equal(resilience.providerBreaker.oauth.failureThreshold, 3);
  assert.ok((await call("list_models_catalog")).models.length);
  assert.ok((await call("check_quota")).providers.length);
  assert.ok((await call("best_combo_for_task", { taskType: "coding" })).recommendedCombo.id);
  assert.equal(
    (await call("simulate_route", { model: combo.name, promptTokenEstimate: 120 })).simulatedPath[0]
      .provider,
    provider
  );
  const args = { model: combo.name, messages: [{ role: "user", content: "MCP route smoke" }] };
  const { response, routing } = await call("route_request", args);
  assert.equal(response.content, "hi");
  assert.equal(routing.provider, provider);
  assert.equal(routing.combo, combo.name);
  assert.ok(routing.requestId);
  assert.equal(
    (await call("explain_route", { requestId: routing.requestId })).requestId,
    routing.requestId
  );
  assert.equal(
    (await call("test_combo", { comboId, testPrompt: "MCP combo smoke" })).summary.successful,
    1
  );
  assert.ok((await call("get_combo_metrics", { comboId })).byProvider.length);
  assert.equal((await call("get_provider_metrics", { provider })).provider, provider);
  assert.ok((await call("cost_report", { period: "day" })).requestCount);
  assert.ok((await call("get_session_snapshot")).requestCount);
  await call("set_budget_guard", { maxCost: 0, action: "block" });
  await call("route_request", args, true);
  await call("set_budget_guard", { maxCost: 100, action: "alert" });
  await call("cache_stats");
  await call("cache_flush");
  // No external traffic in this fixture.
  await call("web_search", { query: "test", provider: "brave-search" }, true);
  await call("sync_pricing", { sources: ["unsupported"], dryRun: true }, true);
  const failover = await request("/api/combos", {
    name: "fixture-retry",
    strategy: "fill-first",
    models: ["test/unavailable", "test/synced"],
  });
  const retry = await call("route_request", { ...args, model: failover.name });
  assert.equal(retry.routing.fallbacksTriggered, 1);
  assert.equal(retry.response.content, "hi");
  const metrics = await call("get_combo_metrics", { comboId: failover.id });
  assert.equal(metrics.requests, 2);
  assert.equal(metrics.successRate, 0.5);
  assert.equal(metrics.fallbackCount, 1);
  await del("/api/combos/" + failover.id);
  const { connection } = await request("/api/providers", {
    provider,
    name: "Second",
    apiKey: "upstream-second",
    priority: 2,
  });
  for (const strategy of ["round-robin", "least-used", "strict-random"]) {
    await request(
      "/api/settings",
      { fallbackStrategy: strategy, stickyRoundRobinLimit: 1 },
      true,
      "PATCH"
    );
    const pick = async (n) =>
      (
        await call("route_request", {
          model: "test/rotation",
          messages: [{ role: "user", content: strategy + " " + n }],
        })
      ).response.content;
    assert.notEqual(await pick(1), await pick(2), strategy);
  }
  await request(
    "/api/settings",
    { fallbackStrategy: "fill-first", stickyRoundRobinLimit: 3 },
    true,
    "PATCH"
  );
  await del("/api/providers/" + connection.id);
  const { id: apiKeyId } = await request("/api/keys", { name: "MCP owner" });
  const owner = { apiKeyId };
  const secret = "private fixture contents";
  const saved = await call("ccr_store", { content: secret });
  const ref = { hash: saved.reference.hash };
  assert.equal((await call("ccr_inspect", ref)).found, true);
  assert.equal((await call("ccr_retrieve", ref)).content, secret);
  assert.equal((await call("ccr_list")).entries[0].reference.hash, ref.hash);
  assert.ok((await call("ccr_stats")).entries >= 1);
  assert.equal((await call("ccr_delete", ref)).deleted, true);
  const memory = await call("memory_add", {
    ...owner,
    type: "factual",
    key: "local",
    content: secret,
  });
  assert.ok(memory.data.memory.id);
  assert.equal((await call("memory_search", owner)).data.memories[0].content, secret);
  assert.equal((await call("memory_clear", owner)).data.deletedCount, 1);
  await request("/api/settings", { skillsEnabled: true }, true, "PATCH");
  const name = "file_write";
  const { id: skillId } = await request("/api/skills/install", {
    ...owner,
    name,
    handlerCode: name,
    schema: {},
  });
  assert.equal((await call("skills_list", owner)).count, 1);
  for (const enabled of [false, true])
    assert.equal((await call("skills_enable", { ...owner, skillId, enabled })).enabled, enabled);
  assert.equal(
    (
      await call("skills_execute", {
        ...owner,
        skillName: name,
        input: { path: "mcp.txt", content: secret },
      })
    ).status,
    "success"
  );
  assert.ok((await call("skills_executions", owner)).count);
  assert.deepEqual([...names], []);
  const audit = await request("/api/mcp/audit?limit=100");
  assert.ok(!JSON.stringify(audit).includes(secret));
  await del("/api/skills/" + skillId);
  await del("/api/keys/" + apiKeyId);
  await del("/api/combos/" + comboId);
  await request("/api/settings", { skillsEnabled: false }, true, "PATCH");
  console.log("MCP HTTP, 52 tools including offline error paths, audit and budget checks passed");
}
