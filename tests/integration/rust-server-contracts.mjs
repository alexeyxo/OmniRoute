// Run real HTTP through both production routers on fresh stores. No provider credentials.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import { once } from "node:events";
import { mkdir, mkdtemp, rm, realpath, writeFile } from "node:fs/promises";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { isDeepStrictEqual as equal } from "node:util";
import { paired, registry, trackRust } from "./rust-evidence.mjs";
import projections from "./rust-server-values.mjs";
import { management, editor } from "./rust-server-workflows.mjs";
import { upstream } from "../../rust/tests/stage-one/index.mjs";

const temp = await realpath(await mkdtemp(join(tmpdir(), "omni-contracts-")));
const services = [],
  token = () => randomBytes(32).toString("hex"),
  password = token();
const listen = async (server) => {
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  return server.address().port;
};
let modelReads = 0;
const fixture = createServer(async (req, res) => {
  if (req.url.endsWith("/models")) modelReads++;
  if (req.url === "/v1/chat/completions") {
    let raw = "";
    for await (const chunk of req) raw += chunk;
    if (raw.includes("stream-split-test")) {
      res.writeHead(200, { "Content-Type": "text/event-stream" });
      const event = (delta, finish_reason = null) =>
        "data: " +
        JSON.stringify({
          id: "chatcmpl-split",
          object: "chat.completion.chunk",
          created: 1700000000,
          model: "synthetic",
          choices: [{ index: 0, delta, finish_reason }],
        }) +
        "\r\n\r\n";
      const frame = Buffer.from(event({ role: "assistant", content: "Прив" }));
      const split = frame.indexOf("П") + 1;
      res.write(frame.subarray(0, split));
      await delay(10);
      res.write(frame.subarray(split));
      res.write(event({ content: "ет" }));
      res.write(event({}, "stop"));
      res.end("data: [DONE]\n\n");
      return;
    }
  }
  if (await upstream(req, res)) return;
  if (req.url.endsWith("/audio/speech")) {
    req.resume();
    res.writeHead(200, { "content-type": "audio/mpeg" });
    return res.end("sample");
  }
  if (req.url.endsWith("/audio/transcriptions") || req.url.endsWith("/rerank")) {
    req.resume();
    res.writeHead(200, { "content-type": "application/json" });
    return res.end(
      JSON.stringify(
        req.url.endsWith("rerank")
          ? { results: [{ index: 0, relevance_score: 0.95 }] }
          : { text: "transcript" }
      )
    );
  }
  req.url = "/fixture" + req.url;
  await upstream(req, res);
});
const local = "http://127.0.0.1:" + (await listen(fixture));
async function start(native) {
  const dir = join(temp, native ? "native" : "reference");
  await mkdir(dir);
  const probe = createServer(),
    port = String(await listen(probe));
  await new Promise((done) => probe.close(done));
  const origin = "http://127.0.0.1:" + port;
  const env = {
    PATH: process.env.PATH,
    HOME: dir,
    TMPDIR: dir,
    DATA_DIR: join(dir, "data"),
    HOSTNAME: "127.0.0.1",
    API_HOST: "127.0.0.1",
    PORT: port,
    API_PORT: port,
    OMNIROUTE_UI: resolve("target/dashboard"),
    INITIAL_PASSWORD: password,
    JWT_SECRET: token(),
    STORAGE_ENCRYPTION_KEY: token(),
    REQUIRE_API_KEY: "false",
    NEXT_TELEMETRY_DISABLED: "1",
    ARENA_ELO_SYNC_ENABLED: "false",
    OPENROUTER_PROVIDER_STATS_ENABLED: "false",
    DISABLE_SQLITE_AUTO_BACKUP: "true",
    NODE_ENV: "production",
    FIXTURE_ORIGIN: local,
    OMNIROUTE_OPENROUTER_CATALOG_URL: local + "/fixture/openrouter.ai/api/v1/models",
    OMNIROUTE_BASE_URL: origin,
  };
  if (!native) env.NODE_OPTIONS = '--require="' + resolve("rust/tests/stage-one/fixture.cjs") + '"';
  const cmd = native
    ? [resolve(process.env.RUST_BINARY || "target/debug/omniroute"), "--server"]
    : [process.execPath, resolve(".build/next/standalone/server-ws.mjs")];
  if (process.platform === "darwin")
    cmd.unshift("/usr/bin/sandbox-exec", "-f", resolve("rust/tests/stage-one/network.sb"));
  const child = spawn(cmd[0], cmd.slice(1), { env, cwd: dir, stdio: "ignore" });
  const done = once(child, "exit");
  services.push(async () => {
    if (child.exitCode === null && child.signalCode === null) child.kill();
    await done;
  });
  if (native) trackRust(origin);
  let cookie = "";
  async function request(path, method, body) {
    const headers = method === "OPTIONS" ? { origin } : { cookie };
    if (method === "OPTIONS") headers["access-control-request-method"] = "POST";
    if (body !== undefined && !(body instanceof FormData))
      headers["content-type"] = "application/json";
    const r = await fetch(origin + path, {
      method,
      headers,
      body: body instanceof FormData ? body : JSON.stringify(body),
      redirect: "manual",
      signal: AbortSignal.timeout(12000),
    });
    const mime = r.headers.get("content-type")?.split(";")[0] ?? "";
    const text = await r.text();
    const value = text && mime.includes("json") ? JSON.parse(text) : text;
    if (method === "GET" && ["/api/models/catalog", "/api/models/alias"].includes(path)) {
      assert.match(value.catalogVersion, /^model-metadata-v1:.+$/);
      assert.equal(r.headers.get("x-model-catalog-version"), value.catalogVersion);
    }
    if (method === "POST" && path === "/api/keys" && r.status === 201)
      assert.match(r.headers.get("cache-control"), /no-store/);
    const destination = r.headers.get("location");
    const target = destination && new URL(destination, origin);
    const location =
      target && target.port === port && ["127.0.0.1", "localhost"].includes(target.hostname)
        ? target.pathname + target.search + target.hash
        : destination;
    const cors =
      method === "OPTIONS"
        ? ["origin", "methods", "headers", "credentials"].map((k) =>
            r.headers.get("access-control-allow-" + k)?.replace(origin, "<origin>")
          )
        : null;
    if (path === "/api/auth/login") cookie = r.headers.get("set-cookie")?.split(";")[0];
    return { status: r.status, mime, value, location, cors };
  }
  for (let i = 0; i < 140; i++) {
    assert.equal(child.exitCode, null, "Startup failed " + native);
    const ready = await request("/api/settings/require-login", "GET").catch(() => null);
    if (ready?.status === 200) break;
    await delay(120);
  }
  const auth = await request("/api/auth/login", "POST", { password });
  assert.ok(cookie && auth.status === 200, "login " + native + " " + auth.status);
  return request;
}
const routes = registry();
const type = (x) => (Array.isArray(x) ? "array" : x === null ? "null" : typeof x);
const shape = (x) =>
  type(x) === "object"
    ? Object.fromEntries(
        Object.keys(x)
          .sort()
          .map((k) => [k, type(x[k])])
      )
    : type(x);
