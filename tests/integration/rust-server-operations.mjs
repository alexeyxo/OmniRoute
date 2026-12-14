import { DatabaseSync } from "node:sqlite";
import { mkdir, writeFile } from "node:fs/promises";
import { join } from "node:path";
import assert from "node:assert/strict";

export async function exerciseOperations(ctx) {
  const {
    api,
    get,
    post,
    put,
    send,
    group,
    node,
    connection,
    checks,
    home,
    base,
    test,
    observations,
  } = ctx;
  const model = "bench/synthetic",
    providerId = node.id,
    connectionId = connection.id,
    modelId = "synthetic";
  await group("MCP SSE", async () => {
    await api(
      "PATCH",
      "settings",
      { mcpEnabled: true, mcpTransport: "sse" },
      { mcpTransport: "sse" }
    );
    const path = "/api/mcp/sse";
    const rpc = {
      id: 41,
      method: "initialize",
      jsonrpc: "2.0",
      params: {
        protocolVersion: "2025-03-26",
        capabilities: {},
        clientInfo: { name: "fixture", version: "1" },
      },
    };
    const headers = {
      cookie: ctx.cookie,
      accept: "application/json, text/event-stream",
      "content-type": "application/json",
    };
    const init = await fetch(base + path, {
      method: "POST",
      headers,
      body: JSON.stringify(rpc),
      signal: AbortSignal.timeout(5000),
    });
    const session = init.headers.get("mcp-session-id");
    const frames = (await init.text()).split(/\r?\n/).filter((l) => l.startsWith("data:"));
    test(session && frames.length === 1 && init.ok, "MCP SSE session");
    const packet = JSON.parse(frames[0].slice(5));
    test(packet.id === 41 && packet.result?.capabilities?.tools, "MCP SSE capabilities");
    checks.push({
      action: "POST " + path,
      status: init.status,
      fields: ["session", "id", "tools"],
    });
    const live = fetch(base + path, {
      headers: { ...headers, "mcp-session-id": session, accept: "text/event-stream" },
      signal: AbortSignal.timeout(6000),
    }).catch((e) => e);
    await new Promise((done) => setTimeout(done, 350));
    await post("mcp/restart", {}, { status: "restarted", enabled: true, transport: "sse" });
    const r = await live;
    test(
      r.status === 200 && r.headers.get("content-type")?.startsWith("text/event-stream"),
      "open SSE stream"
    );
    checks.push({ action: "GET " + path, status: r.status, fields: ["text/event-stream"] });
    await r.body?.cancel();
    await api(
      "PATCH",
      "settings",
      { mcpEnabled: false, mcpTransport: "stdio" },
      { mcpEnabled: false }
    );
  });
  await group("cleanup", async () => {
    await api("DELETE", "db-backups", { keepLatest: 1 }, { cleaned: true, keepLatest: 1 });
    await put("settings", { usageTokenBuffer: 32 }, { usageTokenBuffer: 32 });
    await get("settings", { usageTokenBuffer: 32 });
    await api("DELETE", "settings/cache-metrics", undefined, {
      totalRequests: 0,
      estimated: false,
    });
    await api(
      "PATCH",
      "resilience",
      { requestQueue: { requestsPerMinute: 88 } },
      { "requestQueue.requestsPerMinute": 88 }
    );
    await get("resilience", { "requestQueue.requestsPerMinute": 88 });
    await post(
      "admin/concurrency?action=reset-semaphores",
      {},
      { ok: true, action: "reset-semaphores" }
    );
  });
  await group("catalog", async () => {
    await put(
      "models",
      { model: "local-test", alias: model },
      { success: true, model: "local-test", alias: model }
    );
    await get("models/alias", { "aliases.local-test": model });
    await get("settings/model-aliases", { "builtIn.gemini-pro": "gemini-2.5-pro" });
    await get("tags", { "models.0.name": "llama3.2", "models.1.name": "qwen2.5" });
    for (const p of ["search/providers", "v1/search"]) {
      const result = await get(p, { "data.0.id": "serper-search" });
      for (const row of result.data) {
        assert.ok(Number.isSafeInteger(row.created));
        delete row.created;
      }
      observations[p] = result;
    }
  });
  await group("provider limits", async () => {
    await post(
      "usage/provider-limits",
      {},
      { intervalMinutes: 70, errors: {}, failed: 0, total: 0, succeeded: 0, caches: {} }
    );
    await post(
      "providers/validate",
      { provider: providerId, apiKey: "test-only" },
      {
        valid: true,
        error: null,
        method: "models_endpoint",
        warning: null,
        capabilities: null,
        providerSpecificData: null,
      }
    );
  });
  const { key, id } = await post(
    "keys",
    { name: "fixture", scopes: ["self:usage"], allowUsageCommand: true },
    { name: "fixture" }
  );
  test(key && id, "new test key");
  const bearer = (token) => ({ authorization: "Bearer " + token, cookie: "" });
  const mine = (p, fields, t) => api("GET", p, undefined, fields, 200, t, bearer(key));
  await group("launch", async () => {
    await mine("launch/capabilities", {
      version: 1,
      "sessions.tokenPrefix": "olx_",
      "view.maxIds": 5000,
    });
    await mine("launch/providers", {
      providers: [{ id: "bench", prefixes: ["bench"] }],
      prefixes: ["bench"],
    });
    const s = await api(
      "POST",
      "launch/sessions",
      { tool: "test", ttlSec: 120 },
      { toolId: "test" },
      201,
      undefined,
      bearer(key)
    );
    assert.match(s.token, /^olx_/);
    const p = "launch/sessions/" + s.sessionId,
      t = "/api/launch/sessions/[id]";
    await api("PATCH", p, { heartbeat: true }, { sessionId: s.sessionId }, 200, t, bearer(s.token));
    await api(
      "GET",
      p + "/usage",
      undefined,
      { sessionTag: s.sessionTag, sessionId: s.sessionId },
      200,
      t + "/usage",
      bearer(s.token)
    );
    await api(
      "DELETE",
      p,
      undefined,
      { sessionId: s.sessionId, revoked: true },
      200,
      t,
      bearer(key)
    );
    await api("GET", p + "/usage", undefined, {}, 401, t + "/usage", bearer(s.token));
  });
  await group("self", async () => {
    await mine("v1/me/status", { "apiKey.name": "fixture", "apiKey.id": id });
    await mine("v1/me/sessions", { sessions: [], total: 0, limit: 20, offset: 0 });
    await mine("v1/me/usage?range=7d", { range: "7d" });
  });
  await group("model tests", async () => {
    await post(
      "models/test",
      { providerId, connectionId, modelId },
      { status: "ok", responseText: "fixture" }
    );
    await post(
      "models/test-all",
      { providerId, connectionId, modelIds: [modelId] },
      { "results.synthetic.status": "ok", "results.synthetic.responseText": "fixture" }
    );
    await post(
      "models/probe",
      { targets: [{ connectionId, model }] },
      {
        "results.0.connectionId": connectionId,
        "results.0.model": model,
        "results.0.capabilities.chat.verdict": "answered",
      }
    );
  });
  await group("message", async () => {
    const p = "providers/" + connectionId + "/test-message",
      t = "/api/providers/[id]/test-message";
    await put(p, { modelId }, {}, t);
    await post(p, {}, { responseText: "fixture" }, t);
  });
  await group("validation", async () => {
    await api(
      "POST",
      "provider-models/validate-and-add",
      { provider: providerId, connectionId, modelId, allowInference: true },
      { persistenceVerified: true },
      201
    );
  });
  await group("new reports", async () => {
    await get("usage/combo-health?range=24h", { timeRange: "24h", combos: [] });
    await get("usage/utilization?range=24h", { timeRange: "24h" });
    await get("usage/provider-window-costs?provider=openai", {
      provider: "openai",
      totalCostUsd: 0,
    });
    await get("system/env/repair", { available: false, created: false, added: 0, missingKeys: [] });
  });
  await group("editor", async () => {
    for (const segment of ["", "raw/"]) {
      const p = "v1/vscode/" + segment;
      await post(
        p + key + "/api/show",
        { name: model },
        { model },
        "/api/" + p + "[token]/api/show"
      );
    }
  });
  await group("combo editor", async () => {
    await post("combos", { name: "editor-check", models: [{ kind: "model", model }] });
    await post(
      "v1/vscode/combos/" + key + "/api/show",
      { model: "editor-check" },
      { "details.format": "omniroute-combo" },
      "/api/v1/vscode/combos/[token]/[[...slug]]"
    );
  });
  await group("Hermes settings", async () => {
    await post(
      "cli-tools/hermes-agent-settings",
      {
        baseUrl: base,
        apiKey: key,
        selections: [
          { role: "default", model },
          { role: "delegation", model },
          { role: "vision", model },
        ],
      },
      { success: true }
    );
    await get("cli-tools/hermes-agent-settings", {
      roles: Object.fromEntries(
        ["default", "delegation", "vision"].map((role) => [role, { model, provider: "omniroute" }])
      ),
    });
  });
  await group("more CLI", async () => {
    const body = { toolId: "claude", model, baseUrl: base, apiKey: key, dryRun: true };
    const safe = await post("cli-tools/apply", body, { dryRun: true });
    test(safe.content && !JSON.stringify(safe).includes(key), "unredacted dry run");
    const why = "cli-tools/whycodes-settings";
    await post(why, { model, baseUrl: base, apiKey: key }, { success: true });
    const saved = await get(why, { hasOmniRoute: true });
    test(!JSON.stringify(saved).includes(key), "unredacted settings");
    // Simulate a fresh installation, including the database created by OMP on first run.
    const dir = join(home, ".omp/agent");
    await mkdir(dir, { recursive: true });
    const ompDb = new DatabaseSync(join(dir, "agent.db"));
    try {
      ompDb.exec(
        "CREATE TABLE auth_credentials(provider TEXT,credential_type TEXT,data TEXT,disabled_cause TEXT,identity_key TEXT,created_at INTEGER,updated_at INTEGER)"
      );
    } finally {
      ompDb.close();
    }
    const omp = "cli-tools/omp-settings";
    await post(omp, { baseUrl: base, roles: { default: model } }, { success: true });
    await get(omp, { "config.modelRoles.default": model });
    await api("DELETE", omp, undefined, { success: true });
  });
  await group("tokens", async () => {
    const linked = await api(
      "POST",
      "cli/connect",
      { password: send.password },
      { scope: "admin" },
      200,
      undefined,
      { cookie: "" }
    );
    test(linked.token.startsWith("oma_live_"), "CLI access token");
    const cli = await post(
      "cli/tokens",
      { name: "viewer", scope: "read" },
      { name: "viewer", scope: "read" }
    );
    test(cli.id, "missing CLI token");
    const relay = await post("relay/tokens", { name: "temporary" }, { name: "temporary" });
    test(
      relay.rawToken?.startsWith("relay_") &&
        relay.tokenPrefix === "rl_" + relay.rawToken.slice(6, 14),
      "relay token prefix"
    );
  });
  await group("usage command", async () => {
    await mine("usage/om-usage?format=json", { allowed: true });
  });
  await group("CLI status", async () => {
    const runtime = await get("cli-tools/detect");
    test(
      runtime.tools.some((t) => t.installed && t.id === "claude"),
      "Claude not detected"
    );
    checks.at(-1).fields = ["tools.claude.installed"];
    await get("cli-tools/all-statuses", {
      "claude.detection.installed": true,
      "codex.detection.installed": true,
    });
  });
  await group("runtime", async () => {
    const runtime = await get("modality-bridge/video/runtime");
    test(typeof runtime.available === "boolean", "runtime availability");
    observations.runtime = {
      available: runtime.available,
      ffmpeg: runtime.ffmpegVersion,
      ffprobe: runtime.ffprobeVersion,
    };
    checks.at(-1).fields = ["available", "ffmpegVersion", "ffprobeVersion"];
  });
  await group("key lifecycle", async () => {
    await get("keys/" + id + "/reveal", { key }, "/api/keys/[id]/reveal");
    const row = {
      id: crypto.randomUUID(),
      key: "sk-" + crypto.randomUUID(),
      name: "stage",
      allowedModels: ["demo"],
      noLog: true,
      dailyUsageLimitUsd: 3,
    };
    const saved = await api("POST", "keys/import", row, { id: row.id, name: "stage" }, 201);
    test(!JSON.stringify(saved).includes(row.key), "import secret returned");
    await api(
      "POST",
      "keys/import",
      { ...row, name: "ignored" },
      { id: row.id, name: "stage" },
      200
    );
  });
  await group("key revocation", async () => {
    const p = "v1/registered-keys";
    const { keyId } = await post(p, {
      name: "tester",
      provider: node.id,
      idempotencyKey: "fresh",
      hourlyBudget: 1,
    });
    await api(
      "DELETE",
      p + "/" + keyId,
      undefined,
      { success: true, id: keyId },
      200,
      "/api/" + p + "/[id]"
    );
  });
  await group("compression", async () => {
    await post(
      "compression/preview",
      { messages: [{ role: "user", content: "hello world" }] },
      { original: "user: hello world" }
    );
  });
  await group("cli config", async () => {
    const preview = await post("cli-tools/config", {
      toolId: "claude",
      model,
      baseUrl: base,
      apiKey: key,
    });
    test(
      preview.configPath && preview.content && !JSON.stringify(preview).includes(key),
      "unredacted preview"
    );
    checks.at(-1).fields = ["configPath", "redacted"];
    const all = await api("GET", "cli-tools/config", undefined, {}, 200, undefined, {
      "x-omniroute-config-api-key": key,
    });
    test(
      all.configs?.some((c) => c.success) && !JSON.stringify(all).includes(key),
      "batch redaction"
    );
    checks.at(-1).fields = ["configs", "redacted"];
  });
  await group("webhook", async () => {
    const { webhook } = await post("webhooks", {
      url: "https://example.org/hook",
      description: "local",
      events: ["test.ping"],
    });
    await get(
      "webhooks/" + webhook.id + "/deliveries",
      { deliveries: [] },
      "/api/webhooks/[id]/deliveries"
    );
  });
  await group("subscriptions", async () => {
    const p = "v1/management/proxy-subscriptions",
      v = { name: "fixture", url: "https://example.invalid/list" };
    const sub = await post(p, v, v);
    await get(p + "/" + sub.id, { ...v, id: sub.id }, "/api/" + p + "/[id]");
  });
  await group("legacy", async () => {
    for (const [method, tail] of [
      ["GET", ""],
      ["POST", ""],
      ["DELETE", ""],
      ["POST", "/rotate"],
    ]) {
      const path = "/api/settings/oneproxy" + tail;
      const { status, location } = await send(path, method);
      assert.equal(status, 308);
      assert.equal(location, "/api/settings/free-proxies" + (method === "POST" ? "/sync" : ""));
      checks.push({ action: method + " " + path, status, fields: ["location"] });
    }
  });
  await group("proxies", async () => {
    await post("settings/proxies/migrate", { force: false }, { migrated: 0, skipped: false });
    const p = "settings/proxies/bulk-import",
      v = { items: [{ name: "fixture", type: "http", host: "localhost", port: 3128 }] };
    const { results } = await post(p, v, { created: 1, failed: 0 });
    await post(p, v, { updated: 1, failed: 0 });
    const pool = "settings/proxies/pool",
      body = { scope: "global", proxyId: results[0].id };
    await put(pool, body);
    await get(pool + "?scope=global", { "members.0.proxyId": body.proxyId });
    await get("admin/proxy-pool-visibility?scope=global", {
      "members.0.display": "http://localhost:3128",
    });
    await api("DELETE", pool, body);
  });
  await group("plugins", async () => {
    const path = join(home, ".omniroute/plugin-sources/demo");
    await mkdir(path, { recursive: true });
    await writeFile(
      join(path, "plugin.json"),
      JSON.stringify({
        name: "demo",
        version: "1.0.0",
        configSchema: { limit: { type: "number", min: 1, max: 5 } },
      })
    );
    await writeFile(join(path, "index.js"), "module.exports = {};");
    const p = "plugins/demo",
      t = "/api/plugins/[name]";
    await api("POST", "plugins", { path }, { "plugin.name": "demo" }, 201);
    await get(p, { "plugin.enabled": false, "plugin.name": "demo" }, t);
    await put(
      p + "/config",
      { config: { limit: 3 } },
      { success: true, "config.limit": 3 },
      t + "/config"
    );
    await get(p + "/config", { "config.limit": 3 }, t + "/config");
    await api("DELETE", p, undefined, { success: true }, 200, t);
    await api("GET", p, undefined, {}, 404, t);
  });
  await group("Conductor", async () => {
    await post("conductor/ask", { message: "help" }, { text: "reply", pending: null });
    await api(
      "POST",
      "conductor/tasks",
      { repoUrl: "local", prompt: "task", model: "M" },
      { task_id: "leaf" },
      201
    );
    await get("conductor/tasks/leaf", { prompt: "task" }, "/api/conductor/tasks/[id]");
    await post("conductor/tasks/leaf/cancel", {}, { ok: true }, "/api/conductor/tasks/[id]/cancel");
    await api(
      "POST",
      "a2a/tasks",
      {
        messages: [{ role: "user", content: "test" }],
        metadata: { conductor: { repo: { url: "https://example.org/demo.git" } } },
      },
      { conductor_task_id: "leaf", state: "submitted" },
      201
    );
  });
  await group("metrics", async () => {
    const report = await send("/metrics", "GET", undefined, {
      authorization: "Bearer fixture-metrics",
      cookie: "",
    });
    test(
      report.status === 200 &&
        report.mime === "text/plain" &&
        report.value.includes("omniroute_requests_total"),
      "request metrics"
    );
    checks.push({
      action: "GET /metrics",
      status: report.status,
      fields: ["text/plain", "omniroute_requests_total"],
    });
  });
  await group("vault", async () => {
    const p = "settings/obsidian",
      w = p + "/webdav",
      vaultPath = join(home, "vault");
    await mkdir(vaultPath);
    const login = await post(w, { vaultPath }, { vaultPath });
    test(login.password && login.username, "WebDAV session");
    await get(w, {
      webdavEnabled: true,
      webdavPassword: login.password,
      webdavUsername: login.username,
    });
    await api("DELETE", w, undefined, { success: true });
    await post(p, { token: "local-obsidian", baseUrl: ctx.local }, { connected: true });
    await get(p, { connected: true });
    await api("DELETE", p);
  });
  await group("transfer", async () => {
    const passphrase = crypto.randomUUID();
    const bundle = await post(
      "settings/transfer/export",
      { connectionIds: [connectionId], passphrase, acknowledgeCredentialExport: true },
      { "summary.providerNodes": 1 }
    );
    test(!JSON.stringify(bundle).includes("test-only"), "unsealed transfer");
    await post(
      "settings/transfer/preview",
      { bundle, passphrase },
      { "summary.counts.identical": 2 }
    );
  });
  await group("onboarding", async () => {
    const { providers } = await get("providers/free-onboarding");
    await post(
      "providers/free-onboarding",
      { providerIds: [providers[0].id], confirmed: true },
      { "results.0.status": "created" }
    );
  });
  await group("prompt", async () => {
    await post("playground/improve-prompt", { model, prompt: "hi" }, { improvedPrompt: "fixture" });
  });
  await seeded(ctx, id, key);
  await group("import", async () => {
    const credential = { name: "stage", apiKey: "test-only", provider: "openai" };
    const bulk = await post(
      "providers/bulk",
      { provider: "openai", entries: [credential, credential] },
      { success: 2, failed: 0, total: 2, "created.0.provider": "openai" }
    );
    test(bulk.created[0].name !== bulk.created[1].name, "collision");
    await post(
      "providers/import",
      { entries: [credential] },
      { success: 1, failed: 0, total: 1, "created.0.provider": "openai" }
    );
  });
}
async function seeded({ group, home, api, get, post, test }, id, key) {
  const db = new DatabaseSync(join(home, "data/storage.sqlite"), { open: true });
  const headers = { authorization: "Bearer " + key, cookie: "" };
  try {
    await group("pool", async () => {
      db.exec(
        "INSERT INTO proxy_registry(id,type,host,port,name) VALUES ('fixture','http','127.0.0.1',8080,'test');INSERT INTO free_proxies(id,source,host,port,in_pool,pool_proxy_id) VALUES ('f4f7fe5e-5c18-4019-870b-705083481820','proxifly','127.0.0.1',8080,1,'fixture')"
      );
      const p = "settings/free-proxies";
      await post(
        p + "/f4f7fe5e-5c18-4019-870b-705083481820/add-to-pool",
        {},
        { alreadyInPool: true },
        "/api/settings/free-proxies/[id]/add-to-pool"
      );
      await api("POST", p + "/bulk-add-to-pool", { ids: ["invalid"] }, {}, 400);
      await api(
        "POST",
        p + "/bulk-add-to-pool",
        { ids: Array.from({ length: 101 }, () => crypto.randomUUID()) },
        {},
        400
      );
      await post(
        p + "/bulk-add-to-pool",
        { ids: ["f4f7fe5e-5c18-4019-870b-705083481820", crypto.randomUUID()] },
        { succeeded: 1, failed: 1, "results.0.success": true }
      );
      db.exec(
        "INSERT INTO free_proxies(id,source,host,port) VALUES('temporary','webshare','127.0.0.1',8081)"
      );
      await api(
        "DELETE",
        p + "?source=unsupported",
        undefined,
        { "error.message": "Invalid source" },
        400
      );
      await api("DELETE", p + "?source=webshare", undefined, { deleted: 1 });
    });
    await group("audit", async () => {
      db.prepare("INSERT INTO audit_log(action,target,details) VALUES ('test.update',?,?)").run(
        "test-selection",
        JSON.stringify({ statusCode: 201 })
      );
      await get("compliance/audit-log?target=test-selection&limit=1", {
        "0.target": "test-selection",
        "0.action": "test.update",
        "0.details.statusCode": 201,
      });
    });
    await group("logging", async () => {
      await post(
        "logs/detail",
        { enabled: "1" },
        {
          success: true,
          enabled: true,
          message:
            "Pipeline capture enabled. New request artifacts will include per-stage payloads.",
        }
      );
      await get("logs/detail", { enabled: true });
      await post(
        "logs/detail",
        { enabled: false },
        { success: true, enabled: false, message: "Pipeline capture disabled." }
      );
      await get("logs/detail", { enabled: false });
    });
    await group("egress", async () => {
      db.prepare(
        "INSERT INTO proxy_logs(id,timestamp,provider,proxy_host,proxy_port,egress_ip,upstream_status) VALUES ('measurement',?,'demo','localhost',8091,'198.51.100.9',200)"
      ).run(new Date().toISOString());
      await get("settings/proxies/pool/uniform-egress?provider=demo", {
        provider: "demo",
        attempts: 1,
        measured: 1,
        exitsTouched: 1,
        windowHours: 1,
      });
      await get("settings/proxies/pool/egress-observation?scope=global", { windowHours: 24 });
    });
    await group("export logs", async () => {
      const result = await get("logs/export?hours=6&type=proxy-logs", {
        hours: 6,
        type: "proxy-logs",
      });
      test(
        result.logs.some((row) => row.id === "measurement"),
        "missing exported log"
      );
      test(result.logs.length === result.count, "incorrect export count");
    });
    await group("messages", async () => {
      db.prepare(
        "INSERT INTO agent_sessions(id,api_key_id,first_seen_at,last_seen_at,tokens_input,last_connection_id) VALUES ('id',?,datetime('now'),datetime('now'),27,'private')"
      ).run(id);
      for (const text of ["hello", "world"])
        db.prepare(
          "INSERT INTO agent_session_messages(session_id,api_key_id,timestamp,user_text) VALUES('id',?,datetime('now'),?)"
        ).run(id, text);
      const p = "v1/me/sessions/id",
        t = "/api/v1/me/sessions/[id]";
      const details = await api(
        "GET",
        p,
        undefined,
        { "session.tokens.total": 27 },
        200,
        t,
        headers
      );
      test(details.session.lastConnectionId === undefined, "private session data");
      await api(
        "GET",
        p + "/messages?limit=1",
        undefined,
        { nextCursor: 1, "messages.0.user": "hello" },
        200,
        t + "/messages",
        headers
      );
      await api(
        "GET",
        p + "/messages?cursor=1",
        undefined,
        { "messages.0.user": "world" },
        200,
        t + "/messages",
        headers
      );
    });
    await group("recovery", async () => {
      db.prepare(
        "INSERT INTO quota_recovery_tickets(id,api_key_id,turn_key,request_hash,endpoint,request_ciphertext,next_attempt_at,expires_at,created_at,updated_at) VALUES('job',?,'a','b','responses','sample',datetime('now','+1 day'),datetime('now','+2 days'),datetime('now'),datetime('now'))"
      ).run(id);
      const p = "v1/quota-recoveries/job",
        t = "/api/v1/quota-recoveries/[id]";
      const job = await api(
        "GET",
        p,
        undefined,
        { "recovery.id": "job", "recovery.state": "pending" },
        202,
        t,
        headers
      );
      test(job.recovery.requestCiphertext === undefined, "private recovery data");
      await api("DELETE", p, undefined, { "recovery.state": "cancelled" }, 200, t, headers);
      test(
        db.prepare("SELECT request_ciphertext FROM quota_recovery_tickets WHERE id='job'").get()
          .request_ciphertext === "",
        "cancelled job retained request"
      );
    });
    await group("logs", async () => {
      db.exec(
        "INSERT INTO call_logs(id,timestamp,provider,model,status) VALUES ('sample',datetime('now'),'demo','m',200)"
      );
      await get(
        "routing/decisions/sample",
        { modelUsed: "m" },
        "/api/routing/decisions/[requestId]"
      );
      await get("usage/route-explain/sample", { modelUsed: "m" }, "/api/usage/route-explain/[id]");
      await get("logs/sample", { model: "m" }, "/api/logs/[id]");
      await get("usage/call-logs/sample", { model: "m" }, "/api/usage/call-logs/[id]");
    });
    await group("cooldown", async () => {
      db.exec(
        "INSERT INTO provider_connections(id,provider,auth_type,created_at,updated_at,provider_specific_data) VALUES('cx','codex','oauth',datetime('now'),datetime('now'),'{}')"
      );
      await post("providers/codex-cooldown", { connectionId: "cx" }, { ok: true });
    });
    await group("quota", async () => {
      db.exec(
        "INSERT INTO quota_pools(id,connection_id,name,borrow_mode) VALUES('pool-hidden','cx','Shared','consent')"
      );
      db.prepare(
        "INSERT INTO quota_allocations(pool_id,api_key_id,weight) VALUES ('pool-hidden',?,75)"
      ).run(id);
      db.prepare(
        "INSERT INTO provider_plans(connection_id,provider,dimensions_json) VALUES ('cx','codex',?)"
      ).run(JSON.stringify([{ unit: "requests", window: "daily", limit: 100 }]));
      const p = "v1/me/quota/codex",
        t = "/api/v1/me/quota/[provider]";
      const q = await api(
        "GET",
        p,
        undefined,
        { "pools.0.dimensions.0.yourShare.fairShare": 75 },
        200,
        t,
        headers
      );
      test(!JSON.stringify(q).includes("pool-hidden"), "pool id leaked");
      const pool = q.pools[0].ref;
      assert.match(pool, /^qpr_[0-9a-f]{32}$/);
      await api(
        "PATCH",
        p,
        { pool, lendingPercent: 15, lendingUntil: Date.now() + 60000 },
        { "pools.0.lendingActive": true },
        200,
        t,
        headers
      );
    });
  } finally {
    db.close();
  }
}
