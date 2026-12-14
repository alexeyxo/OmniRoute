import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { join } from "node:path";
import { mkdir, writeFile, readFile } from "node:fs/promises";
import { createHash, randomUUID } from "node:crypto";
import { setTimeout as delay } from "node:timers/promises";
import { start, local, shutdown, resetCalls } from "./rust-server-fixture.mjs";
import { paired } from "./rust-evidence.mjs";

const sides = [],
  failures = [];
let count = 0;
const sample = "example-only-value";
const digest = (s) => createHash("sha256").update(s).digest("hex");
const media = digest("key").slice(0, 16) + "__" + "b".repeat(32) + ".mp4";
async function setup(env) {
  env.PATH = join(env.HOME, "bin") + ":/usr/bin:/bin";
  Object.assign(env, {
    QUOTA_WIDGET_EMBED_ORIGINS: "https://panel.example.org",
    FAL_NATIVE_ENABLED: "true",
    OMNIROUTE_ISSUE_AGENT_ENABLED: "1",
    RADAR_STAR_GITHUB_CLIENT_ID: "test-client",
    RADAR_FEED_URL: local,
    OMNIROUTE_BASE_URL: "http://127.0.0.1:" + env.PORT,
    OFFLINE_RELEASES: "1",
    OMNIROUTE_PROXY_ECHO_URL: local + "/fixture/api.ipify.org/",
    CLOUD_URL: local + "/cloud",
  });
}
async function seed(send) {
  const data = join(send.home, "data"),
    db = new DatabaseSync(join(data, "storage.sqlite"));
  try {
    db.exec(
      "PRAGMA busy_timeout=5000; INSERT OR REPLACE INTO key_value VALUES ('feature_flags','FAL_NATIVE_ENABLED','true')"
    );
    db.exec("INSERT OR REPLACE INTO key_value VALUES('settings','skillsEnabled','true')");
    const plugin = join(data, "demo");
    await mkdir(plugin);
    await writeFile(join(plugin, "index.js"), "module.exports={};");
    const manifest = JSON.stringify({
      name: "demo",
      version: "1.0.0",
      description: "test",
      main: "index.js",
      hooks: {},
      permissions: [],
    });
    await writeFile(join(plugin, "plugin.json"), manifest);
    db.prepare("INSERT INTO plugins(id,name,manifest,plugin_dir) VALUES('ds','demo',?,?)").run(
      manifest,
      plugin
    );
    const api = "local-test-key";
    if (send === sides[0])
      db.prepare("INSERT INTO api_keys(id,name,key,created_at) VALUES(?,?,?,datetime('now'))").run(
        "key",
        "key",
        api
      );
    else
      db.prepare(
        "INSERT INTO api_keys(id,name,key,key_hash,created_at) VALUES('key','key',?,?,datetime('now'))"
      ).run(api, digest(api));
    db.exec(
      "INSERT INTO skills(id,api_key_id,name,version,schema,handler,enabled) VALUES('stage-skill','key','save','1.0.0','{}','file_write',1)"
    );
    for (const p of [
      "typesafe",
      "mistral",
      "jina-ai",
      "openai",
      "firecrawl",
      "fal-ai",
      "ollama-search",
      "glm",
      "stability-ai",
    ])
      db.prepare(
        "INSERT INTO provider_connections(id,provider,name,auth_type,api_key,created_at,updated_at) VALUES(?,?,?,'apikey',?,datetime('now'),datetime('now'))"
      ).run(p, p, p, "test-" + p);
    db.exec(
      "INSERT INTO provider_connections(id,provider,name,auth_type,access_token,created_at,updated_at,provider_specific_data,rate_limited_until) VALUES('cx','codex','fixture','oauth','test-only',datetime('now'),datetime('now'),'{}','2099-01-01')"
    );
    await mkdir(join(data, "media"), { recursive: true });
    await writeFile(join(data, "media", media), "video");
  } finally {
    db.close();
  }
}
const forSide = (v, i) => (typeof v === "function" ? v(i) : v);
const clean = (v) =>
  JSON.parse(
    JSON.stringify(v, (k, x) => {
      if (
        x != null &&
        [
          "createdAt",
          "updatedAt",
          "checkedAt",
          "timestamp",
          "expiresAt",
          "nextRunAt",
          "lastCheckedAt",
          "observedAt",
          "startedAt",
          "generatedAt",
          "fetchedAt",
          "receivedAt",
          "appliedAt",
          "importedAt",
        ].includes(k) &&
        typeof x === "string" &&
        Number.isFinite(Date.parse(x))
      )
        return "<time>";
      if (
        ["durationMs", "duration_ms", "latencyMs", "elapsedMs"].includes(k) &&
        Number.isFinite(x) &&
        x >= 0
      )
        return "<duration>";
      if (k === "cliUserID") {
        assert.match(x, /^[0-9a-f]{64}$/);
        return "<client>";
      }
      if (k === "auditPath") {
        const side = sides.find((s) => x === join(s.home, "data/issue-agent/audit.jsonl"));
        assert.ok(side);
        return "<audit>";
      }
      if (k === "created" && typeof x === "number") {
        assert.ok(Math.abs(Date.now() / 1000 - x) < 120);
        return "<created>";
      }
      if (typeof x === "string" && /^[a-f0-9]{8}-[a-f0-9-]{27}$/.test(x)) return "<uuid>";
      return x;
    })
  );