const differences = [
  "route,method,ts_status,rust_status,reason,missing_or_changed_fields,extra_fields",
];
const fields = (a, b) =>
  typeof a !== "object"
    ? ""
    : Object.keys(a)
        .filter((k) => /^[a-z][a-zA-Z0-9_.-]{0,63}$/.test(k) && a[k] !== b?.[k])
        .join(" ");
let exact = 0,
  contracts = 0,
  issues = 0;
try {
  const sides = [await start(false), await start(true)];
  // Startup schedules the first quota scan asynchronously. Compare both stores
  // after the scan, including its timestamp in /settings on each side.
  await Promise.all(
    sides.map(async (send) => {
      for (let i = 0; i < 100; i++) {
        const { status, value } = await send("/api/usage/provider-limits", "GET");
        if (status === 200 && Number.isFinite(Date.parse(value.lastAutoSyncAt))) return;
        await delay(150);
      }
      assert.fail("Initial provider limit sync did not finish");
    })
  );
  async function check(method, path, body, projection) {
    const resolveSide = (v, i) => (typeof v === "function" ? v(i) : v);
    const paths = sides.map((_, i) => resolveSide(path, i));
    const row = routes.find((row) => row.regex.test(paths[0].split("?")[0]));
    assert.ok(row?.verbs.includes(method), method + " " + paths[0]);
    const [ts, rs] = await Promise.all(
      sides.map((send, i) => send(paths[i], method, resolveSide(body, i)))
    );
    projection ??= projections[method + " " + row.route];
    const same = equal(ts.value, rs.value);
    const left = projection && ts.status < 300 ? projection(ts.value) : shape(ts.value);
    const right = projection && rs.status < 300 ? projection(rs.value) : shape(rs.value);
    const label = method + " " + row.route;
    if (
      ts.status !== rs.status ||
      ts.status >= 500 ||
      ts.mime !== rs.mime ||
      !equal(shape(ts.value), shape(rs.value)) ||
      ts.location !== rs.location ||
      !equal(ts.cors, rs.cors) ||
      !equal(left, right)
    ) {
      issues++;
      const reason =
        ts.status !== rs.status
          ? "status"
          : ts.status >= 500
            ? "server error"
            : ts.mime !== rs.mime
              ? "media type"
              : ts.location !== rs.location
                ? "redirect"
                : !equal(ts.cors, rs.cors)
                  ? "CORS"
                  : !equal(shape(ts.value), shape(rs.value))
                    ? "schema"
                    : "selected values";
      const a = shape(ts.value),
        b = shape(rs.value);
      differences.push(
        [row.route, method, ts.status, rs.status, reason, fields(a, b), fields(b, a)].join(",")
      );
      paired(method, row.route, rs.status, "different-" + ts.status);
      console.log("DIFF", label, ts.status, rs.status, ts.mime, rs.mime);
    } else {
      const strict = same || Boolean(projection && ts.status < 300 && left !== undefined);
      if (strict) exact++;
      else contracts++;
      paired(method, row.route, rs.status, strict ? "paired" : "shape");
    }

    return [ts.value, rs.value];
  }
  const get = (p, projection) => check("GET", p, undefined, projection);
  const post = (p, b, projection) => check("POST", p, b, projection);
  const put = (p, b, projection) => check("PUT", p, b, projection);
  const del = (p, b) => check("DELETE", p, b);
  for (const row of routes.filter(
    (r) =>
      r.verbs.includes("OPTIONS") && !r.route.includes("CatchAll") && !r.route.includes("embed/")
  )) {
    await check(
      "OPTIONS",
      row.route
        .replace("/[[...slug]]", "")
        .replace(/\[\.\.\.\w+\]/g, "sample")
        .replace(/\[\w+\]/g, "openai")
    );
  }
  for (const path of ["/healthz", "/readyz", "/livez", "/api/v1/models"]) {
    await get(path);
    await check("HEAD", path);
  }
  for (const p of `analytics/diversity cache/entries cli-tools/runtime/codex cli-tools/status health/ping init model-combo-mappings models models/catalog models/openrouter-catalog pricing/models provider-metrics providers/client providers/expiration search/providers search/stats sessions settings/auto-disable-accounts settings/combo-defaults settings/ip-filter settings/memory settings/model-aliases settings/proxies/assignments settings/thinking-budget skills/marketplace synced-available-models tags token-health usage/logs usage/proxy-logs usage/request-logs v1 v1/management/proxies v1/management/proxies/assignments v1/management/proxies/health v1/search v1beta/models`.split(
    " "
  ))
    await get("/api/" + p);
  // Read-only dashboard snapshots, before any fixture mutations.
  for (const p of `a2a/status a2a/tasks acp/agents admin/concurrency admin/proxy-pool-visibility agent-skills agent-skills/coverage analytics/compression auth/csrf auth/sso/config auth/status batches cache cache/stats
cli/tokens cli/whoami cloud/models/alias combos combos/auto combos/builder/options combos/export combos/metrics compliance/audit-log compression/engines compression/language-packs compression/rules context/analytics context/analytics/engine context/caveman/config context/combos context/combos/default context/rtk/config context/rtk/discover context/rtk/filters context/rtk/learn conversations db-backups db/health discovery/results files free-models free-provider-rankings free-tier/summary
gamification/anomalies gamification/badges gamification/badges/earned gamification/leaderboard gamification/level gamification/notifications gamification/servers headroom/status health/degradation jobs key-templates keys keys/groups log-export/destinations log-export/status log-export/types logs/console logs/detail mcp/audit mcp/audit/stats mcp/status mcp/tools memory memory/embedding-providers memory/engine-status memory/health memory/rerank-providers modality-bridge/video/drilldown modality-bridge/video/runtime model-capability-overrides models/alias models/new monitoring/compression monitoring/health monitoring/model-health omniroute/status openapi/spec playground/presets policies pricing pricing/defaults pricing/sync provider-models provider-nodes provider-stats providers providers/deprecated providers/health-autopilot providers/health-matrix providers/quota-windows quota/groups quota/plans quota/pools quota/preview radar/catalog radar/intel radar/local-model-state radar/offers radar/promotions radar/referrals radar/settings radar/status rate-limits relay/tokens resilience resilience/connections resilience/cooldowns resilience/model-cooldowns
settings settings/background-degradation settings/banked-reset-auto/history settings/cache-config settings/cache-config/embedding-options settings/cache-metrics settings/checkin settings/compression settings/compression/mcp-accessibility settings/compression/rules settings/compression/run-telemetry settings/database settings/database/vacuum settings/feature-flags settings/openrouter-routing settings/payload-rules settings/proxies/health settings/proxies/pool/egress-observation settings/proxies/pool/uniform-egress settings/proxy settings/qdrant settings/qdrant/embedding-models settings/reasoning-routing-rules settings/require-login settings/system-prompt settings/task-routing skills skills/executions storage/health sync/initialize system/metrics system/version teams telemetry/summary translator/history
usage/analytics usage/availability usage/budget usage/budget/bulk usage/by-run usage/cache-health usage/call-logs usage/call-logs/filters usage/combo-forecast usage/combo-health usage/combo-health-autopilot usage/combo-health-dashboard usage/combo-scoring-inspector usage/history usage/key-quota usage/local-summary usage/model-latency-stats usage/om-usage usage/provider-limits usage/quota usage/requests-by-provider-date usage/token-limits usage/utilization
v1/batches v1/embeddings v1/files v1/images/generations v1/me/sessions v1/me/status v1/me/usage v1/models/health v1/models/query v1/multimodal-embeddings v1/music/generations v1/quotas/check v1/registered-keys v1/search/analytics v1/video-bridge/drilldown v1/videos/generations version-manager/status webhooks`.split(
    /\s+/
  ))
    await get("/api/" + p);
  for (const p of [
    "cache/entries?model=empty",
    "cache",
    "monitoring/health",
    "pricing/sync",
    "settings/lkgp-cache",
    "usage/proxy-logs",
  ])
    await del("/api/" + p);
  const acp = "/api/acp/agents";
  await post(
    acp,
    {
      id: "omni-test",
      name: "Local agent",
      binary: "omniroute-nonexistent-fixture",
      versionCommand: "omniroute-nonexistent-fixture --version",
    },
    (v) => v.added?.id
  );
  assert((await get(acp, (v) => v.summary.custom)).every((v) => v.summary.custom === 1));
  await del(acp + "?id=omni-test");
  assert((await get(acp, (v) => v.summary.custom)).every((v) => v.summary.custom === 0));
  await del("/api/cache/stats");
  for (const name of ["task-routing", "background-degradation"]) {
    const path = "/api/settings/" + name;
    await put(path, { enabled: true }, (v) => v.enabled);
    assert((await get(path, (v) => v.enabled)).every((v) => v.enabled === true));
    await post(path, { action: "reset-stats" }, (v) => v.stats?.detected);
    await put(path, { enabled: false }, (v) => v.enabled);
  }
  for (const path of ["health", "query", "bench/synthetic"])
    await check("HEAD", "/api/v1/models/" + path);
  await put("/api/settings/ip-filter", { enabled: false, blacklist: ["192.0.2.10"] });
  await check("PATCH", "/api/pricing", { bench: { synthetic: { input: 1, output: 2 } } });
  await del("/api/pricing?provider=bench&model=synthetic");
  await post("/api/translator/detect", { body: { messages: [{ role: "user", content: "hi" }] } });
  await post(
    "/api/translator/translate",
    {
      body: { model: "bench/synthetic", messages: [{ role: "user", content: "hi" }] },
      step: "direct",
      targetFormat: "claude",
    },
    (v) => v.result?.messages
  );
  const retention = { keepLatest: 6, retentionDays: 4 };
  await check("PATCH", "/api/db-backups", retention);
  const health = await get("/api/storage/health", (v) => v.backupRetention);
  for (const v of health) assert.deepEqual(v.backupRetention, { maxFiles: 6, days: 4 });
  for (const method of ["GET", "POST"]) await check(method, "/api/rate-limit?provider=bench");
  for (const [name, fields] of Object.entries({
    "auto-disable-accounts": { enabled: true, threshold: 4, scope: "subscription" },
    memory: {
      enabled: true,
      maxTokens: 321,
      retentionDays: 7,
      strategy: "recent",
      customBaseUrl: local + "/v1/",
      customModelId: " vec ",
      embeddingSource: "static",
      vectorStore: "sqlite-vec",
      fallbackBackends: ["sqlite"],
      backendConfigs: { sqlite: { enabled: true } },
    },
    "thinking-budget": { mode: "custom", customBudget: 512, effortLevel: "low" },
  })) {
    await put("/api/settings/" + name, fields);
    await get("/api/settings/" + name);
  }
  await check("PATCH", "/api/settings/combo-defaults", {
    comboDefaults: { strategy: "round-robin", maxRetries: 2 },
  });
  await get("/api/settings/combo-defaults");
  const alias = "/api/settings/model-aliases";
  await put(alias, { aliases: { legacy: "bench/synthetic" } });
  await post(alias, { from: "old", to: "bench/other" });
  await del(alias, { from: "old" });
  await get(alias);
  await post("/api/settings/require-login", { requireLogin: true });
  const chains = "/api/fallback/chains";
  await post(chains, {
    model: "paired",
    chain: [{ provider: "bench", priority: 1, enabled: true }],
  });
  await get(chains);
  await del(chains, { model: "paired" });
  await post("/api/policies", { action: "unlock", identifier: "fixture" });
  await post("/api/pricing/sync", { sources: ["invalid"], dryRun: true });
  await post("/api/skills/marketplace/install", {});
  await post("/api/resilience/reset", {});
  await post("/api/providers/validate", {});
  await post("/api/translator/send", {});
  await post("/api/provider-nodes/validate", { baseUrl: local + "/v1", apiKey: "test-only" });

  const nodes = await post("/api/provider-nodes", {
    name: "Bench",
    prefix: "bench",
    apiType: "chat",
    baseUrl: local + "/v1",
  });
  const node = (i) => nodes[i].node.id;
  const providers = await post("/api/providers", (i) => ({
    provider: node(i),
    apiKey: "test-only",
    name: "Mock",
  }));
  const id = (i) => providers[i].connection.id;
  const providerPath = (i) => "/api/providers/" + id(i);
  await get(providerPath, (v) => v.connection.name);
  await put(providerPath, { name: "Renamed" });
  assert(
    (await get(providerPath, (v) => v.connection.name)).every(
      (v) => v.connection.name === "Renamed"
    )
  );
  await check("PATCH", providerPath, { isActive: true });
  const readsBefore = modelReads;
  const localModels = await get(
    (i) => providerPath(i) + "/models",
    (v) => [v.source, v.intentional, v.warning, v.models]
  );
  assert.equal(modelReads, readsBefore);
  localModels.forEach((v, i) => {
    assert.equal(v.connectionId, id(i));
    assert.equal(v.provider, node(i));
    assert.deepEqual(v.models, []);
  });
  await post(
    (i) => providerPath(i) + "/test",
    {},
    (v) => [v.valid, v.warning, v.diagnosis, v.statusCode, v.refreshed]
  );
  for (const first of [true, false]) {
    const changes = await post(
      (i) => providerPath(i) + "/sync-models",
      {},
      ({ provider, ...rest }) => rest
    );
    for (const [i, v] of changes.entries()) {
      assert.equal(v.provider, node(i));
      assert.equal(v.syncedModels, 1);
      if (first) assert.equal(v.importedModels[0].id, "example/model");
      assert.equal(v.importedCount, Number(first));
      assert.equal(v.logged, first);
    }
  }
  await post("/api/providers/test-batch", { mode: "all" });
  await post((i) => "/api/providers/" + id(i) + "/refresh", {});
  await post("/api/rate-limits", (i) => ({ connectionId: id(i), enabled: false }));
  await post("/api/provider-models", (i) => ({
    provider: node(i),
    modelId: "vec",
    supportedEndpoints: ["embeddings"],
  }));
  await put(
    "/api/provider-models",
    (i) => ({ provider: node(i), modelId: "vec", modelName: "Vector" }),
    (v) => [v.model.id, v.model.name, v.model.supportedEndpoints]
  );
  await check("PATCH", (i) => "/api/provider-models?provider=" + node(i), {
    modelIds: ["vec"],
    isHidden: true,
  });
  const createdKey = ({ key, id, machineId, ...settings }) => {
    assert.ok(key && id && machineId);
    return settings;
  };
  const keys = await post("/api/keys", { name: "fixture" }, createdKey);
  const keyPath = (i) => "/api/keys/" + keys[i].id;
  for (const item of [
    ...(await get(keyPath)),
    ...(await get("/api/keys")).flatMap((v) => v.keys),
  ]) {
    assert(!("keyHash" in item || "keyPrefix" in item));
    assert(!keys.some((k) => k.key === item.key));
  }
  await get((i) => keyPath(i) + "/devices");
  const changed = await check("PATCH", keyPath, { name: "edited", allowedModels: ["bench/*"] });
  for (const result of changed) {
    assert.equal(result.name, "edited");
    assert.deepEqual(result.allowedModels, ["bench/*"]);
    assert(!("key" in result));
  }
  for (const p of ["/api/settings/proxies", "/api/v1/management/proxies"]) {
    const proxies = await post(p, {
      type: "http",
      name: "test-local",
      host: "127.0.0.1",
      port: 19567,
    });
    await check("PATCH", p, (i) => ({ id: proxies[i].id, name: "updated" }));
    await get(p);
    await put(p + "/assignments", (i) => ({
      scope: "account",
      scopeId: id(i),
      proxyId: proxies[i].id,
    }));
    await put(p + "/bulk-assign", (i) => ({ scope: "account", scopeIds: [id(i)], proxyId: null }));
    await del((i) => p + "?id=" + proxies[i].id);
  }
  for (const [type, ref] of [
    ["accounts", id],
    ["providers", node],
  ]) {
    const path = (i) => "/api/v1/" + type + "/" + ref(i) + "/limits";
    await put(path, { maxActiveKeys: 2 });
    assert(
      (await get(path, (v) => v.limits.maxActiveKeys)).every((v) => v.limits.maxActiveKeys === 2)
    );
  }
  const reg = await post("/api/v1/registered-keys", (i) => ({
    name: "tester",
    provider: node(i),
    idempotencyKey: "local",
    hourlyBudget: 1,
  }));
  const regPath = (i) => "/api/v1/registered-keys/" + reg[i].keyId;
  await get(regPath, (v) => [v.key.name, v.key.hourlyBudget]);
  await post((i) => regPath(i) + "/revoke", {});
  await del(regPath);
  const hook = await post("/api/webhooks", {
    url: "https://example.org/hook",
    description: "local",
    events: ["test.ping"],
  });
  const hookPath = (i) => "/api/webhooks/" + hook[i].webhook.id;
  await get(hookPath, (v) => v.webhook.description);
  await put(hookPath, { description: "updated" }, (v) => v.webhook.description);
  assert(
    (await get(hookPath, (v) => v.webhook.description)).every(
      (v) => v.webhook.description === "updated"
    )
  );
  const skill = await post("/api/skills/install", {
    name: "file_read",
    version: "1.0.0",
    description: "local",
    schema: {},
    handlerCode: "file_read",
  });
  await put((i) => "/api/skills/" + skill[i].id, { enabled: false });
  await get("/api/skills?q=file_read&mode=off&limit=1");
  await get("/api/skills/executions?page=2&limit=1&apiKeyId=absent");
  const model = "bench/synthetic",
    messages = [{ role: "user", content: "local fixture" }];
  const chat = await post(
    "/api/v1/chat/completions",
    { model, messages, stream: false },
    (v) => v.choices?.[0]?.message?.content
  );
  assert(chat.every((v) => v.choices?.[0]?.message?.content === "fixture"));
  const reply = await post(
    "/api/v1/responses",
    { model, input: "local reply", stream: false },
    (v) => v
  );
  for (const v of reply) {
    assert.equal(v.output_text, "fixture");
    assert.equal(v.output[0].content[0].text, "fixture");
    assert.equal(v.usage.total_tokens, 3);
  }
  const deltas = (raw) =>
    raw
      .split(/\r?\n/)
      .filter((s) => s.startsWith("data:") && !s.includes("[DONE]"))
      .map((s) => JSON.parse(s.slice(5)))
      .filter((e) => e.type === "response.output_text.delta")
      .map((e) => e.delta)
      .join("");
  const streams = await post(
    "/api/v1/responses",
    { model, input: "stream-split-test", stream: true },
    deltas
  );
  for (const stream of streams) {
    assert.equal(deltas(stream), "Привет");
    assert.match(stream, /response\.completed/);
  }
  await editor({ get, post, keys, model, messages });
  const combo = await post("/api/combos", { name: "paired", models: [model] });
  await post(
    "/api/combos/reorder",
    (i) => ({ comboIds: [combo[i].id] }),
    (v) => v.combos.map((c) => c.name)
  );
  await post("/api/combos/test", { comboName: "paired" });
  const mapping = await post("/api/model-combo-mappings", (i) => ({
    pattern: "pair-*",
    comboId: combo[i].id,
  }));
  const mapPath = (i) => "/api/model-combo-mappings/" + mapping[i].mapping.id;
  await get(mapPath, (v) => v.mapping.pattern);
  await put(mapPath, { pattern: "changed-*" }, (v) => v.mapping.pattern);
  assert(
    (await get(mapPath, (v) => v.mapping.pattern)).every((v) => v.mapping.pattern === "changed-*")
  );
  for (const [path, fields] of Object.entries({
    "audio/speech": { input: "local sample", voice: "test" },
    rerank: { query: "one", documents: ["first", "second"], top_n: 1 },
    "images/generations": { prompt: " " },
    "videos/generations": {},
    "music/generations": { prompt: "" },
    embeddings: { input: "fixture" },
    moderations: { input: [] },
    search: { query: "" },
    "providers/bench/embeddings": { input: "fixture" },
    "providers/bench/images/generations": { prompt: " " },
    "providers/bench/chat/completions": { messages, stream: false },
    "api/chat": { messages, stream: false },
    completions: { prompt: "hello", stream: false },
    messages: { messages, max_tokens: 16, stream: false },
    "messages/count_tokens": { messages },
  }))
    await post("/api/v1/" + path, { model, ...fields });
  await post("/api/v1/audio/transcriptions", () => {
    const f = new FormData();
    f.append("model", model);
    f.append("file", new Blob(["sample"], { type: "audio/wav" }), "sample.wav");
    return f;
  });
  const counted = await post(
    "/api/v1/messages/count_tokens",
    {
      model,
      messages: [
        { role: "user", content: "abc" },
        {
          role: "assistant",
          content: [
            { type: "text", text: "😀" },
            { type: "image", source: { type: "base64", media_type: "image/png", data: "AQ==" } },
          ],
        },
      ],
    },
    (v) => v
  );
  assert.deepEqual(counted, [
    { input_tokens: 3, source: "local" },
    { input_tokens: 3, source: "local" },
  ]);
  const tokens = "/api/v1beta/models/bench/synthetic:countTokens";
  await post(
    tokens,
    { contents: [{ role: "user", parts: [{ text: "sample" }] }] },
    (v) => v.totalTokens
  );
  await post(
    tokens,
    {
      generateContentRequest: {
        systemInstruction: { parts: [{ text: "test" }] },
        contents: [
          {
            parts: [
              { text: "Привет" },
              { inlineData: { mimeType: "image/jpeg", data: "AQ==" } },
              { functionCall: { name: "test", args: { a: 1 } } },
            ],
          },
        ],
      },
    },
    (v) => v.totalTokens
  );
  await post(
    "/api/v1/messages/count_tokens",
    {
      model,
      system: "Be concise",
      messages: [
        {
          role: "user",
          content: [
            { type: "text", text: "Привет" },
            { type: "tool_result", tool_use_id: "tool", content: "hello" },
          ],
        },
      ],
    },
    (v) => v
  );
  await post(
    "/api/v1beta/models/bench/synthetic:generateContent",
    { contents: [{ role: "user", parts: [{ text: "hello" }] }] },
    (v) => v.candidates[0].content.parts[0].text
  );
  await put((i) => "/api/provider-nodes/" + node(i), {
    name: "Changed provider",
    prefix: "bench",
    apiType: "chat",
    baseUrl: local + "/v1",
  });
  await get(
    (i) => "/api/combos/" + combo[i].id,
    (v) => v.name
  );
  await put((i) => "/api/combos/" + combo[i].id, {
    description: "updated",
    name: "paired",
    models: [model],
  });
  await del(mapPath);
  await del((i) => "/api/combos/" + combo[i].id);
  await del((i) => "/api/skills/" + skill[i].id);
  await del(hookPath);
  const deleted = await del(keyPath);
  assert.deepEqual(deleted[1], deleted[0]);
  await del((i) => "/api/provider-models?provider=" + encodeURIComponent(node(i)) + "&model=vec");
  await del(providerPath);
  await del((i) => "/api/provider-nodes/" + node(i));
  const system = "/api/settings/system-prompt";
  await put(system, { enabled: true, prompt: "legacy" }, (v) => v);
  await put(system, { prefixPrompt: "first", suffixPrompt: "last" }, (v) => v);
  await get(system, (v) => v);
  for (const p of [
    "/.well-known/agent.json",
    "/.well-known/agent-card.json",
    "/api/network/info",
    "/api/logs/export?hours=6&type=proxy-logs",
    "/api/settings/models-dev?action=status",
    "/api/settings/export-json",
    "/api/cli-tools/keys",
    "/api/cli-tools/openclaw/auto-order",
    "/api/cli-tools/backups",
    "/api/auth/oidc/login",
    "/api/auth/oidc/callback",
  ])
    await get(p);
  await management({ get, post, put, del, check });
  await post("/api/auth/logout", {});
  await writeFile("target/server-differences.csv", differences.join("\n") + "\n");
  console.log({ exact, contracts, issues });
  if (process.argv.includes("--strict")) assert.equal(issues, 0);
} finally {
  await Promise.all(services.map((stop) => stop()));
  fixture.closeAllConnections();
  fixture.close();
  await rm(temp, { recursive: true, force: true });
}
