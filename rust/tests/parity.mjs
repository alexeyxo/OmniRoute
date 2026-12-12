// Run with scripts/compare-backends.mjs --contracts in a disposable dashboard.
// Only local, read-only endpoints without a real provider or a user's files.
import assert from "node:assert/strict";
const routes = `
auth/status cache cache/entries cache/stats combos combos/metrics db-backups fallback/chains keys
logs/detail mcp/audit mcp/audit/stats mcp/status mcp/tools memory model-combo-mappings
models/alias models/availability policies provider-metrics provider-models provider-nodes
providers providers/expiration rate-limits resilience search/stats sessions
settings settings/auto-disable-accounts settings/background-degradation settings/cache-config
settings/cache-metrics settings/codex-service-tier settings/combo-defaults settings/ip-filter
settings/memory settings/model-aliases settings/proxies settings/proxies/assignments
settings/proxy settings/require-login settings/system-prompt settings/task-routing settings/thinking-budget
skills skills/executions sync/initialize tags telemetry/summary token-health translator/history
usage/analytics usage/budget usage/call-logs usage/combo-health usage/history usage/logs
usage/utilization?range=24h usage/combo-health?range=24h usage/provider-limits usage/proxy-logs usage/quota usage/request-logs usage/utilization
v1/embeddings v1/images/generations v1/management/proxies v1/management/proxies/assignments
v1/models v1/music/generations v1/registered-keys v1/videos/generations v1beta/models webhooks
a2a/status a2a/tasks analytics/diversity compliance/audit-log health/degradation health/degradation?summary=true logs/console
monitoring/health pricing/defaults pricing providers/client search/providers settings/proxies/health
storage/health synced-available-models v1/management/proxies/health v1/search/analytics v1/search
v1/quotas/check v1/quotas/check?provider=example&accountId=fixture
`
  .trim()
  .split(/\s+/);