async function check(
  path,
  body,
  {
    method = body === undefined ? "GET" : "POST",
    template = typeof path === "string" ? path.split("?")[0] : null,
    status = 200,
    normalize = clean,
    headers,
  } = {}
) {
  const label = method + " " + template;
  let replies;
  try {
    replies = await Promise.all(
      sides.map((send, i) => send(forSide(path, i), method, forSide(body, i), forSide(headers, i)))
    );
    assert.deepEqual(
      replies.map((r) => r.status),
      [status, status]
    );
    assert.equal(replies[0].mime, replies[1].mime);
    const values = replies.map((r, i) => normalize(r.value, i));
    assert.deepEqual(values[1], values[0]);
    paired(method, template, status);
    count++;
  } catch (e) {
    failures.push(label);
    console.error(
      "Comparison failed",
      label,
      replies?.map((r) => r.status),
      e.code ?? e.name,
      e.stack?.split("\n").find((line) => line.trim().startsWith("at "))
    );
  }
  return replies?.map((r) => r.value) ?? [];
}
async function main() {
  for (const native of [false, true])
    sides.push(await start(native, ["npm", "ngrok"], { media: true, setup }));
  if (process.argv.includes("--audit")) {
    const [reference, native] = await check("/api/mcp/tools");
    if (reference?.tools && native?.tools) {
      const names = new Set(native.tools.map((t) => t.name));
      const missing = reference.tools.filter((t) => !names.has(t.name)).map((t) => t.name);
      console.log("MCP tools", { reference: reference.total, native: native.total, missing });
    }
    return;
  }
  const [catalog] = await check("/api/mcp/tools");
  assert.equal(catalog.total, 45);
  assert.equal(catalog.tools.length, 45);
  await check("/docs/api/search?query=quick%20start&limit=4");
  await check("/api/skills/collect/detect");
  await check("/api/v1", undefined, {
    normalize: (v) => {
      assert.ok(v.data.length > 0);
      return clean(v);
    },
  });
  await check("/api/models/catalog", undefined, {
    normalize: ({ catalog, catalogVersion }) => {
      assert.match(catalogVersion, /^model-metadata-v1:/);
      assert.ok(Object.keys(catalog).length > 0);
      return catalog;
    },
  });
  for (const p of ["/api/services/cliproxy/accounts", "/api/tunnels/ngrok"])
    await check(p, undefined, {
      normalize: (v, i) => {
        if (v.targetUrl) {
          assert.equal(v.targetUrl, sides[i].base);
          return { ...v, targetUrl: "<origin>" };
        }
        return v;
      },
    });
  await check("/embed/quota", undefined, {
    headers: { referer: "https://panel.example.org/stats" },
  });
  await Promise.all(sides.map(seed));
  await check(
    "/api/settings/proxy/test",
    { proxy: { type: "http", host: "127.0.0.1", port: Number(new URL(local).port) } },
    {
      normalize: (v) => {
        assert.equal(v.success, true);
        assert.equal(v.publicIp, "192.0.2.42");
        assert.equal(v.proxyUrl, local);
        return clean(v);
      },
    }
  );
  await check("/api/skills");
  const writes = await check("/api/skills/executions", {
    skillName: "save",
    apiKeyId: "key",
    input: { path: "sample.txt", content: "hello мир" },
    sessionId: "local",
  });

  for (const [i, v] of writes.entries()) {
    assert.equal(v.execution?.status, "success");
    assert.equal(v.execution.output.bytesWritten, 12);
    assert.equal(
      await readFile(
        join(sides[i].home, "data/skills/workspaces", digest("key").slice(0, 24), "sample.txt"),
        "utf8"
      ),
      "hello мир"
    );
  }
  for (const [patch, mode] of [
    [{ enabled: false }, "off"],
    [{ mode: "auto" }, "auto"],
    [{ enabled: true }, "on"],
    [{ mode: "off", enabled: true }, "off"],
  ]) {
    await check("/api/skills/stage-skill", patch, { method: "PUT", template: "/api/skills/[id]" });
    for (const side of sides) {
      const db = new DatabaseSync(join(side.home, "data/storage.sqlite"), { readOnly: true });
      try {
        const row = db.prepare("SELECT enabled,mode FROM skills WHERE id='stage-skill'").get();
        assert.equal(row.mode, mode);
        assert.equal(row.enabled, Number(mode !== "off"));
      } finally {
        db.close();
      }
    }
  }
  const key = { authorization: "Bearer local-test-key" };
  await check("/api/v1/media/" + media, undefined, {
    headers: key,
    template: "/api/v1/media/[id]",
  });
  for (const [api, body] of Object.entries({
    classify: { input: ["a"], labels: ["b"] },
    segment: { content: "hello" },
    ocr: { document: { document_url: "https://example.com/document" } },
    "web/map": { url: "https://example.com" },
    systemone: { state: "a", questions: { q: "test" } },
    decisions: {
      model: "openai/gpt-6-luna",
      input: "test",
      questions: [{ name: "demo", type: "predicate", instructions: "test" }],
    },
    "alpha/search": { commands: { search_query: [{ q: "query 1" }, { q: "query 2" }] } },
    "images/upscale": { image: "iVBORw0KGgo=", model: "stability-ai/fast" },
  }))
    await check("/api/v1/" + api, body, { headers: key });
  await check(
    "/api/translator/transform-stream",
    { rawSse: 'data: {"choices":[{"delta":{"content":"hello"}}]}\n\ndata: [DONE]\n\n' },
    {
      normalize: (v) => {
        assert.ok(v.transformed.endsWith("data: [DONE]\n\n"));
        const events = v.transformed
          .split("\n")
          .filter((l) => l.startsWith("data: {"))
          .map((l) => JSON.parse(l.slice(6)));
        assert.equal(events.length, 9);
        const id = events[0].response.id,
          msg = events[2].item.id;
        assert.equal(events.at(-1).response.id, id);
        assert.equal(events.at(-1).response.output[0].id, msg);
        return JSON.parse(
          JSON.stringify(events, (k, x) =>
            x === id
              ? "<response>"
              : x === msg
                ? "<message>"
                : k === "created_at" && Math.abs(x - Date.now() / 1000) < 60
                  ? "<time>"
                  : x
          )
        );
      },
    }
  );
  await check("/api/issue-agent/runs", {
    mode: "recorded-triage",
    issueUrl: "https://github.com/example/test/issues/12",
    recordedContext: { title: "fix a bug", comments: [{ body: "test", isBot: true }] },
  });
  await check("/api/settings/notion", { token: "notion-fixture" });
  await check("/api/plugins/demo/activate", {}, { template: "/api/plugins/[name]/activate" });
  await check(
    "/api/settings/codex-wakeups",
    {
      action: "create",
      task: {
        name: "demo",
        enabled: true,
        connectionIds: ["cx"],
        schedule: { kind: "interval", minutes: 30 },
      },
    },
    { status: 201 }
  );
  await check("/api/v0/management/reset-quota", { auth_index: "cx" });
  await check("/api/v0/management/api-call", {
    auth_index: "cx",
    method: "GET",
    url: "https://chatgpt.com/backend-api/wham/usage",
  });
  await check("/api/usage/cx", undefined, { template: "/api/usage/[connectionId]" });
  for (const [p, connectionId] of [
    ["codex-reset-credit", "cx"],
    ["glm-reset-card", "glm"],
  ]) {
    const path = "/api/usage/" + p;
    const cards = await check(path + "?connectionId=" + connectionId);
    const idempotencyKey = randomUUID();
    const request = (i) => ({
      connectionId,
      creditId: cards[i]?.credits?.[0]?.selectionToken,
      idempotencyKey,
    });
    const before = resetCalls.length;
    const first = await check(path, request);
    assert.equal(resetCalls.length, before + 2, p);
    const second = await check(path, request);
    // TypeScript delegates Codex replay protection to redeem_request_id.
    // Rust replays a durable receipt. GLM deduplicates in both servers.
    const replay = resetCalls.slice(before);
    if (p === "codex-reset-credit") {
      assert.equal(replay.length, 3);
      for (const payload of replay)
        assert.deepEqual(payload, { redeem_request_id: idempotencyKey, credit_id: "a" });
    } else {
      await check(path, (i) => ({ ...request(i), creditId: "other" }), { status: 409 });
      assert.equal(resetCalls.length, before + 2, p + " duplicate reset");
    }
    for (let i = 0; i < 2; i++) assert.equal(first[i]?.outcome, second[i]?.outcome);
  }
  await check("/api/radar/settings", { optIn: true });
  await check(
    "/api/radar/promotions/deal/feedback",
    { kind: "works" },
    { template: "/api/radar/promotions/[id]/feedback" }
  );
  const flows = await check("/api/radar/star/start", {});
  await check("/api/radar/star/poll", (i) => ({ flowId: flows[i]?.flowId }));
  await check("/api/radar/star/recheck", {});
  await fal(key);
  await check(
    "/api/cloud/credentials/update",
    { provider: "codex", credentials: { accessToken: "updated-fixture" } },
    { method: "PUT", headers: key }
  );
  await routing(key);
  await accounts();
  // GET on the static "query" path still retrieves a model with that literal name.
  for (const send of sides) {
    const combo = await send("/api/combos", "POST", {
      name: "query",
      models: ["stageprovider/demo"],
    });
    assert.ok([200, 201].includes(combo.status));
  }
  await check("/api/v1/models/query", undefined, {
    headers: key,
    normalize: (value) => {
      assert.equal(value.id, "query");
      assert.equal(value.owned_by, "combo");
      return clean(value);
    },
  });
  await check(
    "/api/sync/cloud",
    { action: "disable" },
    {
      normalize: (v, i) => {
        if (i === 1) {
          assert.equal(v.localConfigError, false);
          assert.equal(v.localConfigUpdated, false);
        }
        assert.equal(v.success, true);
        return { success: v.success, message: v.message };
      },
    }
  );
  await Promise.all(sides.map(cancelTask));
  paired("POST", "/api/a2a/tasks/[id]/cancel", 200);
  count++;
}
async function cancelTask(send) {
  assert.equal((await send("/api/settings", "PATCH", { a2aEnabled: true })).status, 200);
  const stream = send("/a2a", "POST", {
    jsonrpc: "2.0",
    id: 9,
    method: "message/stream",
    params: {
      skill: "smart-routing",
      metadata: { model: "stageprovider/demo" },
      message: { role: "user", content: "slow-stage-one" },
    },
  });
  let task;
  for (let i = 0; i < 40 && !task; i++) {
    await delay(30);
    const list = (await send("/api/a2a/tasks?state=working", "GET")).value;
    task = list.tasks?.find((t) => t.state === "working");
  }
  assert.ok(task, "working task");
  const path = "/api/a2a/tasks/" + task.id;
  const result = await send(path + "/cancel", "POST", {});
  assert.equal(result.status, 200);
  assert.equal(result.value.task.id, task.id);
  assert.equal(result.value.task.state, "cancelled");
  assert.equal((await stream).status, 200);
  assert.equal((await send(path, "GET")).value.task.state, "cancelled");
}
async function routing(headers) {
  const ids = [],
    connections = [];
  for (const send of sides) {
    const { node } = (
      await send("/api/provider-nodes", "POST", {
        name: "Stage local",
        prefix: "stageprovider",
        apiType: "chat",
        baseUrl: local + "/v1",
      })
    ).value;
    const { connection } = (
      await send("/api/providers", "POST", {
        provider: node.id,
        name: "stage-provider",
        apiKey: sample,
      })
    ).value;
    ids.push(node.id);
    connections.push(connection.id);
  }
  const model = "stageprovider/demo";
  for (const message of ["usage-stream-test", "stream-split-test", "cloud-tool-test"]) {
    const path = "/api/v1/antigravity";
    const replies = await Promise.all(
      sides.map((send) =>
        send(
          path,
          "POST",
          {
            model,
            project: "local-test",
            request: { contents: [{ role: "user", parts: [{ text: message }] }] },
          },
          headers
        )
      )
    );
    const events = replies.map((reply) => {
      assert.equal(reply.status, 200, JSON.stringify(reply.value).slice(0, 380));
      assert.equal(reply.mime, "text/event-stream");
      return reply.value
        .trim()
        .split(/\r?\n/)
        .filter(Boolean)
        .map((line) => {
          assert.match(line, /^data: /);
          return line === "data: [DONE]" ? "[DONE]" : JSON.parse(line.slice(6));
        });
    });
    assert.deepEqual(events[1], events[0]);
    assert.ok(events[0].some((e) => e.response?.candidates?.[0]?.finishReason));
    paired("POST", path, 200);
  }
  for (const [path, field] of [
    ["audio/translations", "file"],
    ["images/edits", "image"],
  ]) {
    await check(
      "/api/v1/" + path,
      () => {
        const form = new FormData();
        form.append("model", model);
        form.append(
          field,
          new Blob(["preserved-bytes"], { type: field === "file" ? "audio/wav" : "image/png" }),
          "test.bin"
        );
        form.append("prompt", "translate");
        return form;
      },
      { headers }
    );
  }
  await check("/api/assess", { scope: { type: "model", modelId: model } });
  await check("/api/compression/compare/verify", (i) => ({
    provider: ids[i],
    judgeModel: "demo",
    costCapUsd: 0.01,
    items: [{ id: "x", original: "A", compressed: "A" }],
  }));
  await check("/api/providers/cx/ping", {}, { template: "/api/providers/[id]/ping" });
  await check(
    "/api/chaos/config",
    (i) => ({
      enabled: true,
      providerOverrides: [{ enabled: true, providerId: connections[i], modelId: model }],
    }),
    { method: "PUT" }
  );
  const chaos = (i) => ({ task: "Reply yes", providers: [ids[i]] });
  await check("/api/chaos/run", chaos);
  const auth = await Promise.all(
    sides.map(async (send) => {
      const r = await send("/api/keys", "POST", { name: "chaos", chaosModeEnabled: true });
      assert.equal(r.status, 201);
      return { authorization: "Bearer " + r.value.key };
    })
  );
  await check("/api/skills/collect/chaos", chaos, { headers: (i) => auth[i] });
}
async function fal(headers) {
  const endpoint_id = "demo/app",
    path = "/api/providers/fal-ai/fal",
    template = "/api/providers/[id]/fal",
    query = "?endpoint_id=" + endpoint_id;
  const schema = {
    type: "object",
    properties: { prompt: { type: "string" } },
    required: ["prompt"],
  };
  const openapi = {
    openapi: "3.0.1",
    components: { schemas: { Input: schema } },
    paths: {
      "/demo/app": {
        post: {
          requestBody: {
            content: { "application/json": { schema: { $ref: "#/components/schemas/Input" } } },
          },
        },
      },
      "/demo/app/requests/{request_id}/status": { get: {} },
    },
  };
  await check(path, { endpoint_id, openapi }, { method: "PUT", template });
  await check(path + query, undefined, { template });
  await check("/api/v1/fal/models" + query, undefined, { headers });
  const run = (transport) =>
    check(
      "/api/v1/fal/run",
      { endpoint_id, transport, input: { prompt: "test" } },
      {
        headers,
        status: transport === "queue" ? 202 : 200,
        normalize: (v) => {
          if (transport !== "queue") return v;
          const path = "/v1/fal/jobs/" + v.id;
          assert.equal(v.cancel_url, path);
          assert.equal(v.response_url, path + "?result=true");
          assert.equal(v.status_url, path);
          return clean({ ...v, cancel_url: "job", response_url: "result", status_url: "status" });
        },
      }
    );
  await run("direct");
  for (const [method, prop] of [
    ["GET", "response_url"],
    ["DELETE", "cancel_url"],
  ]) {
    const queue = await run("queue");
    await check((i) => "/api" + queue[i]?.[prop], undefined, {
      method,
      headers,
      template: "/api/v1/fal/jobs/[id]",
    });
  }
  await check(path + query, undefined, { method: "DELETE", template });
}
async function accounts() {
  const cc = "/api/providers/command-code/auth/";
  const flow = await check(
    cc + "start",
    {},
    {
      normalize: (v) => {
        const u = new URL(v.authUrl);
        assert.equal(u.searchParams.get("state"), v.state);
        assert.match(v.state, /^[\w-]{43}$/);
        u.searchParams.delete("state");
        return clean({ ...v, state: "<state>", authUrl: u.href });
      },
    }
  );
  const state = (i) => ({ state: flow[i]?.state });
  await check((i) => cc + "status?state=" + state(i).state, undefined, { template: cc + "status" });
  await check(
    cc + "callback",
    (i) => ({ ...state(i), apiKey: sample, keyName: "Command case" }),
    {}
  );
  await check(cc + "status", state);
  await check(cc + "apply", state);
  await check("/api/oauth/trae/authorize-state", {});
  await check("/api/oauth/codex/import-token", { accessToken: "at-local-personal", name: "trial" });
  const tokens = { access_token: "local-google", refresh_token: "test-refresh", expires_in: 300 };
  const blob =
    "omniroute-cred-v1." +
    Buffer.from(JSON.stringify({ v: 1, provider: "agy", tokens })).toString("base64url");
  await check(
    "/api/oauth/agy/paste-credentials",
    { blob },
    { template: "/api/oauth/[provider]/paste-credentials" }
  );
  await check(
    "/api/oauth/agy/import-export",
    { accounts: [{ token: tokens }, { email: "other@example.org", token: tokens }] },
    { template: "/api/oauth/[provider]/import-export" }
  );
  await check("/api/oauth/trae/import", { accessToken: sample, userRegion: "SG" });
  await check("/api/oauth/kiro/api-key", { apiKey: "local-kiro-demo" });
  await check("/api/providers/zed/manual-import", { provider: "openai", token: sample });
  for (const [p, doc] of Object.entries({
    codex: {
      tokens: {
        access_token: sample,
        refresh_token: sample,
        id_token: sample,
        account_id: "stage",
      },
    },
    claude: { claudeAiOauth: { accessToken: sample, refreshToken: sample } },
    agy: { token: { access_token: sample, refresh_token: sample, project_id: "test-project" } },
  })) {
    const base = "/api/providers/" + p + "-auth/";
    const payload = {
      source: { kind: "text", text: JSON.stringify(doc) },
      name: p,
      email: p + "@example.org",
    };
    await check(base + "import", { ...payload, overwriteExisting: true });
    await check(base + "import-bulk", {
      entries: [
        { ...payload, json: doc },
        { name: "bad", json: {} },
      ],
      overwriteExisting: true,
    });
  }
}
try {
  await main();
  console.log(count, "paired scenarios");
  assert.deepEqual(failures, []);
} finally {
  await shutdown();
}
