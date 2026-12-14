import { comparedResponses, nativeRequest } from "../../tests/integration/rust-evidence.mjs";
// Exercise the real TypeScript handlers against an isolated reference database.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { randomBytes } from "node:crypto";
import { mkdtemp, rm, mkdir } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import "tsx/esm";
const home = await mkdtemp(join(tmpdir(), "omni-console-"));
const data = join(home, "native");
const reference = join(home, "reference");
const password = randomBytes(24).toString("hex");
const env = {
  PATH: process.env.PATH,
  HOME: home,
  OMNIROUTE_CHAT_VIRTUAL_LANES: "0",
  EXPOSE_CC_DISCOVERY_ALIASES: "true",
  JWT_SECRET: randomBytes(32).toString("hex"),
  STORAGE_ENCRYPTION_KEY: randomBytes(32).toString("hex"),
  INITIAL_PASSWORD: password,
  ARENA_ELO_SYNC_ENABLED: "false",
  OPENROUTER_PROVIDER_STATS_ENABLED: "false",
  API_PORT: "0",
  OMNIROUTE_LOG_EXPORT_CRON: "0 0 1 " + (((new Date().getUTCMonth() + 1) % 12) + 1) + " *",
  OMNIROUTE_BATCH_POLL_MS: "60000",
};
await mkdir(reference);
Object.assign(process.env, env, { DATA_DIR: reference });
const server = spawn("target/debug/omniroute", ["--server"], {
  env: { ...env, DATA_DIR: data },
  stdio: ["ignore", "pipe", "inherit"],
});
const exit = once(server, "exit");
try {
  const first = await Promise.race([
    once(server.stdout, "data"),
    exit.then(() => {
      throw Error("Startup failed");
    }),
  ]);
  const base = new URL(first[0].toString().split(" ")[1]).origin;
  const api = (path, options = {}) => nativeRequest(base + "/api/" + path, options);
  const login = await api("auth/login", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ password }),
  });
  assert.equal(login.status, 200);
  const cookie = login.headers.get("set-cookie").split(";")[0];
  const get = async (path) => {
    const r = await api(path, { headers: { cookie } });
    assert.equal(r.status, 200, path);
    return r.json();
  };
  for (const route of [
    "auth/csrf",
    "usage/call-logs/filters",
    "network/info",
    "cli-tools/keys",
    "resilience",
  ]) {
    assert.equal((await api(route)).status, 401, route);
  }
  const { checkConcurrency } = await import("./concurrency.mjs");
  await checkConcurrency({ base, api, cookie });
  const csrf = await api("auth/csrf", { headers: { cookie } });
  assert.equal(csrf.headers.get("cache-control"), "no-store");
  const issued = await csrf.json();
  const { issueDashboardCsrfToken, validateDashboardCsrfToken } =
    await import("../../src/server/authz/csrf.ts");
  const request = new Request(base, { headers: { cookie, "x-omniroute-csrf": issued.token } });
  assert.deepEqual(issued, issueDashboardCsrfToken(request, Date.parse(issued.expiresAt) - 600000));
  assert(validateDashboardCsrfToken(request));
  assert(!validateDashboardCsrfToken(request, Date.parse(issued.expiresAt) + 1000));
  const net = await get("network/info");
  assert.equal(net.localUrl, "http://localhost:" + new URL(base).port + "/v1");
  assert(Array.isArray(net.lanUrls));
  assert.deepEqual(await get("cli-tools/keys"), { keys: [], total: 0 });
  const { GET, PATCH } = await import("../../src/app/api/resilience/route.ts");
  const baseline = await GET();
  assert.equal(baseline.status, 200);
  const { getCallLogFilterOptions } = await import("../../src/lib/usage/callLogFilterOptions.ts");
  const { getDbInstance } = await import("../../src/lib/db/core.ts");
  const refDb = getDbInstance();
  const dbs = [new DatabaseSync(join(data, "storage.sqlite")), refDb];
  // The running native server can still hold a WAL write lock during fixture cleanup.
  dbs[0].exec("PRAGMA busy_timeout = 5000");
  try {
    const { checkWebhook } = await import("../../tests/integration/rust-webhook-test.mjs");
    await checkWebhook({ base, api, cookie, dbs });
    const { checkModelAliases } = await import("../../tests/integration/rust-model-aliases.mjs");
    await checkModelAliases({ base, api, cookie, dbs });
    const { checkSettingsView } = await import("./settings-view.mjs");
    await checkSettingsView({ cookie, api, base, dbs, password });
    const { checkCatalog } = await import("./catalog.mjs");
    await checkCatalog({ base, cookie, api });
    const { checkDiscovery } = await import("./discovery.mjs");
    await checkDiscovery({ base, cookie, dbs });
    const { checkFindings } = await import("./discovery-results.mjs");
    await checkFindings({ api, base, cookie, dbs });
    const { checkConversations } = await import("./conversations.mjs");
    await checkConversations({ api, base, cookie, dbs });
    const { checkProviderStats } = await import("./provider-stats.mjs");
    await checkProviderStats({ base, api, cookie, dbs });
    const { checkConnectionHealth } = await import("./resilience-connections.mjs");
    await checkConnectionHealth({ api, cookie, base, dbs });
    const { checkPurge } = await import("./purge.mjs");
    await checkPurge({ base, api, cookie, dbs, data, reference });
    const { checkHistory } = await import("./history.mjs");
    await checkHistory({ base, api, cookie, dbs });
    const { checkCompressionAnalytics } = await import("./compression-analytics.mjs");
    await checkCompressionAnalytics({ base, api, cookie, dbs });
    const { checkBudgets } = await import("./budgets.mjs");
    await checkBudgets({ base, api, cookie, dbs });
    const { checkModelDiscovery } = await import("./model-discovery.mjs");
    await checkModelDiscovery({ api, base, cookie, dbs });
    const { checkQuota, checkResetHistory } = await import("./quota.mjs");
    await checkQuota({ base, api, cookie, dbs });
    await checkResetHistory({ base, api, cookie, dbs });
    const { checkLogExport } = await import("./log-export.mjs");
    await checkLogExport({ base, api, cookie, dbs });
    const { checkDelivery } = await import("./log-delivery.mjs");
    await checkDelivery({ base, api, cookie, dbs });
    const { checkJobRegistry } = await import("./job-registry.mjs");
    await checkJobRegistry({ base, api, cookie, dbs });
    const { checkMemory } = await import("./memory.mjs");
    await checkMemory({ base, api, cookie, dbs });
    const { checkReasoning } = await import("./reasoning.mjs");
    await checkReasoning({ base, api, cookie, dbs });
    const { checkGamification } = await import("./gamification.mjs");
    await checkGamification({ base, api, cookie, dbs });
    const { checkAvailability } = await import("./quota-availability.mjs");
    await checkAvailability({ api, base, cookie, dbs });
    const { checkTeams } = await import("./teams.mjs");
    await checkTeams({ base, api, cookie, dbs });
    for (const db of dbs) {
      db.exec(`INSERT INTO call_logs (id,timestamp,model,requested_model,provider,account,connection_id,api_key_id,api_key_name)
 VALUES ('fixture1',datetime('now'),'b','a','prov','old','abc','k1','demo'),('fixture2',datetime('now'),'a','-','test','dropped',null,null,null);
 INSERT INTO provider_connections(id,provider,auth_type,name,is_active,created_at,updated_at)
 VALUES('abc','prov','apikey','renamed',1,datetime('now'),datetime('now'));`);
    }
    dbs[0].exec(
      "INSERT INTO a2a_tasks(id,state,skill_id) VALUES('cancel-demo','working','smart-routing')"
    );
    const cancel = await api("a2a/tasks/cancel-demo/cancel", {
      method: "POST",
      headers: { cookie },
    });
    assert.equal(cancel.status, 200);
    const task = (await get("a2a/tasks")).tasks.find((t) => t.id === "cancel-demo");
    assert.deepEqual(task.artifacts, []);
    assert.deepEqual(task.input.messages, []);
    assert.deepEqual(
      task.events.map((e) => e.state),
      ["submitted", "working", "cancelled"]
    );
    const log = await api("compliance/audit-log?target=cancel-demo&limit=1", {
      headers: { cookie },
    });
    assert.equal(log.headers.get("x-page-limit"), "1");
    assert.equal(log.headers.get("x-total-count"), "1");
    const [entry] = await log.json();
    assert.equal(entry.status, "success");
    assert.equal(entry.target, "/api/a2a/tasks/cancel-demo/cancel");
    assert.equal(entry.details.statusCode, 200);
    assert.equal(entry.createdAt, entry.timestamp);
    const filters = await get("usage/call-logs/filters");
    assert.deepEqual(filters, { ...(await getCallLogFilterOptions()), configuredKeys: [] });
  } finally {
    dbs[0].close();
  }
  console.log("CSRF, client keys, network info and log filter options passed");
  assert.deepEqual(await get("resilience"), await baseline.json());
  for (const patch of [
    {
      requestQueue: { requestsPerMinute: 88 },
      providerBreaker: { oauth: { failureThreshold: 9 } },
    },
    { waitForCooldown: { maxRetries: 6 } },
    { defaults: { minTimeBetweenRequests: 150 } },
  ]) {
    const options = {
      method: "PATCH",
      headers: { cookie, "Content-Type": "application/json" },
      body: JSON.stringify(patch),
    };
    const upstream = await PATCH(new Request(base + "/api/resilience", options));
    const native = await api("resilience", options);
    assert.equal(upstream.status, 200, JSON.stringify(patch));
    assert.equal(native.status, upstream.status);
    assert.deepEqual(await native.json(), await upstream.json());
    assert.deepEqual(await get("resilience"), await (await GET()).json());
  }
  console.log("Resilience GET and consecutive PATCH responses match TypeScript");
  for (const [kind, changes] of [
    [
      "param-filters",
      [
        {
          block: ["temperature", "max_tokens"],
          allow: ["temperature"],
          models: { small: { block: ["stream"], allow: ["max_tokens"] } },
          autoLearn: true,
        },
        { allow: ["temperature"] },
      ],
    ],
    [
      "cc-alias",
      [
        { scope: "provider", value: "on" },
        { scope: "model", modelId: "x/y", value: "off" },
        { scope: "model", modelId: "x/y", value: null },
        { scope: "provider", value: null },
      ],
    ],
  ]) {
    const path = "providers/openai/" + kind;
    const handlers = await import("../../src/app/api/providers/[id]/" + kind + "/route.ts");
    async function compare(method, body) {
      const opts = {
        method,
        headers: { cookie, "Content-Type": "application/json" },
        body: JSON.stringify(body),
      };
      const ts = await handlers[method](new Request(base + "/api/" + path, opts), {
        params: Promise.resolve({ id: "openai" }),
      });
      const rust = await api(path, opts);
      assert.equal(ts.status, 200);
      assert.equal(rust.status, ts.status);
      comparedResponses(ts, rust);
      assert.deepEqual(await rust.json(), await ts.json());
    }
    await compare("GET");
    for (const change of changes) {
      await compare("PUT", change);
      await compare("GET");
    }
    if (kind === "param-filters") {
      await compare("DELETE");
      await compare("GET");
    }
  }
  console.log("Provider parameter filters and discovery aliases match TypeScript");
  const { checkJobs } = await import("./jobs.mjs");
  await checkJobs({ base, api, cookie, data, refDb });
  const { checkCooldowns } = await import("./cooldowns.mjs");
  await checkCooldowns({ base, api, cookie, data, refDb });
  const { checkPresets } = await import("./presets.mjs");
  await checkPresets({ base, api, cookie });
  const { checkRadar } = await import("./radar.mjs");
  await checkRadar({ base, api, cookie, data, reference });
  const { checkCompression } = await import("./compression.mjs");
  await checkCompression({ base, api, cookie, data, refDb });
  const { checkFlags } = await import("./flags.mjs");
  await checkFlags({ api, cookie, base });
  const { checkPayload } = await import("./payload.mjs");
  await checkPayload({ base, api, cookie });
  const { checkDatabase } = await import("./database.mjs");
  await checkDatabase({ base, api, cookie, data, reference });
  const { checkInbox } = await import("./inbox.mjs");
  await checkInbox({ base, api, cookie, data, refDb });
  const { checkDeprecated } = await import("./deprecated.mjs");
  await checkDeprecated({ base, api, cookie, data, refDb });
} finally {
  server.kill("SIGTERM");
  await exit;
  await rm(home, { recursive: true, force: true });
}