const type = (v) => (Array.isArray(v) ? "array" : v === null ? "null" : typeof v);
import { paired, preflight, verifyPaired } from "./paired.mjs";
export async function sample({ base, cookie, hits, ...fixture }) {
  const schema = {};
  let catalog;
  for (const path of routes) {
    const res = await fetch(base + "/api/" + path, {
      headers: { cookie },
      redirect: "manual",
      signal: AbortSignal.timeout(8000),
    });
    const json = res.headers.get("content-type")?.includes("application/json");
    const v = json ? await res.json() : await res.text();
    const fields =
      type(v) === "object"
        ? Object.fromEntries(
            Object.keys(v)
              .sort()
              .map((k) => [k, type(v[k])])
          )
        : {};
    schema[path] = { status: res.status, root: json ? type(v) : "non-json", fields };
    if (path === "mcp/tools") {
      assert.equal(v.total, 21);
      catalog = v;
    }
    if (path === "auth/status") assert.equal(v.authenticated, true);
    if (path === "settings") assert.ok(v.machineId);
    if (path === "providers") assert.equal(v.connections.length, 1);
    if (path === "usage/provider-limits") assert.equal(v.intervalMinutes, 70);
  }
  const chat = {};
  for (const [name, options, headers] of [
    ["exact", {}, {}],
    ["bypass", {}, { "x-omniroute-no-cache": "true" }],
    ["random", { temperature: 0.7 }, {}],
    ["idem", { temperature: 0.7 }, { "idempotency-key": "once" }],
    ["requestId", { temperature: 0.7 }, { "x-request-id": "also-once" }],
    ["stream", { stream: true }, {}],
  ]) {
    const start = hits();
    const responses = [];
    for (let n = 0; n < 2; n++) {
      const res = await fetch(base + "/v1/chat/completions", {
        method: "POST",
        headers: { cookie, "content-type": "application/json", ...headers },
        body: JSON.stringify({
          model: "bench/synthetic",
          temperature: 0,
          stream: false,
          messages: [{ role: "user", content: name }],
          ...options,
        }),
        signal: AbortSignal.timeout(10000),
      });
      assert.equal(res.status, 200, name);
      let total;
      if (options.stream) {
        const text = await res.text();
        total =
          text
            .split("\n")
            .filter((l) => l.startsWith("data: {"))
            .map((l) => JSON.parse(l.slice(6)).usage?.total_tokens)
            .find((n) => n !== undefined) ?? null;
        assert.match(text, /data: \[DONE\]/);
        const content = text
          .split("\n")
          .filter((l) => l.startsWith("data: {"))
          .map((l) => JSON.parse(l.slice(6)).choices?.[0]?.delta?.content ?? "")
          .join("");
        assert.equal(content, "ok-" + name);
      } else {
        const v = await res.json();
        assert.equal(v.choices[0].message.content, "ok-" + name);
        total = v.usage.total_tokens;
      }
      responses.push({
        total,
        hit: res.headers.get("x-omniroute-cache") === "HIT",
        replay: res.headers.get("x-omniroute-idempotent") === "true",
      });
    }
    chat[name] = { upstream: hits() - start, responses };
  }
  return {
    schema,
    catalog,
    chat,
    operations: await mutations(base, cookie),
    options: await preflight(base, cookie),
    extra: await paired({ base, cookie, ...fixture }),
  };
}
export function compare(a, b) {
  assert.deepEqual(b.catalog, a.catalog);
  const rows = routes.map((path) => {
    const x = a.schema[path],
      y = b.schema[path];
    const missing = Object.keys(x.fields).filter((k) => !(k in y.fields));
    const extra = Object.keys(y.fields).filter((k) => !(k in x.fields));
    const types = Object.keys(x.fields)
      .filter((k) => k in y.fields && x.fields[k] !== y.fields[k])
      .map((k) => k + "=" + x.fields[k] + "->" + y.fields[k]);
    const same =
      x.status === y.status &&
      [200, 400].includes(x.status) &&
      x.root === y.root &&
      !missing.length &&
      !extra.length &&
      !types.length;
    return {
      path: "/api/" + path,
      ts: x.status,
      rust: y.status,
      tsRoot: x.root,
      rustRoot: y.root,
      missing,
      extra,
      types,
      same,
    };
  });
  const summary = {
    read: rows.length,
    same: rows.filter((r) => r.same).length,
    statusDifferences: rows.filter((r) => r.ts !== r.rust).length,
  };
  console.log(summary);
  console.log(
    "Chat requests to upstream",
    Object.fromEntries(
      Object.entries(b.chat).map(([k, v]) => [k, [a.chat[k].upstream, v.upstream]])
    )
  );
  return {
    summary,
    rows,
    extra: { ts: a.extra, rust: b.extra },
    options: { ts: a.options, rust: b.options },
    mcpToolsCompared: a.catalog.tools.length,
    operations: { ts: a.operations, rust: b.operations },
    chat: { ts: a.chat, rust: b.chat },
  };
}
export function verify(report) {
  verifyPaired(report);
  assert.equal(report.summary.statusDifferences, 0);
  for (const row of report.rows) {
    assert.equal(row.tsRoot, row.rustRoot, row.path);
    assert.deepEqual(row.extra, [], row.path);
    assert.deepEqual(row.types, [], row.path);
    assert.deepEqual(row.missing, [], row.path);
    const missingParam = [
      "/api/usage/budget",
      "/api/usage/combo-health",
      "/api/usage/utilization",
    ].includes(row.path);
    assert.equal(row.ts, missingParam ? 400 : 200, row.path);
  }
  assert.deepEqual(report.operations.rust, report.operations.ts);
  assert.deepEqual(report.chat.rust, report.chat.ts);
  for (const test of Object.values(report.chat.rust))
    for (const r of test.responses) assert.equal(r.total, 2010);
  assert.deepEqual(
    Object.values(report.chat.rust).map((v) => v.upstream),
    [1, 2, 2, 1, 1, 2]
  );
}
// A disposable installation is essential. No generated keys, identifiers,
// full provider objects or cookies go into the published comparison.
async function mutations(base, cookie) {
  const checks = [];
  async function api(method, path, body) {
    const res = await fetch(base + "/api/" + path, {
      method,
      headers: { "content-type": "application/json", cookie },
      body: JSON.stringify(body),
      redirect: "manual",
      signal: AbortSignal.timeout(8000),
    });
    const label = method + " /api/" + path.replace(/\/[a-f0-9-]{32,}/gi, "/{id}");
    assert.ok(res.ok, label + " " + res.status);
    checks.push({ action: label, status: res.status });
    return res.json();
  }
  const read = (path) => api("GET", path);
  const remove = (path) => api("DELETE", path);
  await api("PUT", "models/alias", { alias: "tiny", model: "bench/synthetic" });
  assert.equal((await read("models/alias")).aliases.tiny, "bench/synthetic");
  await remove("models/alias?alias=tiny");
  assert.equal((await read("models/alias")).aliases.tiny, undefined);
  const combo = await api("POST", "combos", { name: "fixture", models: ["bench/synthetic"] });
  assert.ok(combo.id);
  assert.equal((await read("combos")).combos[0].name, "fixture");
  const { mapping } = await api("POST", "model-combo-mappings", {
    pattern: "fixture-*",
    comboId: combo.id,
  });
  assert.equal(mapping.comboId, combo.id);
  assert.equal((await read("model-combo-mappings")).mappings[0].comboName, "fixture");
  await api("PUT", "combos/" + combo.id, { models: ["bench/other"] });
  assert.deepEqual((await read("combos")).combos[0].models, ["bench/other"]);
  await api("POST", "combos/reorder", { comboIds: [combo.id] });
  await remove("model-combo-mappings/" + mapping.id);
  await remove("combos/" + combo.id);
  assert.equal((await read("combos")).combos.length, 0);
  const { id: record } = await api("POST", "memory", { key: "test", content: "temporary" });
  assert.equal((await read("memory/" + record.id)).memory.content, "temporary");
  await remove("memory/" + record.id);
  assert.equal((await read("memory?type=factual")).stats.total, 0);
  await api("PATCH", "settings", { usageTokenBuffer: 42 });
  assert.equal((await read("settings")).usageTokenBuffer, 42);
  await api("PUT", "settings/cache-config", { semanticCacheEnabled: false });
  assert.equal((await read("settings/cache-config")).semanticCacheEnabled, false);
  return checks;
}
