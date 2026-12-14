import assert from "node:assert/strict";
import { createServer } from "node:http";
import { once } from "node:events";
import { createHash, generateKeyPairSync, sign } from "node:crypto";
import { mkdir, readFile, writeFile } from "node:fs/promises";
import { join } from "node:path";
export default async function batch({ home, bin, data, call, pair, start }) {
  const { privateKey, publicKey } = generateKeyPairSync("ed25519");
  let broken = false;
  const events = [];
  const server = createServer(async (req, res) => {
    let raw = "";
    for await (const c of req) raw += c;
    const path = req.url;
    events.push([req.method, path, raw, req.headers.authorization]);
    res.setHeader("content-type", "application/json");
    const task = {
      id: "leaf",
      status: "done",
      spec: { prompt: "task" },
      manifest: { summary: "ready" },
      extra: "omit",
    };
    const reply = (v) => res.end(JSON.stringify(v));
    if (path === "/v1/runners")
      return reply([
        { id: "server", capabilities: { clis: [{ profile: "tool" }] }, extra: "omit" },
      ]);
    if (path === "/v1/tasks" && req.method === "GET") return reply([task]);
    if (path.startsWith("/v1/tasks")) return reply(task);
    if (path === "/ask") return reply({ text: "reply", pending: null, secret: "omit" });
    if (path === "/v1/promotions/feedback") return reply({ ok: true });
    if (path === "/v1/offers/latest") {
      const payload = Buffer.from(
        JSON.stringify({
          feed: "omniroute-radar-offers",
          schemaVersion: 1,
          version: "2026.12.12.1",
          generatedAt: "2026-12-12T12:00:00Z",
          tier: "live",
          count: 0,
          offers: [],
        })
      );
      res.setHeader(
        "x-omniroute-feed-signature",
        sign(null, broken ? Buffer.from("bad") : payload, privateKey).toString("base64")
      );
      return res.end(payload);
    }
    if (path === "/inference.dahl.global/tokens") return reply({ value: "ok" });
    if (path.startsWith("/skills.sh/api/search?"))
      return reply({ skills: [{ source: "demo", id: "id" }] });
    if (path.startsWith("/huggingface.co/api/models?"))
      return reply([
        { id: "a", likes: 1 },
        { id: "b", likes: 10 },
      ]);
    if (
      [
        "/api.jina.ai/v1/classify",
        "/segment.jina.ai/",
        "/api.typesafe.ai/v1/systemone",
        "/api.mistral.ai/v1/ocr",
        "/api.openai.com/v1/decisions",
        "/api.firecrawl.dev/v2/map",
      ].includes(path)
    )
      return reply({ answers: [{ id: "demo" }] });
    if (path.startsWith("/api.fal.ai/v1/models"))
      return reply({ models: [{ endpoint_id: "demo/app" }] });
    if (path === "/fal.run/demo/app")
      return reply({ images: [{ url: "https://example.com/1.png" }] });
    const queue = "/queue.fal.run/demo/app",
      result = queue + "/requests/test123";
    if (path === queue)
      return reply({
        request_id: "test123",
        status_url: "https:/" + result + "/status",
        response_url: "https:/" + result,
        cancel_url: "https:/" + result + "/cancel",
      });
    if (path === result + "/status") return reply({ status: "COMPLETED" });
    if (path === result + "/cancel" && req.method === "PUT") return reply({ status: "OK" });
    if (path === result) return reply({ result: "ok" });
    if (path === "/v1/models")
      return reply({ object: "list", data: [{ id: "demo", name: "Demo" }] });
    if (path === "/v1/chat/completions") {
      const body = JSON.parse(raw);
      const message = {
        role: "assistant",
        content: raw.includes("<<PROMPT>>") ? "<<PROMPT>>hello" : "2",
      };
      if (body.tools)
        message.tool_calls = [
          { type: "function", id: "echo1", function: { name: "echo", arguments: "{}" } },
        ];
      return reply({
        id: "fixture",
        object: "chat.completion",
        model: body.model,
        choices: [{ index: 0, message, finish_reason: "stop" }],
        usage: { prompt_tokens: 2, completion_tokens: 1, total_tokens: 3 },
      });
    }
    if (path === "/github.com/login/device/code")
      return reply({
        device_code: "fixture-code",
        user_code: "TEST",
        verification_uri: "https://github.com/login/device",
        expires_in: 300,
      });
    if (path === "/github.com/login/oauth/access_token" && raw.includes("device_code=fixture-code"))
      return reply({ access_token: "fixture-token" });
    if (
      path === "/radar.omniroute.online/api/star/verify" &&
      JSON.parse(raw).githubToken === "fixture-token"
    )
      return reply({ login: "test", pass: "osp1.test", expiresAt: "2030-01-01T00:00:00Z" });
    if (path.startsWith("/web/search?") && req.headers["x-subscription-token"] === "brave-only")
      return reply({
        web: { results: [{ title: "web", url: "https://example.org/", description: "hello" }] },
      });
    res.statusCode = 404;
    reply({ error: "unknown fixture" });
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  const port = String(server.address().port);
  const url = "http://127.0.0.1:" + port;
  const vars = {
    OMNIROUTE_USAGE_REPRICE_JOB_ENABLED: "true",
    CONDUCTOR_HUB_URL: url,
    CONDUCTOR_SPOKESPERSON_URL: url,
    CONDUCTOR_HUB_TOKEN: "hub-test",
    CONDUCTOR_ORCHESTRATOR_TOKEN: "writer",
    RADAR_STAR_GITHUB_CLIENT_ID: "test-client",
    RADAR_FEED_URL: url,
    RADAR_FEED_PUBKEY: publicKey.export({ format: "der", type: "spki" }).toString("base64"),
    MEDIA_FIXTURE_PORT: port,
  };
  const originalEnv = {};
  for (const [k, v] of Object.entries(vars)) {
    originalEnv[k] = process.env[k];
    process.env[k] = v;
  }
  try {
    const { db, cookie } = await start(vars);
    const errors = [];
    async function compare(...args) {
      try {
        return await pair(...args);
      } catch (e) {
        errors.push(e.message.slice(0, 520));
        console.error("Pair failed", args[0], e.message.slice(0, 420));
      }
    }
    const read = async (path, method = "GET", status = 200, body, headers) => {
      const r = await call(path, method, body, headers);
      const raw = await r.text();
      assert.equal(r.status, status, method + " " + path + " " + raw.slice(0, 350));
      return raw ? JSON.parse(raw) : null;
    };
    const post = (path, body = {}, n = 200, h) => read(path, "POST", n, body, h);
    await compare("settings/proxies/traffic", "GET", 200);
    for (const p of [
      "systemone",
      "systemone/models",
      "muse-code/models",
      "explain/routing",
      "images/upscale",
    ])
      await compare("v1/" + p, "GET", 200);
    await compare("v1/auto-combo/[channel]/candidates", "GET", 200, undefined, { channel: "chat" });
    await compare("v1/media/[id]", "GET", 404, undefined, { id: "gone" });
    for (const p of [
      "classify",
      "segment",
      "decisions",
      "systemone",
      "ocr",
      "web/map",
      "alpha/search",
    ])
      await compare("v1/" + p, "POST", 400, {});
    for (const b of [
      {},
      { input: "hello world" },
      {
        model: "gpt-4o",
        instructions: "test",
        input: [
          {
            role: "user",
            content: [
              { type: "input_text", text: "hello" },
              { type: "input_image", image_url: "ignore" },
            ],
          },
        ],
      },
      { model: "gpt-4o", tools: [{ type: "function", name: "tool" }], input: "пример" },
    ])
      await compare("v1/responses/input_tokens", "POST", 200, b);
    for (const [route, methods] of [
      ["providers/[id]/fal", ["GET", "PUT", "DELETE"]],
      ["v1/fal/run", ["POST"]],
      ["v1/fal/models", ["GET"]],
      ["v1/fal/jobs/[id]", ["GET", "DELETE"]],
    ])
      for (const m of methods)
        await compare(route, m, 404, ["POST", "PUT"].includes(m) ? {} : undefined, { id: "demo" });
    await compare("usage/reprice", "GET", 200);
    await compare("usage/reprice", "POST", 200, {});
    await compare("assess", "GET", 200);
    await compare("models/probe", "POST", 400, {});
    await compare("providers/sync-models", "POST", 400, {});
    await compare("providers/sync-models", "POST", 200, { providers: ["missing"] });
    await compare("providers/[id]/test-message", "POST", 404, {}, { id: "gone" });
    await compare("models/test-all", "POST", 400, {});
    await compare("models/test", "POST", 400, {});
    await compare("playground/improve-prompt", "POST", 400, {});
    for (const p of [
      "conductor/fleet",
      "settings/obsidian/webdav",
      "modality-bridge/stats",
      "cli-tools/omp-settings",
      "cli-tools/hermes-agent-settings",
    ])
      await compare(p, "GET", 200);
    for (const [route, method, n, body, params] of [
      ["conductor/tasks/[id]", "GET", 200, undefined, { id: "leaf" }],
      ["conductor/ask", "POST", 400, {}],
      ["routing/decisions/[requestId]", "GET", 404, undefined, { requestId: "gone" }],
      ["usage/route-explain/[id]", "GET", 404, undefined, { id: "gone" }],
      ["plugins/[name]/activate", "POST", 400, {}, { name: "absent" }],
      ["plugins/[name]/deactivate", "POST", 200, {}, { name: "absent" }],
      ["settings/proxies/auto-test", "POST", 200, {}],
      ["settings/proxies/egress", "POST", 200, {}],
      ["providers/codex-cooldown", "POST", 400, {}],
      ["providers/codex-cooldown", "POST", 404, { connectionId: "gone" }],
      ["cli-tools/config", "GET", 400],
      ["cli-tools/apply", "POST", 400, {}],
      ["settings/obsidian/webdav", "DELETE", 200],
      ["launch/providers", "GET", 401],
      ["launch/capabilities", "GET", 401],
      ["v1/quota-recoveries/[id]", "GET", 401, undefined, { id: "abc" }],
      ["radar/star", "DELETE", 200],
      ["radar/star/recheck", "POST", 409, {}],
      ["radar/star/poll", "POST", 400, {}],
      ["radar/promotions/[id]/feedback", "POST", 400, {}, { id: "missing" }],
    ])
      await compare(route, method, n, body, params);
    for (const p of ["sync", "sync-all", "intel/sync", "promotions/sync", "offers/sync"])
      await compare("radar/" + p, "POST", 200, {});
    for (const url of ["not an url", "http://127.0.0.1/private", "https://example.com/path"])
      await compare("webhooks/validate-url", "POST", 200, { url });
    for (const route of ["compression/compare", "compression/preview"])
      await compare(route, "POST", 400, {});
    await compare("guardrails/test", "POST", 200, { input: "hello" });
    await compare("guardrails/test", "POST", 400, {});
    await compare("translator/transform-stream", "POST", 400, {});
    await compare("memory/summarize", "POST", 200, {});
    await compare("memory/reindex", "POST", 200, { force: true });
    await compare("memory/retrieve-preview", "POST", 200, { query: "test" });
    const c = {
      providerId: "alpha",
      modelId: "m",
      capabilityScore: 1,
      healthScore: 1,
      circuit: "closed",
      allocation: "allow",
      quota: "healthy",
    };
    await compare("omniroute/route/preview", "POST", 200, {
      candidates: [
        { ...c, circuit: "open" },
        { ...c, providerId: "best", latencyMs: 25, errorRate: 0.05 },
        { ...c, quota: "exhausted" },
      ],
    });
    const messages = [{ role: "user", content: "hello world" }];
    await compare("compression/compare", "POST", 200, { messages });
    assert.equal((await post("compression/preview", { messages })).original, "user: hello world");
    assert.match(
      (
        await post("translator/transform-stream", {
          rawSse: 'data: {"choices":[{"delta":{"content":"hello"}}]}\n\ndata: [DONE]\n\n',
        })
      ).transformed,
      /response.output_text.delta/
    );
    assert.equal((await read("memory/engine-status")).keyword.available, true);
    db.exec(
      "INSERT INTO memories(id,api_key_id,type,content,created_at) VALUES ('m','first','factual','Birds tweet',datetime('now','-45 days')),('m2','other','factual','Birds fly',datetime('now','-45 days'))"
    );
    assert.equal(
      (await post("memory/retrieve-preview", { query: "Birds", apiKeyId: "first" })).memories
        .length,
      1
    );
    assert.equal(
      (await post("memory/summarize", { apiKeyId: "first", dryRun: true })).candidates.length,
      1
    );
    assert.equal((await post("memory/summarize", { apiKeyId: "first" })).deletedCount, 1);
    assert.equal(db.prepare("SELECT count(*) n FROM memories WHERE id='m2'").get().n, 1);
    console.log("batch references", errors.length);
    const flow = await post("radar/star/start");
    assert.equal(flow.userCode, "TEST");
    assert.equal((await post("radar/star/poll", { flowId: flow.flowId })).state, "unlocked");
    assert.equal((await post("radar/star/recheck")).state, "unlocked");
    assert.match(
      db.prepare("SELECT star_github_token_encrypted t FROM radar_settings").get().t,
      /^enc:/
    );
    await read("radar/star", "DELETE");
    db.exec("INSERT INTO plugins(id,name,manifest,plugin_dir) VALUES('ds','demo','{}','demo')");
    await post("plugins/demo/activate");
    assert.equal(db.prepare("SELECT status FROM plugins WHERE id='ds'").get().status, "active");
    await post("plugins/demo/deactivate");
    await post("radar/settings", { optIn: true });
    const refresh = () => post("radar/offers/sync");
    assert.equal((await refresh()).status, "updated");
    assert.equal((await refresh()).status, "stale");
    broken = true;
    assert.equal((await refresh()).status, "invalid_signature");
    assert.equal(
      db.prepare("select version from radar_offers_cache").get().version,
      "2026.12.12.1"
    );
    await post("radar/promotions/deal/feedback", { kind: "works" });
    await post("radar/settings", { optIn: false });
    assert.equal((await read("conductor/fleet")).runners[0].clis[0], "tool");
    assert.deepEqual(await post("conductor/ask", { message: "help" }), {
      text: "reply",
      pending: null,
    });
    assert.deepEqual(
      await post("conductor/tasks", { repoUrl: "local", prompt: "abc", model: "M" }, 201),
      { task_id: "leaf" }
    );
    const created = events.find(([m, p]) => p === "/v1/tasks" && m === "POST");
    assert.equal(created[3], "Bearer writer");
    assert.equal(JSON.parse(created[2]).requirements.model, "M");
    assert.equal((await read("conductor/tasks/leaf")).prompt, "task");
    await post("conductor/tasks/leaf/cancel");
    assert.ok((await read("settings/proxies/egress")).summary);
    for (const p of [
      "member-egress?scope=global",
      "egress-observation?scope=global",
      "uniform-egress?provider=demo",
    ])
      assert.equal(await read("settings/proxies/pool/" + p), null);
    db.exec(
      "INSERT OR REPLACE INTO key_value(namespace,key,value) VALUES ('feature_flags','PROXY_POOL_EGRESS_OBSERVATION','true'),('feature_flags','QUOTA_SELF_PANEL','true')"
    );
    db.exec(
      "INSERT INTO proxy_registry(id,type,host,port,name) VALUES ('fixture','http','127.0.0.1',8080,'test');INSERT INTO proxy_assignments(id,scope,scope_id,proxy_id) VALUES(1,'global',NULL,'fixture');INSERT INTO free_proxies(id,source,host,port,in_pool,pool_proxy_id) VALUES ('f4f7fe5e-5c18-4019-870b-705083481820','proxifly','127.0.0.1',8080,1,'fixture')"
    );
    assert.equal(
      (await post("settings/free-proxies/f4f7fe5e-5c18-4019-870b-705083481820/add-to-pool"))
        .alreadyInPool,
      true
    );
    assert.equal(
      (
        await post("settings/free-proxies/bulk-add-to-pool", {
          ids: ["f4f7fe5e-5c18-4019-870b-705083481820", crypto.randomUUID()],
        })
      ).failed,
      1
    );
    db.exec(
      "INSERT INTO proxy_payload_traffic(route_key,route_kind,upload_bytes,started_at,updated_at) VALUES ('direct','direct',12,datetime('now'),datetime('now'))"
    );
    assert.equal((await read("settings/proxies/traffic")).total.uploadBytes, 12);
    assert.equal(
      (await read("settings/proxies/pool/member-egress?scope=global")).members.length,
      1
    );
    assert.equal(
      (await read("settings/proxies/pool/egress-observation?scope=global")).connections,
      0
    );
    db.exec("DELETE FROM proxy_assignments WHERE id=1");
    assert.equal(typeof (await read("modality-bridge/video/runtime")).available, "boolean");
    const vaultPath = join(home, "vault");
    await mkdir(vaultPath);
    await post("settings/obsidian/webdav", { vaultPath: data }, 400);
    const login = await post("settings/obsidian/webdav", { vaultPath });
    assert.equal((await read("settings/obsidian/webdav")).webdavPassword, login.password);
    await read("settings/obsidian/webdav", "DELETE");
    const hash = (s) => createHash("sha256").update(s).digest("hex");
    const key = { authorization: "Bearer batch-key" },
      other = { authorization: "Bearer batch-other" };
    for (const id of ["key", "other"])
      db.prepare(
        "INSERT INTO api_keys(id,name,key,key_hash,created_at,scopes) VALUES(?,?,?,?,datetime('now'),'[\"self:usage\"]')"
      ).run(id, id, "batch-" + id, hash("batch-" + id));
    const mine = (path, h = key, n = 200) => read(path, "GET", n, undefined, h);
    assert.equal((await mine("launch/capabilities")).version, 1);
    await mine("launch/providers");
    const session = await post("launch/sessions", { tool: "test", ttlSec: 120 }, 201, key);
    const child = { authorization: "Bearer " + session.token };
    const prefix = "launch/sessions/" + session.sessionId;
    await post("launch/sessions", { tool: "test" }, 403, child);
    await mine(prefix + "/usage", other, 404);
    const ids = ["local/test"];
    const view = { ids, hash: hash(JSON.stringify(ids)) };
    assert.equal(
      (await read(prefix, "PATCH", 200, { heartbeat: true, view }, child)).view.count,
      1
    );
    assert.equal((await mine(prefix + "/usage", child)).sessionTag, session.sessionTag);
    await read(prefix, "DELETE", 200, undefined, key);
    await mine(prefix + "/usage", child, 401);
    db.exec(
      "INSERT INTO agent_sessions(id,api_key_id,first_seen_at,last_seen_at,tokens_input,last_connection_id) VALUES ('id','key',datetime('now'),datetime('now'),27,'private');INSERT INTO agent_session_messages(session_id,api_key_id,timestamp,user_text) VALUES('id','key',datetime('now'),'hello'),('id','key',datetime('now'),'world')"
    );
    assert.equal((await mine("v1/me/sessions")).total, 1);
    assert.equal((await mine("v1/me/sessions/id")).session.tokens.total, 27);
    assert.equal((await mine("v1/me/sessions/id")).session.lastConnectionId, undefined);
    const msg = "v1/me/sessions/id/messages";
    await mine(msg, other, 404);
    assert.equal((await mine(msg + "?limit=1")).nextCursor, 1);
    assert.equal((await mine(msg + "?cursor=1")).messages[0].user, "world");
    db.exec(
      "INSERT INTO quota_recovery_tickets(id,api_key_id,turn_key,request_hash,endpoint,request_ciphertext,next_attempt_at,expires_at,created_at,updated_at) VALUES('job','key','a','b','responses','secret','a','b','c','d')"
    );
    const job = "v1/quota-recoveries/job";
    await mine(job, other, 404);
    assert.equal((await mine(job, key, 202)).recovery.requestCiphertext, undefined);
    await read(job, "DELETE", 200, undefined, key);
    await read(job, "DELETE", 409, undefined, key);
    assert.equal(
      db.prepare("SELECT request_ciphertext FROM quota_recovery_tickets").get().request_ciphertext,
      ""
    );
    assert.equal((await mine("v1/me/usage?range=7d")).range, "7d");
    db.exec(
      "INSERT INTO call_logs(id,timestamp,provider,model,status) VALUES ('sample',datetime('now'),'demo','m',200);INSERT INTO provider_connections(id,provider,auth_type,created_at,updated_at,provider_specific_data) VALUES('cx','codex','oauth',datetime('now'),datetime('now'),'{}')"
    );
    for (const p of ["routing/decisions", "usage/route-explain"])
      assert.equal((await read(p + "/sample")).modelUsed, "m");
    await post("providers/codex-cooldown", { connectionId: "cx" });
    const settings = { apiKey: "redaction-key", baseUrl: url, model: "fixture", toolId: "claude" };
    for (const p of ["config", "apply"])
      assert.ok(!(await post("cli-tools/" + p, settings)).content.includes(settings.apiKey));
    assert.ok(
      (
        await read("cli-tools/config", "GET", 200, undefined, {
          cookie: cookie,
          "x-omniroute-config-api-key": "fixture",
        })
      ).configs.length > 0
    );
    await writeFile(join(bin, "omp"), "#!/bin/sh\nexit 0\n", { mode: 0o700 });
    const omp = "cli-tools/omp-settings";
    await post(omp, { baseUrl: url, roles: { default: "demo" } });
    assert.equal((await read(omp)).config.modelRoles.default, "demo");
    await read(omp, "DELETE");
    const hermes = "cli-tools/hermes-agent-settings";
    await post(hermes, {
      baseUrl: url,
      apiKey: "batch-key",
      selections: [{ role: "default", model: "demo" }],
    });
    assert.deepEqual((await read(hermes)).roles.default, { model: "demo", provider: "omniroute" });
    assert.match(
      await readFile(join(home, "native-config/.hermes/.env"), "utf8"),
      /OMNIROUTE_API_KEY=batch-key/
    );
    for (const id of ["typesafe", "mistral", "jina-ai", "openai", "firecrawl", "fal-ai"])
      db.prepare(
        "INSERT INTO provider_connections(id,provider,api_key,auth_type,created_at,updated_at) VALUES(?,?,?,'apikey',datetime('now'),datetime('now'))"
      ).run(id, id, "fake-" + id);
    for (const [api, provider, body] of [
      ["classify", "jina-ai", { input: ["a"], labels: ["b"] }],
      ["segment", "jina-ai", { content: "hello" }],
      ["ocr", "mistral", { document: { document_url: "https://example.com/document" } }],
      ["web/map", "firecrawl", { url: "https://example.com" }],
      ["systemone", "typesafe", { state: "a", questions: { q: "test" } }],
      [
        "decisions",
        "openai",
        {
          model: "openai/gpt-6-luna",
          input: "test",
          questions: [{ id: "demo", question: "test" }],
        },
      ],
    ]) {
      assert.ok((await post("v1/" + api, body, 200, key)).answers);
      assert.equal(events.at(-1)[3], "Bearer fake-" + provider);
    }
    assert.equal(
      db
        .prepare(
          "SELECT count(*) n FROM usage_history WHERE api_key_id='key' AND connection_id IN ('mistral','jina-ai','typesafe','openai','firecrawl')"
        )
        .get().n,
      6
    );
    await post("v1/web/map", { url: "http://127.0.0.1" }, 400, key);
    assert.equal((await post("dahl/tokens")).value, "ok");
    assert.equal((await read("skills/skillssh?q=demo")).skills[0].source, "demo");
    assert.equal(
      (await read("v1/providers/suggested-models?sortBy=likes&limit=1")).data[0].id,
      "b"
    );
    const media = hash("key").slice(0, 16) + "__" + "b".repeat(32) + ".mp4";
    await mkdir(join(data, "media"), { recursive: true });
    await writeFile(join(data, "media", media), "video");
    await mine("v1/media/" + media, other, 404);
    assert.equal(await (await call("v1/media/" + media, "GET", undefined, key)).text(), "video");
    db.exec("INSERT INTO key_value VALUES ('feature_flags','FAL_NATIVE_ENABLED','true')");
    const adminFal = "providers/fal-ai/fal",
      ep = "demo/app",
      query = "?endpoint_id=" + ep;
    const schema = {
      type: "object",
      properties: { prompt: { type: "string" } },
      required: ["prompt"],
    };
    const registration = {
      endpoint_id: ep,
      openapi: {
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
      },
    };
    await read(adminFal, "PUT", 400, { endpoint_id: ep, openapi: {} });
    assert.equal((await read(adminFal, "PUT", 200, registration)).verification, "schema-validated");
    assert.equal((await read(adminFal + query)).capabilities.transports.queue, true);
    assert.equal((await mine("v1/fal/models" + query)).endpoint_id, ep);
    assert.equal((await mine("v1/fal/models")).models.length, 1);
    const falRun = (transport, input = { prompt: "test" }, n = 200) =>
      post("v1/fal/run", { endpoint_id: ep, transport, input }, n, key);
    await falRun("direct", {}, 400);
    assert.equal((await falRun("direct")).artifacts[0].path, "$.images[0]");
    const queued = await falRun("queue", undefined, 202);
    await mine(queued.status_url.slice(1), other, 404);
    assert.equal((await mine(queued.response_url.slice(1))).output.result, "ok");
    const cancel = (await falRun("queue", undefined, 202)).cancel_url.slice(1);
    assert.equal((await read(cancel, "DELETE", 200, undefined, key)).status, "CANCELLED");
    assert.equal((await mine(cancel)).status, "CANCELLED");
    assert.equal((await read(adminFal + query, "DELETE")).deleted, true);
    assert.equal(
      db.prepare("SELECT count(*) n FROM key_value WHERE namespace='falDefinitions'").get().n,
      0
    );
    db.exec("INSERT OR REPLACE INTO key_value VALUES('settings','a2aEnabled','true')");
    assert.equal(
      (
        await post(
          "a2a/tasks",
          {
            messages: [{ role: "user", content: "test" }],
            metadata: { conductor: { repo: { url: "https://example.org/demo.git" } } },
          },
          201
        )
      ).conductor_task_id,
      "leaf"
    );
    const evidence = Object.fromEntries(
      ["input", "output", "cacheRead", "cacheCreation"].map((k) => [k, { source: "reported" }])
    );
    db.prepare("INSERT INTO key_value VALUES ('pricing','demo',?)").run(
      JSON.stringify({ m: { input: 2, output: 4, cached: 1 } })
    );
    for (const data of [null, JSON.stringify(evidence)])
      db.prepare(
        "INSERT INTO request_cost_ledger(api_key_id,provider,model,tokens_input,tokens_output,tokens_cache_read,timestamp,usage_evidence) VALUES('key','demo','m',100,20,10,'2026-01-01',?)"
      ).run(data);
    const reprice = () => post("usage/reprice", { batchSize: 1, maxBatches: 1 });
    assert.equal((await reprice()).refused, 1);
    assert.equal((await reprice()).repriced, 1);
    assert.equal((await reprice()).done, true);
    assert.equal(
      db.prepare("SELECT max(amount_usd) amount FROM request_cost_ledger").get().amount,
      0.00027
    );
    const { node } = await post(
      "provider-nodes",
      { name: "Batch mock", prefix: "localmock", apiType: "chat", baseUrl: url + "/v1" },
      201
    );
    const { connection } = await post(
      "providers",
      { provider: node.id, name: "mock", apiKey: "local-test" },
      201
    );
    const providerId = node.id,
      connectionId = connection.id,
      modelId = "demo",
      model = "localmock/demo";
    assert.equal(
      (await post("providers/sync-models", { providers: [providerId, providerId] })).results[0]
        .synced,
      1
    );
    assert.equal(
      (await post("models/test", { providerId, connectionId, modelId })).responseText,
      "2"
    );
    assert.equal(
      (await post("models/test-all", { providerId, connectionId, modelIds: [modelId] })).results
        .demo.status,
      "ok"
    );
    const msgPath = "providers/" + connectionId + "/test-message";
    await read(msgPath, "PUT", 200, { modelId });
    assert.equal((await post(msgPath)).responseText, "2");
    assert.equal(
      (await post("models/probe", { targets: [{ connectionId, model }] })).results[0].capabilities
        .chat.verdict,
      "answered"
    );
    assert.equal((await read("models/probe")).results[0].capabilities.tools.verdict, "answered");
    assert.equal(
      (await post("assess", { scope: { type: "model", modelId: model } })).models_passed,
      1
    );
    assert.equal((await read("assess?action=working")).models.length, 1);
    assert.equal(
      (await post("playground/improve-prompt", { model, prompt: "hi" })).improvedPrompt,
      "hello"
    );
    const restricted = await post("launch/sessions", { tool: "test", ttlSec: 120, view }, 201, key);
    const limited = { authorization: "Bearer " + restricted.token };
    assert.ok((await mine("v1/models")).data.some((m) => m.id === model));
    assert.ok(!(await mine("v1/models", limited)).data.some((m) => m.id === model));
    const nextIds = [model];
    await read(
      "launch/sessions/" + restricted.sessionId,
      "PATCH",
      200,
      { view: { ids: nextIds, hash: hash(JSON.stringify(nextIds)) } },
      limited
    );
    assert.deepEqual(
      (await mine("v1/models", limited)).data.map((m) => m.id),
      nextIds
    );
    db.exec(
      "INSERT INTO provider_connections(id,provider,auth_type,api_key,created_at,updated_at) VALUES('br','brave-search','apikey','brave-only',datetime('now'),datetime('now'))"
    );
    const searched = await post(
      "v1/alpha/search",
      { commands: { search_query: [{ q: "query 1" }, { q: "query 2" }] } },
      200,
      key
    );
    assert.equal(searched.results.length, 2);
    assert.equal(searched.usage.queries_used, 2);
    assert.deepEqual(errors, []);
  } finally {
    for (const [k, v] of Object.entries(originalEnv)) {
      if (v === undefined) delete process.env[k];
      else process.env[k] = v;
    }
    server.closeAllConnections();
    server.close();
  }
}
